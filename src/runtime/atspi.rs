//! Bring up the optional accessibility bus before any private app can register.
use std::{os::unix::fs::FileTypeExt, path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use tokio::time;
use tokio_util::sync::CancellationToken;
use zbus::{
    Address, Connection, Proxy,
    address::{Transport, transport::UnixSocket},
    connection::Builder,
    fdo::DBusProxy,
    names::{BusName, OwnedUniqueName},
};

use super::{PrivateEnv, Process};
use crate::accessibility::{REGISTRY, Registry};

const LAUNCHER: &str = "at-spi-bus-launcher";
const REGISTRYD: &str = "at-spi2-registryd";
const BUS: &str = "org.a11y.Bus";

pub(super) async fn start(env: &PrivateEnv, processes: &mut Vec<Process>) -> Result<Registry> {
    let dir = ["/usr/libexec", "/usr/lib/at-spi2-core"]
        .into_iter()
        .map(Path::new)
        .find(|dir| dir.join(LAUNCHER).is_file() && dir.join(REGISTRYD).is_file())
        .context("at-spi2-core helpers not installed")?;

    time::timeout(Duration::from_secs(1), async {
        let mut launcher = env.command(&dir.join(LAUNCHER));
        launcher
            .arg("--launch-immediately")
            .env("ATSPI_DBUS_IMPLEMENTATION", "dbus-daemon")
            .stderr(env.service_log(LAUNCHER)?);
        processes.push(Process::spawn(LAUNCHER, &mut launcher)?);
        let session = Builder::address(env.bus_address.as_str())?.build().await?;
        let owner = wait_for_owner(&session, BUS, &processes[0]).await?;
        let bus = Proxy::new(&session, owner, "/org/a11y/bus", BUS).await?;
        let address: String = bus.call("GetAddress", &()).await?;
        let private: Address = address.parse()?;
        let Transport::Unix(unix) = private.transport() else {
            bail!("private accessibility bus did not return a Unix address");
        };
        let UnixSocket::File(path) = unix.path() else {
            bail!("private accessibility bus did not return a filesystem socket");
        };
        ensure!(
            path.canonicalize()?.starts_with(&env.root) && path.metadata()?.file_type().is_socket(),
            "accessibility socket is outside the private runtime"
        );
        // Hand clients only the parsed, validated address.
        let address = private.to_string();
        let connection = Builder::address(private)?.build().await?;
        let mut registry = env.command(&dir.join(REGISTRYD));
        registry
            .env("AT_SPI_BUS_ADDRESS", &address)
            .stderr(env.service_log(REGISTRYD)?);
        processes.push(Process::spawn(REGISTRYD, &mut registry)?);
        let owner = wait_for_owner(&connection, REGISTRY, &processes[1]).await?;
        Ok(Registry {
            connection,
            owner,
            address,
            stopped: CancellationToken::new(),
        })
    })
    .await
    .context("timed out starting private accessibility services")?
}

async fn wait_for_owner(
    connection: &Connection,
    name: &str,
    process: &Process,
) -> Result<OwnedUniqueName> {
    let dbus = DBusProxy::new(connection).await?;
    loop {
        process.check()?;
        match dbus.get_name_owner(BusName::try_from(name)?).await {
            Ok(owner) => {
                let pid = dbus.get_connection_unix_process_id((&owner).into()).await?;
                ensure!(
                    pid == process.pid.as_raw_nonzero().get() as u32,
                    "unexpected owner of {name}"
                );
                return Ok(owner);
            }
            Err(zbus::fdo::Error::NameHasNoOwner(_)) => time::sleep(Duration::from_millis(5)).await,
            Err(error) => return Err(error.into()),
        }
    }
}
