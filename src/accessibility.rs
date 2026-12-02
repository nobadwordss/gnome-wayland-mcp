use std::{
    collections::{HashSet, VecDeque},
    future::Future,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tokio::time;
use tokio_util::sync::CancellationToken;
use zbus::{
    Connection, Proxy,
    fdo::DBusProxy,
    names::{BusName, OwnedUniqueName},
    proxy::{Builder, CacheProperties},
    zvariant::OwnedObjectPath,
};

pub(crate) const REGISTRY: &str = "org.a11y.atspi.Registry";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const TEXT: &str = "org.a11y.atspi.Text";
const PASSWORD_TEXT: u32 = 40; // AtspiRole
const MAX_TEXT: usize = 256;
const MAX_BYTES: usize = 64 * 1024;
pub(crate) const NODE_TIMEOUT: Duration = Duration::from_millis(200);
pub(crate) const DEADLINE: Duration = Duration::from_secs(2);

#[derive(Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct TreeOptions {
    /// Include up to 256 characters per text node. Password text is never read.
    include_text: bool,
    /// Maximum number of returned nodes (default 256).
    #[schemars(range(min = 1, max = 1024))]
    max_nodes: usize,
    /// Maximum depth (default 32); registered applications are at depth 0.
    #[schemars(range(min = 0, max = 64))]
    max_depth: usize,
}

impl Default for TreeOptions {
    fn default() -> Self {
        Self {
            include_text: false,
            max_nodes: 256,
            max_depth: 32,
        }
    }
}

impl TreeOptions {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            (1..=1024).contains(&self.max_nodes),
            "max_nodes must be 1 to 1024"
        );
        ensure!(self.max_depth <= 64, "max_depth must be 0 to 64");
        Ok(())
    }
}

#[derive(Default, Serialize)]
pub(crate) struct Tree {
    nodes: Vec<Node>,
    truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<&'static str>,
    skipped: usize,
    #[serde(skip)]
    node_bytes: usize,
}

#[derive(Serialize)]
struct Node {
    id: usize,
    parent: Option<usize>,
    depth: usize,
    role: String,
    name: String,
    states: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    text_truncated: bool,
}

impl Tree {
    pub fn truncate(&mut self, reason: &'static str) {
        self.truncated = true;
        self.reason = Some(reason);
    }

    fn push(&mut self, node: Node) -> Result<bool> {
        // Reserve the envelope including the longest reason and a full usize
        // skipped count. Measure escaped JSON bytes, not UTF-8 character counts.
        let remaining = (MAX_BYTES - 128).saturating_sub(self.node_bytes);
        if node.name.len() <= remaining && node.role.len() <= remaining {
            let bytes = serde_json::to_vec(&node)?.len() + usize::from(!self.nodes.is_empty());
            if bytes <= remaining {
                self.node_bytes += bytes;
                if node.text_truncated {
                    self.truncate("max_text");
                }
                self.nodes.push(node);
                return Ok(true);
            }
        }
        self.truncate("max_bytes");
        Ok(false)
    }

    async fn widget<T>(&mut self, query: impl Future<Output = Result<T>>) -> Option<T> {
        match time::timeout(NODE_TIMEOUT, query).await {
            Ok(Ok(result)) => return Some(result),
            Err(_) => self.truncate("node_timeout"),
            Ok(Err(_)) => {}
        }
        self.skipped += 1;
        None
    }
}

#[derive(Clone)]
pub(crate) struct Registry {
    pub connection: Connection,
    pub owner: OwnedUniqueName,
    pub address: String,
    pub stopped: CancellationToken,
}

type ObjectRef = (String, OwnedObjectPath);

