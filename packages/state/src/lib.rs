//! Revisioned state protocol and capability profiles; with `runtime`, the
//! in-memory reference provider, its client, and the profile host pieces.
//!
//! # Layout
//!
//! - The root holds the revisioned-state protocol: [`Request`]/[`Command`],
//!   [`Descriptor`], [`Fault`]/[`Reply`], the page types, [`Projection`];
//!   with `runtime`, `State`, `StateClient` and `StateHandle`.
//! - [`profiles`] holds the capability-profile schemas (formerly the
//!   `structfs-profiles` crate) and, with `runtime`, `Profiled`,
//!   `HeadlessHost`/`Session` and `OperationHandle`.
//!
//! The protocol and profile schemas build with `default-features = false`
//! and are usable from core-Wasm guests. The `runtime` feature (default) is
//! named after, and enables, `structfs-service`'s `runtime`.
//!
//! # Wire surface of a state view
//!
//! | Path | Operation |
//! | --- | --- |
//! | (root) | read [`Capabilities`]; each field reads back beneath it (`version`, ...) |
//! | `data/...` | read committed values |
//! | `operations` | write a [`Request`]; returns `outstanding/{id}`. Read: the action's schema |
//! | `outstanding/{id}` | read a [`Reply`] of the [`Descriptor`] (or the command's [`Fault`]), navigable (`status`, `value/token`, ...); write Null to release |
//! | `outstanding/{id}/snapshot/{offset}` | read a [`SnapshotPage`] |
//! | `outstanding/{id}/changes/{revision}` | read (parking) a [`ChangePage`] |
//! | `outstanding` | list the caller's live handles: `{"items": [Reference, ...]}` |
//!
//! Every path a read lists reads back (the read-consistency rule); any other
//! path reads as absent. Offsets and revisions are canonical decimals (`05`
//! is `InvalidArgument`).
//!
//! The outstanding handles are a `structfs_service::handles::HandleStore`:
//! released, aged-out, unknown and foreign handles read as absent, and a
//! non-Null write to a handle is `Conflict`. A Null write to
//! `outstanding/{id}/release` is still accepted as an alias for the release
//! write; any other value written there is `InvalidArgument`.
//!
//! # Conventions
//!
//! **Constructors return `Self`**, matching `structfs-service` — with one
//! exception: `State::shared` is the only way to build a `State`, and it
//! returns `Arc<State>`, because the state registers its own teardown and
//! retained-bytes reservation with its owner through a weak reference.
//!
//! **Stop verbs**: `StateHandle::close` is the only one here, and it is
//! `async` because releasing a handle is a write to the provider; there is
//! no `join` because cleanup finishes inside that write.
//!
//! **Isolation is per view.** Handles and faults belong to the view they were
//! opened through, plus the owner when the client is bound with `owned_by`.
//! Clients sharing one view without an owner share its handles by design —
//! the view is the grant — so hosts should call `State::view` once per block
//! or tenant. Another view's handle reads as absent (the client reports
//! `Fault::Closed`), and releasing it is a silent no-op, exactly like an
//! unknown id. **Budgets are per view too**: every owner bound to one view
//! draws on that view's `StateLimits::handles`, so many owners cannot
//! multiply a view's share.
//!
//! **One page envelope.** [`SnapshotPage`] and [`ChangePage`] are built on
//! `structfs_service::Page`, as is `OwnedTail`'s tail read: `items` (this
//! page's entries), `next` (the cursor to pass to the following read) and
//! `done` (no further entries will ever arrive). Only the cursor type
//! differs: a `u64` offset into a pinned snapshot, a [`Token`] for a change
//! stream. A snapshot page also names the snapshot's `token`.
//!
//! **`#[non_exhaustive]`.** Every wire type here can gain fields. Build the
//! limit types from `default()` plus their `with_*` setters, and build
//! [`Token`] with [`Token::new`].
use serde::{Deserialize, Serialize};
use structfs_core_store::Value;
use structfs_service::Page;

