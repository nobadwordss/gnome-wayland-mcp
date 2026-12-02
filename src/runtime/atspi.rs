//! Feasibility spike: manually own both AT-SPI services on the private buses.
use std::{path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use tokio::time;
use zbus::{
    Address, Connection, Proxy,
    address::{Transport, transport::UnixSocket},
    connection::Builder,
    fdo::DBusProxy,
    names::BusName,
};

use super::{PrivateEnv, Process};

const BUS: &str = "org.a11y.Bus";
const REGISTRY: &str = "org.a11y.atspi.Registry";

pub(super) async fn start(env: &PrivateEnv, processes: &mut Vec<Process>) -> Result<()> {
    // Fedora / newer Debian-family packages; older Debian-family packages.
    let dir = ["/usr/libexec", "/usr/lib/at-spi2-core"]
        .into_iter()
        .map(Path::new)
        .find(|dir| {
            dir.join("at-spi-bus-launcher").is_file() && dir.join("at-spi2-registryd").is_file()
        })
        .context("at-spi2-core helpers not installed")?;
    time::timeout(Duration::from_secs(1), async {
        let mut launcher = env.command(&dir.join("at-spi-bus-launcher"));
        launcher
            .arg("--launch-immediately")
            // The broker backend normally relies on the user's systemd manager.
            .env("ATSPI_DBUS_IMPLEMENTATION", "dbus-daemon")
            .stderr(env.service_log("at-spi-bus-launcher")?);
        processes.push(Process::spawn("at-spi-bus-launcher", &mut launcher)?);
        let session = Builder::address(env.bus_address.as_str())?.build().await?;
        wait_for_owner(&session, BUS, &processes[0]).await?;
        let bus = Proxy::new(&session, BUS, "/org/a11y/bus", BUS).await?;
        let address: String = bus.call("GetAddress", &()).await?;
        let private: Address = address.parse()?;
        let Transport::Unix(unix) = private.transport() else {
            bail!("AT-SPI address is not a Unix socket");
        };
        let UnixSocket::File(path) = unix.path() else {
            bail!("AT-SPI address is not a filesystem socket");
        };
        ensure!(
            path.canonicalize()?.starts_with(&env.root),
            "AT-SPI address is not a socket in the private runtime"
        );
        let accessibility = Builder::address(private)?.build().await?;
        let mut registry = env.command(&dir.join("at-spi2-registryd"));
        registry
            .env("AT_SPI_BUS_ADDRESS", address)
            .stderr(env.service_log("at-spi2-registryd")?);
        processes.push(Process::spawn("at-spi2-registryd", &mut registry)?);
        wait_for_owner(&accessibility, REGISTRY, &processes[1]).await
    })
    .await
    .context("timed out starting private AT-SPI services")?
}

async fn wait_for_owner(connection: &Connection, name: &str, process: &Process) -> Result<()> {
    let bus = DBusProxy::new(connection).await?;
    loop {
        process.check()?;
        match bus
            .get_connection_unix_process_id(BusName::try_from(name)?)
            .await
        {
            Ok(pid) if pid == process.pid.as_raw_nonzero().get() as u32 => return Ok(()),
            Ok(_) => bail!("unexpected owner of {name}"),
            Err(zbus::fdo::Error::NameHasNoOwner(_)) => time::sleep(Duration::from_millis(3)).await,
            Err(error) => return Err(error.into()),
        }
    }
}

pub(super) async fn stop(processes: &mut Vec<Process>) {
    for process in processes.iter_mut().rev() {
        process.stop().await;
    }
    processes.clear();
}