// Small child lists use one round trip. Pull wide lists one reference at a
// time so even a huge table can yield useful nodes within the walk's budgets.
enum Children {
    List(Vec<ObjectRef>),
    Indexed(Proxy<'static>, usize),
}

impl Children {
    async fn read(
        accessible: Proxy<'static>,
        count: i32,
        list_limit: usize,
    ) -> Result<Option<Self>> {
        let len = usize::try_from(count).context("negative AT-SPI ChildCount")?;
        if len == 0 {
            return Ok(None);
        }
        if len > list_limit.min(128) {
            return Ok(Some(Self::Indexed(accessible, len)));
        }
        let reply = accessible.call_method("GetChildren", &()).await?;
        // The list may have grown since ChildCount. Avoid decoding a very
        // large reply into a queue of owned names and paths.
        if reply.body().len() > MAX_BYTES {
            let current: i32 = accessible.get_property("ChildCount").await?;
            let len = usize::try_from(current)?;
            return Ok((len > 0).then_some(Self::Indexed(accessible, len)));
        }
        let refs: Vec<ObjectRef> = reply.body().deserialize()?;
        Ok((!refs.is_empty()).then_some(Self::List(refs)))
    }

    fn len(&self) -> usize {
        match self {
            Self::List(refs) => refs.len(),
            Self::Indexed(_, len) => *len,
        }
    }

    async fn get(&self, index: usize) -> Result<ObjectRef> {
        match self {
            Self::List(refs) => Ok(refs[index].clone()),
            Self::Indexed(proxy, _) => Ok(proxy
                .call("GetChildAtIndex", &(i32::try_from(index)?,))
                .await?),
        }
    }
}

impl Registry {
    pub async fn check_owner(&self) -> Result<()> {
        let dbus = DBusProxy::new(&self.connection).await?;
        let current = dbus.get_name_owner(BusName::try_from(REGISTRY)?).await?;
        ensure!(
            current == self.owner,
            "private accessibility registry owner changed"
        );
        Ok(())
    }

    async fn accessible(&self, object: &ObjectRef) -> Result<Proxy<'static>> {
        // An AT-SPI reference normally carries a unique name. Resolve an alias
        // without activating it, then address only that owner for the node.
        let name = BusName::try_from(object.0.as_str())?;
        let owner = match name {
            BusName::Unique(unique) => unique.to_owned().into(),
            name => {
                DBusProxy::new(&self.connection)
                    .await?
                    .get_name_owner(name)
                    .await?
            }
        };
        Ok(Builder::<Proxy>::new(&self.connection)
            .destination(owner)?
            .path(object.1.clone())?
            .interface(ACCESSIBLE)?
            .cache_properties(CacheProperties::No)
            .build()
            .await?)
    }

    pub async fn read(&self, options: &TreeOptions, tree: &mut Tree) -> Result<()> {
        self.stopped
            .run_until_cancelled(async {
                self.check_owner().await?;
                self.walk(options, tree).await?;
                // The accessibility bus can auto-activate a replacement registry.
                // Detect that change even if the individual apps still answered.
                self.check_owner().await
            })
            .await
            .context("private desktop stopped")?
    }

    async fn walk(&self, options: &TreeOptions, tree: &mut Tree) -> Result<()> {
        let root = (self.owner.to_string(), OwnedObjectPath::try_from(ROOT)?);
        let accessible = self.accessible(&root).await?;
        let count = accessible.get_property("ChildCount").await?;
        let Some(roots) = Children::read(accessible, count, options.max_nodes).await? else {
            return Ok(());
        };
        let mut seen = HashSet::from([root]);
        let mut queue = VecDeque::from([(None, 0, roots)]);
        while let Some((parent, depth, children)) = queue.pop_front() {
            for index in 0..children.len() {
                let Some(child) = tree.widget(children.get(index)).await else {
                    continue;
                };
                if !seen.insert(child.clone()) {
                    continue;
                }
                let id = tree.nodes.len();
                if id == options.max_nodes {
                    tree.truncate("max_nodes");
                    return Ok(());
                }
                let read = self.read_node(&child, id, parent, depth, options);
                let Some((node, descendants)) = tree.widget(read).await else {
                    continue;
                };
                if !tree.push(node)? {
                    return Ok(());
                }
                if let Some(descendants) = descendants {
                    if depth == options.max_depth {
                        tree.truncate("max_depth");
                    } else {
                        queue.push_back((Some(id), depth + 1, descendants));
                    }
                }
            }
        }
        Ok(())
    }