pub mod profiles;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Token {
    pub epoch: String,
    pub revision: u64,
}
impl Token {
    pub fn new(epoch: impl Into<String>, revision: u64) -> Self {
        Self {
            epoch: epoch.into(),
            revision,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum Mutation {
    Set { path: String, value: Value },
    Delete { path: String },
}
impl Mutation {
    pub fn path(&self) -> &str {
        match self {
            Self::Set { path, .. } | Self::Delete { path } => path,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct ReadLimits {
    pub page_bytes: usize,
    pub page_items: usize,
}
impl Default for ReadLimits {
    fn default() -> Self {
        Self {
            page_bytes: 65536,
            page_items: 128,
        }
    }
}
impl ReadLimits {
    /// Largest encoded reply this reader will accept for one page.
    pub fn with_page_bytes(mut self, bytes: usize) -> Self {
        self.page_bytes = bytes;
        self
    }
    /// Most entries this reader will accept in one page.
    pub fn with_page_items(mut self, items: usize) -> Self {
        self.page_items = items;
        self
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
#[non_exhaustive]
pub enum Command {
    Batch {
        #[serde(default)]
        expected: Option<Token>,
        mutations: Vec<Mutation>,
    },
    Snapshot {
        prefix: String,
        limits: ReadLimits,
    },
    Observe {
        prefix: String,
        limits: ReadLimits,
    },
    Watch {
        prefix: String,
        after: Token,
        limits: ReadLimits,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Request {
    pub version: u32,
    #[serde(flatten)]
    pub command: Command,
}
impl Request {
    pub fn new(command: Command) -> Self {
        Self {
            version: 1,
            command,
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Descriptor {
    pub token: Token,
    pub snapshot: bool,
    pub watch: bool,
    pub committed: bool,
}
/// Preorder nodes: containers carry empty Map/Array skeletons, leaves carry values.
/// Paths are relative to the requested snapshot prefix. An empty snapshot is missing.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Node {
    pub path: Vec<String>,
    pub value: Value,
}
impl Node {
    pub fn new(path: Vec<String>, value: Value) -> Self {
        Self { path, value }
    }
}
/// One page of a pinned snapshot: the snapshot's `token` plus a
/// [`Page`] of preorder nodes whose cursor is a node offset.
///
/// Wire form: the page's keys flattened beside the token,
/// `{"token": {...}, "items": [...], "next": 3, "done": false}`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SnapshotPage {
    /// The revision the snapshot was pinned at.
    pub token: Token,
    #[serde(flatten)]
    pub page: Page<Node>,
}
impl SnapshotPage {
    pub fn new(token: Token, page: Page<Node>) -> Self {
        Self { token, page }
    }
}
/// Authoritative commit invalidations, not a value diff or an operation trace.
/// Paths conservatively include the parents of mutations (including array shifts).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Change {
    pub token: Token,
    pub paths: Vec<String>,
}
/// One page of a change stream: changes after the requested revision, and
/// the token to resume from. Wire form: `{"items": [...], "next": {...},
/// "done": false}` (see `structfs_service::Page`).
pub type ChangePage = Page<Change, Token>;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Fault {
    Invalid { message: String },
    Conflict { current: Token },
    EpochMismatch { current: Token },
    CursorExpired { earliest: Token },
    ResourceLimit { message: String },
    Closed,
}
impl std::fmt::Display for Fault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid { message } => write!(f, "invalid request: {message}"),
            Self::Conflict { current } => write!(
                f,
                "expected revision did not match; state is at revision {}",
                current.revision
            ),
            Self::EpochMismatch { current } => write!(
                f,
                "token belongs to another state epoch; current epoch is {}",
                current.epoch
            ),
            Self::CursorExpired { earliest } => write!(
                f,
                "cursor fell behind retained history; earliest available revision is {}",
                earliest.revision
            ),
            Self::ResourceLimit { message } => write!(f, "state limit exceeded: {message}"),
            Self::Closed => write!(f, "state handle is closed"),
        }
    }
}
impl std::error::Error for Fault {}
/// State errors travel as values, so even the diagnostic-only core-Wasm ABI
/// preserves typed conflict/expiry information. Transport failures remain separate.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", content = "value", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Reply<T> {
    Ok(T),
    Error(Fault),
}
impl<T> Reply<T> {
    pub fn into_result(self) -> Result<T, Fault> {
        match self {
            Self::Ok(v) => Ok(v),
            Self::Error(e) => Err(e),
        }
    }
}
#[cfg(feature = "runtime")]
mod limits;
#[cfg(feature = "runtime")]
pub use limits::StateLimits;
#[cfg(feature = "runtime")]
mod paging;
#[cfg(feature = "runtime")]
mod provider;
#[cfg(feature = "runtime")]
pub use provider::State;
#[cfg(feature = "runtime")]
mod client;
#[cfg(feature = "runtime")]
mod view;
#[cfg(feature = "runtime")]
pub use client::{ClientError, StateClient, StateHandle};
#[derive(Clone, Debug, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Capabilities {
    pub version: u32,
    pub durability: String,
    pub max_change_bytes: usize,
    pub min_page_bytes: usize,
    pub max_page_bytes: usize,
    pub max_page_items: usize,
}

/// An immutable, client-owned projection for synchronous renderers. Fetching
/// and applying effects are separate from reading this pinned view.
#[non_exhaustive]
pub struct Projection {
    pub token: Token,
    root: Option<Value>,
}
/// The array index a snapshot path component spells: only the canonical
/// decimal (`1`, never `01`), as every StructFS index is addressed.
#[cfg_attr(not(feature = "runtime"), allow(dead_code))]
fn index_of(component: &str) -> Option<usize> {
    structfs_core_store::PathComponent::id_of(component).and_then(|n| usize::try_from(n).ok())
}

impl Projection {
    /// Assemble a projection from a snapshot's nodes (parents first). Used
    /// by the client; crate-private so the public surface builds
    /// projections only from fetched snapshots.
    #[cfg_attr(not(feature = "runtime"), allow(dead_code))]
    pub(crate) fn from_nodes(token: Token, nodes: Vec<Node>) -> Result<Self, Fault> {
        let mut root = None;
        for node in nodes {
            if node.path.len() > 64 {
                return Err(Fault::ResourceLimit {
                    message: "projection depth".into(),
                });
            }
            if node.path.is_empty() {
                if root.is_some() {
                    return Err(Fault::Invalid {
                        message: "duplicate snapshot root".into(),
                    });
                }
                root = Some(node.value);
                continue;
            }
            let mut parent = root.as_mut().ok_or_else(|| Fault::Invalid {
                message: "missing snapshot root".into(),
            })?;
            for component in &node.path[..node.path.len() - 1] {
                parent = match parent {
                    Value::Map(m) => m.get_mut(component),
                    Value::Array(a) => index_of(component).and_then(|i| a.get_mut(i)),
                    _ => None,
                }
                .ok_or_else(|| Fault::Invalid {
                    message: "invalid snapshot parent".into(),
                })?;
            }
            let key = node.path.last().unwrap();
            match parent {
                Value::Map(m) => {
                    if m.insert(key.clone(), node.value).is_some() {
                        return Err(Fault::Invalid {
                            message: "duplicate snapshot node".into(),
                        });
                    }
                }
                Value::Array(a) if index_of(key) == Some(a.len()) => a.push(node.value),
                _ => {
                    return Err(Fault::Invalid {
                        message: "invalid snapshot node".into(),
                    })
                }
            }
        }
        Ok(Self { token, root })
    }
    pub fn root(&self) -> Option<&Value> {
        self.root.as_ref()
    }
}
impl structfs_core_store::Reader for Projection {
    fn read(
        &mut self,
        p: &structfs_core_store::Path,
    ) -> Result<Option<structfs_core_store::Record>, structfs_core_store::Error> {
        Ok(self
            .root
            .as_ref()
            .and_then(|v| v.get(p))
            .cloned()
            .map(structfs_core_store::Record::parsed))
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;

    fn node(path: &[&str], value: Value) -> Node {
        Node {
            path: path.iter().map(|c| c.to_string()).collect(),
            value,
        }
    }

    /// Array elements are addressed only by canonical decimal indices: a
    /// snapshot spelling `01` (or a padded parent) is invalid, not index 1.
    #[test]
    fn snapshot_array_indices_are_canonical() {
        let token = Token::new("e", 1);
        let root = || node(&[], Value::Array(Vec::new()));
        let ok = Projection::from_nodes(
            token.clone(),
            vec![
                root(),
                node(&["0"], Value::Integer(0)),
                node(&["1"], Value::Array(Vec::new())),
                node(&["1", "0"], Value::Integer(10)),
            ],
        )
        .unwrap();
        assert_eq!(
            ok.root(),
            Some(&Value::Array(vec![
                Value::Integer(0),
                Value::Array(vec![Value::Integer(10)]),
            ]))
        );
        let padded_leaf = vec![
            root(),
            node(&["0"], Value::Integer(0)),
            node(&["01"], Value::Integer(1)),
        ];
        assert!(matches!(
            Projection::from_nodes(token.clone(), padded_leaf),
            Err(Fault::Invalid { .. })
        ));
        let padded_parent = vec![
            root(),
            node(&["0"], Value::Integer(0)),
            node(&["1"], Value::Array(Vec::new())),
            node(&["01", "0"], Value::Integer(10)),
        ];
        assert!(matches!(
            Projection::from_nodes(token, padded_parent),
            Err(Fault::Invalid { .. })
        ));
    }
}