    async fn read_node(
        &self,
        object: &ObjectRef,
        id: usize,
        parent: Option<usize>,
        depth: usize,
        options: &TreeOptions,
    ) -> Result<(Node, Option<Children>)> {
        let accessible = self.accessible(object).await?;
        let (role_id, role_name, name, words, interfaces, count) = tokio::try_join!(
            accessible.call::<_, _, u32>("GetRole", &()),
            accessible.call::<_, _, String>("GetRoleName", &()),
            accessible.get_property("Name"),
            accessible.call::<_, _, Vec<u32>>("GetState", &()),
            accessible.call::<_, _, Vec<String>>("GetInterfaces", &()),
            accessible.get_property("ChildCount"),
        )?;
        let role = if role_id == PASSWORD_TEXT {
            "password-text".to_owned()
        } else {
            role_name.to_ascii_lowercase().replace(' ', "-")
        };
        let states = state_names(&words);
        ensure!(
            !states.iter().any(|s| s == "defunct"),
            "defunct AT-SPI widget"
        );
        let mut node = Node {
            id,
            parent,
            depth,
            role,
            name,
            states,
            text: None,
            text_truncated: false,
        };
        if options.include_text
            && interfaces.iter().any(|i| i == TEXT)
            && can_read_text(role_id, &node.role, &node.states)
        {
            let (value, truncated) = read_text(&accessible).await?;
            node.text_truncated = truncated;
            node.text = Some(value);
        }
        let list_limit = if depth < options.max_depth {
            options.max_nodes - id - 1
        } else {
            0
        };
        Ok((node, Children::read(accessible, count, list_limit).await?))
    }
}

async fn read_text(accessible: &Proxy<'_>) -> Result<(String, bool)> {
    let text = Builder::<Proxy>::new(accessible.connection())
        .destination(accessible.destination())?
        .path(accessible.path())?
        .interface(TEXT)?
        .cache_properties(CacheProperties::No)
        .build()
        .await?;
    let count: i32 = text.get_property("CharacterCount").await?;
    ensure!(count >= 0, "negative AT-SPI CharacterCount");
    let end = count.min(MAX_TEXT as i32);
    let mut value: String = text.call("GetText", &(0_i32, end)).await?;
    let truncated = truncate_text(&mut value) || count > end;
    Ok((value, truncated))
}

fn truncate_text(text: &mut String) -> bool {
    if let Some((end, _)) = text.char_indices().nth(MAX_TEXT) {
        text.truncate(end);
        return true;
    }
    false
}

// AtspiStateType wire bit positions. "sensitive" means a widget accepts
// interaction. AT-SPI currently signals password text via its role, not a
// state bit. Withhold text on unrecognized states, including future privacy flags.
const STATES: &[&str] = &[
    "invalid",
    "active",
    "armed",
    "busy",
    "checked",
    "collapsed",
    "defunct",
    "editable",
    "enabled",
    "expandable",
    "expanded",
    "focusable",
    "focused",
    "has-tooltip",
    "horizontal",
    "iconified",
    "modal",
    "multi-line",
    "multiselectable",
    "opaque",
    "pressed",
    "resizable",
    "selectable",
    "selected",
    "sensitive",
    "showing",
    "single-line",
    "stale",
    "transient",
    "vertical",
    "visible",
    "manages-descendants",
    "indeterminate",
    "required",
    "truncated",
    "animated",
    "invalid-entry",
    "supports-autocompletion",
    "selectable-text",
    "is-default",
    "visited",
    "checkable",
    "has-popup",
    "read-only",
];

fn state_names(words: &[u32]) -> Vec<String> {
    let mut states = Vec::new();
    for (i, &word) in words.iter().take(2).enumerate() {
        let mut bits = word;
        while bits != 0 {
            let bit = i * 32 + bits.trailing_zeros() as usize;
            states.push(match STATES.get(bit) {
                Some(name) => (*name).to_owned(),
                None => format!("unknown-{bit}"),
            });
            bits &= bits - 1;
        }
    }
    if words.iter().skip(2).any(|&word| word != 0) {
        states.push("unknown".to_owned());
    }
    states
}

fn can_read_text(role_id: u32, role: &str, states: &[String]) -> bool {
    role_id != PASSWORD_TEXT
        && !role.contains("password")
        && !role.contains("protected")
        && !states
            .iter()
            .any(|s| s == "protected" || s.contains("password") || s.starts_with("unknown"))
}

#[cfg(test)]
mod tests;
