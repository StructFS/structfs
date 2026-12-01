//! Composable store wrappers: capability restriction, layering, sharing,
//! path confinement, and redaction.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::{
    Error, Path, PathComponent, PathPattern, Reader, Record, Reference, Store, Value, Writer,
};

/// A read-only view of a store: reads pass through, writes are rejected
/// with a `PermissionDenied` error.
///
/// Useful for handing a store to code that should only observe it (display
/// layers, documentation consumers).
pub struct ReadOnly<S>(S);

impl<S> ReadOnly<S> {
    /// Wrap a store in a read-only view.
    pub fn new(inner: S) -> Self {
        Self(inner)
    }

    /// Unwrap, returning the inner store.
    pub fn into_inner(self) -> S {
        self.0
    }
}

impl<S: Reader> Reader for ReadOnly<S> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        self.0.read(from)
    }

    fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
        self.0.read_children(from)
    }
    fn read_children_page(
        &mut self,
        from: &Path,
        offset: usize,
        limit: usize,
    ) -> Result<Option<crate::ChildPage>, Error> {
        self.0.read_children_page(from, offset, limit)
    }
}

impl<S: Reader> Writer for ReadOnly<S> {
    fn write(&mut self, to: &Path, _data: Record) -> Result<Path, Error> {
        Err(Error::permission_denied(format!(
            "store is read-only (write to {})",
            to
        )))
    }
}

/// An overlay mount: a live, never-written lower store under a
/// copy-on-write [`Layer`] of edits, modelled on overlayfs
/// (<https://docs.kernel.org/filesystems/overlayfs.html>).
///
/// # The model
///
/// | overlayfs | `Cascade` |
/// |---|---|
/// | lowerdir (read-only, live) | `lower: L`, any [`Reader`]; never written |
/// | upperdir | the [`Layer`], a tree of [`LayerNode`]s the cascade holds |
/// | a file in the upper layer | [`LayerNode::Set`]: an atomic value (a scalar, an array or a link) |
/// | whiteout | [`LayerNode::Delete`] |
/// | a directory in the upper layer, opaque or not | [`LayerNode::Map`] `{ opaque, children }` |
/// | a directory created only to hold whiteouts | [`LayerNode::Whiteouts`] |
/// | copy-up | an edit beneath an atomic value the lower store holds (an array element, say) first copies that value into the layer as `Set` |
/// | several lowerdirs | stacking: a `Cascade`'s lower store can be another `Cascade` |
/// | a hard link broken by copy-up | a lower link whose target the layer touches is inlined (see *Rules*) |
///
/// **Reads** walk the layer along the path. A `Delete` at or above it reads
/// absent; a `Set` at or above it answers with the held value (the rest of
/// the path navigated with [`Value::get`]); an opaque map at or above it
/// answers from the layer alone. Otherwise the lower store is read at the
/// path and the layer's transparent map there, if any, merged in key by key:
/// its children win, a `Delete` child removes its key, and a transparent
/// child merges the same way with the lower value of its key. A transparent
/// map over anything but a map (a scalar, an array, a link, nothing) shows
/// its own children only; `Whiteouts` there are inert, and the path reads as
/// the lower store does. `read_children` and `read_children_page` list the
/// same names, and pass straight to the lower store where the layer has
/// nothing. Where the layer merges they are built from the lower store's
/// names and the layer's children, without reading lower values (except to
/// tell a map keyed exactly `0..n` from an array).
///
/// **Writes** edit the layer and nothing else, with [`MemoryStore`](crate::MemoryStore)'s
/// conventions:
///
/// - `Null` records a `Delete` at the path, whether or not the lower store
///   has anything there (beneath an opaque map it removes the child). Any
///   intermediates it needs are [`LayerNode::Whiteouts`], since a delete
///   creates no parent: whatever the lower store holds at a parent, now or
///   later, shows as it is, less the deleted key. That includes a delete
///   beneath a parent the cascade shows nothing at: it reads as
///   `MemoryStore`'s would (nothing changes, no parent appears), and holds
///   if the lower store gains the path later.
/// - A map (not a link) becomes an opaque map: it replaces the subtree, and
///   keys the lower store gains beneath it later stay hidden. Any other
///   value becomes a `Set`.
/// - Missing intermediates become transparent maps, so keys the lower store
///   has or gains beside a deep write show through. An intermediate that was
///   deleted becomes an opaque map, so the deleted subtree does not come
///   back.
/// - A write that passes through an atomic value (a scalar, an array or a
///   link at or above the path) copies the value the cascade shows into the
///   layer as `Set`, every lower link inside it replaced by the value its
///   path reads as (a copy keeps content, not links whose meaning would
///   change), and edits the copy with the same [`Value`] path methods
///   `MemoryStore` uses, so the array rule holds (a `Null` on an element
///   other than the last is `Conflict`). The copy no longer follows the
///   lower store. A `Set` already in the layer is edited the same way.
///
/// The lower store is read only to decide those cases, before the layer
/// changes; the edit itself cannot fail. A transparent map asserts its own
/// presence: it reads as a map (possibly empty) even where the lower store
/// has nothing, as `MemoryStore` keeps a parent a write created. `Whiteouts`
/// do not: they read absent where the lower store has nothing, and as the
/// lower value where it holds something other than a map. Any other write
/// through `Whiteouts` makes them a transparent map. Edits that leave a
/// transparent map or `Whiteouts` empty remove it.
///
/// # Uses
///
/// 1. **Defaults under overrides.** A live defaults store (system config, a
///    shipped catalogue) sits under the user's overrides. A change to the
///    defaults shows through wherever the user has not overridden, and the
///    overrides *and deletes* survive a restart: make the cascade with
///    [`persisted`](Self::persisted) and its layer lives at a path in a
///    store, written there before each change shows (a
///    `structfs-json-store` `BackedStore` with `Durability::Synced` makes
///    that durable), and restored from there.
/// 2. **Sandbox / fork.** Many copy-on-write views over one shared base (a
///    [`Shared`] handle, say). A view's edits never touch the base; drop the
///    view to throw it away, or commit it with [`Layer::write_to`].
/// 3. **Tiers.** system < org < user, built by stacking:
///    `Cascade::new(Cascade::new(system))` is org over system, and the user
///    tier is a third `Cascade` over that. The middle tier is edited through
///    [`lower_mut`](Self::lower_mut).
///
/// ```
/// use structfs_core_store::{path, Cascade, MemoryStore, Reader, Record, Shared, Value, Writer};
///
/// let mut defaults = MemoryStore::new();
/// defaults.write(&path!("theme"), Record::parsed(Value::from("dark")))?;
/// defaults.write(&path!("font"), Record::parsed(Value::from("mono")))?;
///
/// // The layer lives at `layers/config` in a store (here in memory; a
/// // `BackedStore` keeps it in a file).
/// let saved = Shared::new(MemoryStore::new());
/// let mut config = Cascade::persisted(defaults, saved.clone(), path!("layers/config"))?;
/// // Each write reaches the store before the cascade shows it.
/// config.write(&path!("theme"), Record::parsed(Value::from("light")))?;
/// config.write(&path!("font"), Record::parsed(Value::Null))?;
///
/// // After a restart: the layer is restored from the store.
/// let (_, defaults) = config.into_parts();
/// let mut config = Cascade::persisted(defaults, saved.clone(), path!("layers/config"))?;
///
/// let read = |c: &mut Cascade<MemoryStore>, p| c.read(&p).unwrap().map(|r| r.as_value().unwrap().clone());
/// assert_eq!(read(&mut config, path!("theme")), Some(Value::from("light")));
/// assert_eq!(read(&mut config, path!("font")), None); // the delete persisted
///
/// // The defaults are live: new keys show through.
/// config.lower_mut().write(&path!("size"), Record::parsed(Value::from(12i64)))?;
/// assert_eq!(read(&mut config, path!("size")), Some(Value::from(12i64)));
/// # Ok::<(), structfs_core_store::Error>(())
/// ```
///
/// # API
///
/// [`new`](Self::new) starts with an empty layer, [`with_layer`](Self::with_layer)
/// restores one, and [`persisted`](Self::persisted) keeps it at a path in a
/// store; [`layer`](Self::layer), [`lower`](Self::lower),
/// [`lower_mut`](Self::lower_mut) and [`into_parts`](Self::into_parts)
/// expose the parts; [`revert`](Self::revert) drops the layer's edits at and
/// beneath a path. Persisted, a write or revert that changes the layer
/// builds the new layer, writes its [`Layer::to_value`] to the store, and
/// only then adopts it: if that write fails the call returns its error and
/// the cascade reads exactly as before, though the store may have taken the
/// change ([`persisted`](Self::persisted) says how to reconcile, with
/// [`store_mut`](Self::store_mut) and [`reload`](Self::reload)). Otherwise
/// the layer is edited in place. On the layer, [`Layer::apply`] squashes it onto a
/// snapshot of the lower store's root and [`Layer::write_to`] commits it into
/// a store. For detached (async) access, wrap the cascade in [`Shared`]:
/// `Shared::new(cascade)` implements `DetachedReader`/`DetachedWriter`.
///
/// # Rules
///
/// - **Data, not actions.** A cascade layers data. Its lower store is never
///   written, so an action path beneath it (an HTTP broker's request write,
///   `sys/fs/open`) silently records its write in the layer instead of
///   acting. Put action stores beside a cascade (an `OverlayStore` mount),
///   not under it.
/// - **The lower store navigates values as [`Value::get`] does.** Beneath
///   an atomic value (a scalar, an array, a link) only an index or a link's
///   `path`/`type` reads anything. A lens store that serves a scalar at `p`
///   and still answers `p/<name>` (an fs handle's content beside its
///   `meta`) breaks that: a delete or a deep write beneath such a node does
///   not read as documented. Mount lens stores beside a cascade too.
/// - **Links are inlined where the layer touches their target.** A lower
///   listing that abbreviates its child `p/k` with a link `{path: q}`
///   asserts `read(p/k) == read(q)` (a [`Reference`]'s path is relative to
///   the root of the store that minted it, taken here to be the lower
///   store). Once the layer has a node at, above or beneath `q`, or a
///   transparent map above `q` cuts the lower store off (it stands over a
///   lower non-map), that no longer holds in the merged view, so the merged
///   listing carries the lower value of `p/k` in the link's place, the way
///   copy-up breaks a hard link. The check is a walk of the layer (probing
///   the lower store's kind only where a cut is possible); the lower value
///   is read only when it hits. Links are not followed: `read(p/k)` still reads the lower
///   store at `p/k`.
/// - **Whiteouts are unconditional.** A `Null` write records a `Delete`
///   without asking the lower store whether it has anything there, or
///   whether its parent exists, so "the user deleted this" keeps holding
///   when the lower store gains the path later. A whiteout removes a map
///   key: if the lower store later puts something other than a map at its
///   parent (`"disabled"`, an array), that value shows through whole, and
///   if it removes the parent, the parent reads absent. Deletes inside an atomic value the lower store holds
///   follow the copy-up rule instead (a delete that removes nothing there
///   records nothing).
/// - Errors from the lower store propagate, `NoRoute` included. A raw
///   record the layer must merge into or edit is `UnsupportedFormat`: the
///   write that would first merge into it is refused (the first write
///   beneath a lower map reads that map once to check), and a read that
///   must merge into one (the lower store turned it raw later) fails. One
///   the layer does not touch passes through unchanged (its links are not
///   inlined).
/// - If the lower store turns a node the layer merges into (a transparent
///   map) into something other than a map, the cascade shows the layer's
///   children there and nothing of the lower store beneath it.
pub struct Cascade<L> {
    lower: L,
    layer: Layer,
    /// Where [`persisted`](Self::persisted) keeps the layer.
    persist: Option<(Box<dyn PersistStore>, Path)>,
}

/// A persisted cascade's store, kept so the caller can reach it by type
/// ([`Cascade::store_mut`]).
trait PersistStore: Store {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any;
    fn as_store_mut(&mut self) -> &mut dyn Store;
}

impl<S: Store + 'static> PersistStore for S {
    fn as_any_mut(&mut self) -> &mut dyn std::any::Any {
        self
    }
    fn as_store_mut(&mut self) -> &mut dyn Store {
        self
    }
}

/// The layer `store` holds at `at` (empty if nothing).
fn load_layer<S: Store + ?Sized>(store: &mut S, at: &Path) -> Result<Layer, Error> {
    match parsed(store.read(at)?)? {
        None => Ok(Layer::new()),
        Some(value) => Layer::from_value(&value),
    }
}

/// The copy-on-write upper layer of a [`Cascade`]: its sets, deletes and
/// opaque or transparent maps, keyed by raw map keys (not encoded path
/// components).
///
/// An empty layer reads as its lower store. A layer is plain data:
/// `Clone`, comparable, and serde-serialisable, so a caller can persist it
/// anywhere and restore it with [`Cascade::with_layer`], or have the cascade
/// keep it at a path in a store with [`Cascade::persisted`]. As a value it
/// has a stable encoding: [`Layer::to_value`].
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "LayerShape")]
pub struct Layer {
    root: Option<LayerNode>,
}

/// [`Layer`]'s serde shape, checked on the way in.
#[derive(serde::Deserialize)]
struct LayerShape {
    root: Option<LayerNode>,
}

impl TryFrom<LayerShape> for Layer {
    type Error = Error;

    fn try_from(shape: LayerShape) -> Result<Self, Error> {
        let layer = Layer { root: shape.root };
        layer.check()?;
        Ok(layer)
    }
}

/// One node of a [`Layer`].
///
/// A cascade only makes these shapes, and decoding a layer
/// ([`Layer::from_value`] or serde) refuses others: a `Set` never holds a
/// mergeable map (that is an opaque map), an opaque map holds no
/// transparent map, `Whiteouts` or `Delete` (deleting inside one removes
/// the child), `Whiteouts` hold only `Delete`s and `Whiteouts`, and no
/// transparent map or `Whiteouts` is empty (edits remove those). So a
/// decoded layer is one some history of edits produces.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerNode {
    /// An atomic value (a scalar, an array or a link, never a mergeable
    /// map): the path reads as this value, and beneath it as its parts.
    Set(Value),
    /// A whiteout: absent at and beneath the path, whatever the lower store
    /// holds.
    Delete,
    /// A map. An opaque map answers alone, from its children (the result of
    /// writing a whole map); a transparent one merges its children over the
    /// lower store's map at its path (the result of deeper writes).
    Map {
        /// Whether the lower store is hidden beneath this map.
        opaque: bool,
        /// The children, keyed by raw map key.
        children: BTreeMap<String, LayerNode>,
    },
    /// A transparent map created only to hold whiteouts: the intermediates
    /// a delete creates (a delete creates no parent). It holds
    /// only `Delete`s and further `Whiteouts`, and shows nothing of its own:
    /// where the lower store holds a map it merges like a transparent map
    /// (its whiteouts remove their keys), and anywhere else (nothing, a
    /// scalar, an array, a link) the path reads as the lower store does. A
    /// write of anything else through it turns it into a transparent `Map`.
    Whiteouts(BTreeMap<String, LayerNode>),
}

type Entries = BTreeMap<String, Value>;
type Children = BTreeMap<String, LayerNode>;

/// Whether `map` is a map a [`Cascade`] merges: data, not a link (a map of
/// only a string `path` and optional `type`, read as a whole).
fn mergeable(map: &Entries) -> bool {
    !(matches!(map.get("path"), Some(Value::String(_)))
        && map.keys().all(|k| k == "path" || k == "type"))
}

/// Whether `value` is a link-shaped map.
fn is_link(value: &Value) -> bool {
    matches!(value, Value::Map(map) if !mergeable(map))
}

/// Whether `component` could name a child of something other than a map:
/// an array element (an index) or a link's field (`path`, `type`).
fn may_address_non_map(component: &str) -> bool {
    PathComponent::index_of(component).is_some() || component == "path" || component == "type"
}

/// Whether `names`, each an index, `path` or `type`, could list something
/// other than a map: an array's `0..n`, or a link's fields alone.
fn may_be_non_map(names: &[String]) -> bool {
    let fields = names
        .iter()
        .filter(|name| *name == "path" || *name == "type")
        .count();
    if fields > 0 {
        return fields == names.len();
    }
    let mut seen = vec![false; names.len()];
    names.iter().all(|name| {
        PathComponent::index_of(name)
            .and_then(|index| seen.get_mut(index))
            .is_some_and(|slot| !std::mem::replace(slot, true))
    })
}

fn not_a_key(component: &str) -> Error {
    Error::invalid_argument(format!(
        "'{component}' is not the PathComponent::encode spelling of any key"
    ))
}

/// A read's value, or `UnsupportedFormat` for a raw record.
fn parsed(record: Option<Record>) -> Result<Option<Value>, Error> {
    match record {
        None => Ok(None),
        Some(Record::Parsed(value)) => Ok(Some(value)),
        Some(raw) => Err(Error::UnsupportedFormat(raw.format())),
    }
}

/// What a store holds at a path, as far as a layer edit cares.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Missing,
    /// A mergeable map.
    Map,
    /// A scalar, an array or a link.
    Atomic,
}

/// What `store` holds at `at`. A listing only a map can have settles it
/// without reading the value: a name that is neither an index nor `path` or
/// `type`, indices that are not exactly `0..n` (an array's), or indices
/// beside `path`/`type`. Otherwise (`0..n`, an empty listing, a link's
/// fields) the value is read: names alone cannot tell an array from a map
/// keyed `0..n`. A `Null` root counts as missing, as `MemoryStore` treats it
/// for writes beneath it.
fn kind_of<R: Reader + ?Sized>(store: &mut R, at: &Path) -> Result<Kind, Error> {
    let names = store.read_children(at)?;
    kind_listed(store, at, names.as_deref())
}

/// [`kind_of`] given `names`, the store's listing at `at`.
fn kind_listed<R: Reader + ?Sized>(
    store: &mut R,
    at: &Path,
    names: Option<&[String]>,
) -> Result<Kind, Error> {
    let Some(names) = names else {
        return Ok(Kind::Missing);
    };
    if names.iter().any(|name| !may_address_non_map(name)) || !may_be_non_map(names) {
        return Ok(Kind::Map);
    }
    Ok(match parsed(store.read(at)?)? {
        None => Kind::Missing,
        Some(Value::Map(map)) if mergeable(&map) => Kind::Map,
        Some(Value::Null) if at.is_empty() => Kind::Missing,
        Some(_) => Kind::Atomic,
    })
}

impl LayerNode {
    fn transparent() -> Self {
        LayerNode::Map {
            opaque: false,
            children: Children::new(),
        }
    }

    /// A missing intermediate on the way to a new node: `Whiteouts` for a
    /// whiteout, a transparent map for anything else.
    fn intermediate(whiteout: bool) -> Self {
        if whiteout {
            LayerNode::Whiteouts(Children::new())
        } else {
            LayerNode::transparent()
        }
    }

    /// This node in [`Layer::to_value`]'s encoding.
    fn encode(&self) -> Value {
        let children = |children: &Children| {
            Value::Map(
                children
                    .iter()
                    .map(|(key, child)| (key.clone(), child.encode()))
                    .collect(),
            )
        };
        let tagged =
            |tag: &str, value: Value| Value::Map(Entries::from([(tag.to_string(), value)]));
        match self {
            LayerNode::Set(value) => tagged("set", value.clone()),
            LayerNode::Delete => Value::from("delete"),
            LayerNode::Map {
                opaque,
                children: c,
            } => tagged(
                "map",
                Value::Map(Entries::from([
                    ("opaque".to_string(), Value::Bool(*opaque)),
                    ("children".to_string(), children(c)),
                ])),
            ),
            LayerNode::Whiteouts(c) => tagged("whiteouts", children(c)),
        }
    }

    /// Decode [`encode`](Self::encode)'s form; `at` is the keys walked so
    /// far, for the error.
    fn decode(value: &Value, at: &mut Vec<String>) -> Result<Self, Error> {
        let malformed = |at: &[String], what: &str| {
            Error::invalid_argument(format!("not a Cascade layer: {what} at /{}", at.join("/")))
        };
        let children = |value: &Value, at: &mut Vec<String>| -> Result<Children, Error> {
            let Value::Map(entries) = value else {
                return Err(malformed(at, "children are not a map"));
            };
            entries
                .iter()
                .map(|(key, child)| {
                    at.push(key.clone());
                    let node = LayerNode::decode(child, at);
                    at.pop();
                    Ok((key.clone(), node?))
                })
                .collect()
        };
        if matches!(value, Value::String(tag) if tag == "delete") {
            return Ok(LayerNode::Delete);
        }
        let Value::Map(entries) = value else {
            return Err(malformed(at, "a node is neither \"delete\" nor a map"));
        };
        let mut tagged = entries.iter();
        let (Some((tag, body)), None) = (tagged.next(), tagged.next()) else {
            return Err(malformed(at, "a node map does not have exactly one key"));
        };
        match tag.as_str() {
            "set" => Ok(LayerNode::Set(body.clone())),
            "whiteouts" => Ok(LayerNode::Whiteouts(children(body, at)?)),
            "map" => {
                let fields = match body {
                    Value::Map(fields) if fields.len() == 2 => fields,
                    _ => return Err(malformed(at, "a map node is not {opaque, children}")),
                };
                let Some(Value::Bool(opaque)) = fields.get("opaque") else {
                    return Err(malformed(at, "a map node's opaque is not a bool"));
                };
                let Some(beneath) = fields.get("children") else {
                    return Err(malformed(at, "a map node has no children"));
                };
                Ok(LayerNode::Map {
                    opaque: *opaque,
                    children: children(beneath, at)?,
                })
            }
            _ => Err(malformed(at, &format!("unknown node kind {tag:?}"))),
        }
    }

    /// Refuse shapes no cascade makes; `at` is the keys walked so far.
    fn check(&self, at: &mut Vec<String>) -> Result<(), Error> {
        let refuse = |at: &[String], what: &str| {
            Err(Error::invalid_argument(format!(
                "not a Cascade layer: {what} at /{}",
                at.join("/")
            )))
        };
        let children = match self {
            LayerNode::Set(Value::Map(map)) if mergeable(map) => {
                return refuse(at, "a set holds a map");
            }
            LayerNode::Set(_) | LayerNode::Delete => return Ok(()),
            LayerNode::Map { children, .. } | LayerNode::Whiteouts(children) => children,
        };
        if self.is_empty_transparent() {
            return refuse(at, "an empty transparent map or whiteouts");
        }
        for (key, child) in children {
            at.push(key.clone());
            match (self, child) {
                (LayerNode::Whiteouts(_), LayerNode::Delete | LayerNode::Whiteouts(_)) => {}
                (LayerNode::Whiteouts(_), _) => {
                    return refuse(at, "whiteouts hold something other than deletes");
                }
                (LayerNode::Map { opaque: true, .. }, child)
                    if child.transparent_children().is_some() =>
                {
                    return refuse(at, "an opaque map holds a transparent map or whiteouts");
                }
                (LayerNode::Map { opaque: true, .. }, LayerNode::Delete) => {
                    return refuse(at, "an opaque map holds a delete");
                }
                _ => {}
            }
            child.check(at)?;
            at.pop();
        }
        Ok(())
    }

    /// The children of a node reads merge into the lower store (a
    /// transparent map or `Whiteouts`).
    fn transparent_children(&self) -> Option<&Children> {
        match self {
            LayerNode::Map {
                opaque: false,
                children,
            }
            | LayerNode::Whiteouts(children) => Some(children),
            _ => None,
        }
    }

    /// The node a written value becomes: an opaque map for a mergeable map,
    /// a `Set` for anything else.
    fn from_value(value: Value) -> Self {
        match value {
            Value::Map(map) if mergeable(&map) => LayerNode::Map {
                opaque: true,
                children: map
                    .into_iter()
                    .map(|(key, value)| (key, LayerNode::from_value(value)))
                    .collect(),
            },
            value => LayerNode::Set(value),
        }
    }

    /// The value this node shows on its own, with nothing beneath it.
    fn materialize(&self) -> Option<Value> {
        match self {
            LayerNode::Set(value) => Some(value.clone()),
            LayerNode::Delete | LayerNode::Whiteouts(_) => None,
            LayerNode::Map { children, .. } => Some(Value::Map(
                children
                    .iter()
                    .filter_map(|(key, child)| Some((key.clone(), child.materialize()?)))
                    .collect(),
            )),
        }
    }

    /// `rest` beneath a node that answers alone.
    fn get_alone(&self, rest: &Path) -> Option<Value> {
        let mut node = self;
        for (depth, component) in rest.iter().enumerate() {
            match node {
                LayerNode::Set(value) => return value.get(&rest.slice(depth, rest.len())).cloned(),
                LayerNode::Delete | LayerNode::Whiteouts(_) => return None,
                LayerNode::Map { children, .. } => {
                    node = children.get(PathComponent::key_of(component)?.as_ref())?
                }
            }
        }
        node.materialize()
    }

    /// This node squashed onto `lower`, the lower store's value at its path.
    fn apply(&self, lower: Option<Value>) -> Option<Value> {
        let Some(children) = self.transparent_children() else {
            return self.materialize();
        };
        let mut entries = match lower {
            Some(Value::Map(map)) if mergeable(&map) => map,
            // Whiteouts over anything but a map are inert.
            lower if matches!(self, LayerNode::Whiteouts(_)) => return lower,
            _ => Entries::new(),
        };
        for (key, child) in children {
            let under = entries.remove(key);
            if let Some(shown) = child.apply(under) {
                entries.insert(key.clone(), shown);
            }
        }
        Some(Value::Map(entries))
    }

    fn write_to<W: Store + ?Sized>(&self, store: &mut W, at: &Path) -> Result<(), Error> {
        if let Some(children) = self.transparent_children() {
            if kind_of(store, at)? == Kind::Map {
                for (key, child) in children {
                    child.write_to(store, &at.child(PathComponent::encode(key)))?;
                }
                return Ok(());
            }
            if matches!(self, LayerNode::Whiteouts(_)) {
                return Ok(());
            }
        }
        let value = self.materialize().unwrap_or(Value::Null);
        store.write(at, Record::parsed(value))?;
        Ok(())
    }

    fn is_empty_transparent(&self) -> bool {
        self.transparent_children().is_some_and(Children::is_empty)
    }
}

impl Layer {
    /// An empty layer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the layer holds no edits (its cascade reads as its lower
    /// store).
    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    /// The node at the root, if the layer holds edits.
    pub fn root(&self) -> Option<&LayerNode> {
        self.root.as_ref()
    }

    /// The layer as a [`Value`], to keep in a store. This encoding is
    /// stable:
    ///
    /// - an empty layer is `Null` (written to a store, it deletes);
    /// - otherwise the root node, where a node is
    ///   - `Set(v)`: `{"set": v}`,
    ///   - `Delete`: the string `"delete"`,
    ///   - `Map { opaque, children }`:
    ///     `{"map": {"opaque": bool, "children": {key: node, ...}}}`,
    ///   - `Whiteouts(children)`: `{"whiteouts": {key: node, ...}}`,
    ///
    ///   with children keyed by raw map key. That is [`LayerNode`]'s serde
    ///   form.
    pub fn to_value(&self) -> Value {
        self.root.as_ref().map_or(Value::Null, LayerNode::encode)
    }

    /// Decode [`to_value`](Self::to_value)'s encoding. `Null` is an empty
    /// layer; anything that is not the encoding, or a node shape no cascade
    /// makes (see [`LayerNode`]: a `Whiteouts` holding anything but
    /// `Delete`s and `Whiteouts`, a `Set` holding a mergeable map, an
    /// opaque map holding a transparent map, `Whiteouts` or `Delete`, an
    /// empty transparent map or `Whiteouts`), is `InvalidArgument`, so
    /// `from_value` is a strict inverse of [`to_value`](Self::to_value).
    /// Serde deserialisation checks the same shapes.
    pub fn from_value(value: &Value) -> Result<Self, Error> {
        let layer = Self {
            root: match value {
                Value::Null => None,
                node => Some(LayerNode::decode(node, &mut Vec::new())?),
            },
        };
        layer.check()?;
        Ok(layer)
    }

    /// Refuse node shapes no cascade makes.
    fn check(&self) -> Result<(), Error> {
        match &self.root {
            None => Ok(()),
            Some(root) => root.check(&mut Vec::new()),
        }
    }

    /// The layer squashed onto `lower`, a snapshot of the lower store's
    /// root: what the cascade's root reads as over a lower store holding
    /// that snapshot. Links in the snapshot are data here.
    pub fn apply(&self, lower: Option<Value>) -> Option<Value> {
        match &self.root {
            None => lower,
            Some(node) => node.apply(lower),
        }
    }

    /// Commit the layer into `store`, so that `store` reads as a cascade of
    /// this layer over it did: a `Set` is written, a `Delete` writes `Null`,
    /// an opaque map writes the map it shows, and a transparent map recurses
    /// into its children where `store` holds a map (elsewhere it writes the
    /// map it shows, as the cascade reads it). `Whiteouts` recurse the same
    /// way where `store` holds a map and write nothing elsewhere. `store` is
    /// read only to
    /// decide that. Stops at the first failed write, leaving the earlier
    /// ones in place.
    pub fn write_to<W: Store + ?Sized>(&self, store: &mut W) -> Result<(), Error> {
        match &self.root {
            None => Ok(()),
            Some(node) => node.write_to(store, &crate::path!("")),
        }
    }

    /// Install `node` at `at`. Missing intermediates become transparent
    /// maps, except those of a `Delete` at depths `whiteouts_from` and
    /// beyond (where the cascade showed nothing), which become `Whiteouts`.
    /// Anything but a `Delete` turns the `Whiteouts` it passes through
    /// transparent. Planned edits only pass through maps.
    fn put(&mut self, at: &Path, node: LayerNode, whiteouts_from: usize) {
        if at.is_empty() {
            self.root = Some(node);
            return;
        }
        let put = Put {
            asserting: node != LayerNode::Delete,
            whiteouts_from,
        };
        let root = self.root.get_or_insert_with(|| put.intermediate(0));
        put_beneath(root, at, 0, node, put);
    }

    fn edit(&mut self, edit: Edit) -> bool {
        match edit {
            Edit::Keep => false,
            Edit::Put(at, node) => {
                self.put(&at, node, usize::MAX);
                true
            }
            Edit::Whiteout(at, from) => {
                self.put(&at, LayerNode::Delete, from);
                true
            }
            Edit::Remove(at) => self.remove(&at),
        }
    }

    /// Remove the node at `at` and any transparent maps that leaves empty.
    /// Descends only through maps.
    fn remove(&mut self, at: &Path) -> bool {
        if at.is_empty() {
            return self.root.take().is_some();
        }
        let Some(root) = self.root.as_mut() else {
            return false;
        };
        let removed = remove_beneath(root, at, 0);
        if root.is_empty_transparent() {
            self.root = None;
        }
        removed
    }
}

/// How [`Layer::put`] treats the intermediates on its way.
#[derive(Clone, Copy)]
struct Put {
    /// Whether the node shows something (anything but a `Delete`).
    asserting: bool,
    /// The depth from which a `Delete`'s missing intermediates are
    /// `Whiteouts`.
    whiteouts_from: usize,
}

impl Put {
    /// A missing intermediate at `depth`.
    fn intermediate(self, depth: usize) -> LayerNode {
        LayerNode::intermediate(!self.asserting && depth >= self.whiteouts_from)
    }
}

fn put_beneath(parent: &mut LayerNode, at: &Path, depth: usize, node: LayerNode, put: Put) {
    match parent {
        LayerNode::Map { .. } => {}
        LayerNode::Whiteouts(children) if put.asserting => {
            *parent = LayerNode::Map {
                opaque: false,
                children: std::mem::take(children),
            };
        }
        LayerNode::Whiteouts(_) => {}
        _ => *parent = put.intermediate(depth),
    }
    let (LayerNode::Map { children, .. } | LayerNode::Whiteouts(children)) = parent else {
        return;
    };
    let component = &at[depth];
    let key = PathComponent::key_of(component)
        .map_or_else(|| component.to_string(), std::borrow::Cow::into_owned);
    if depth + 1 == at.len() {
        children.insert(key, node);
        return;
    }
    let child = children
        .entry(key)
        .or_insert_with(|| put.intermediate(depth + 1));
    put_beneath(child, at, depth + 1, node, put);
}

fn remove_beneath(parent: &mut LayerNode, at: &Path, depth: usize) -> bool {
    let (LayerNode::Map { children, .. } | LayerNode::Whiteouts(children)) = parent else {
        return false;
    };
    let Some(key) = PathComponent::key_of(&at[depth]) else {
        return false;
    };
    if depth + 1 == at.len() {
        return children.remove(key.as_ref()).is_some();
    }
    let Some(child) = children.get_mut(key.as_ref()) else {
        return false;
    };
    let removed = remove_beneath(child, at, depth + 1);
    if child.is_empty_transparent() {
        children.remove(key.as_ref());
    }
    removed
}

/// Where a path meets a [`Layer`].
enum Meet<'a> {
    /// A node that answers alone (a `Set`, a `Delete` or an opaque map) at
    /// this depth, at or above the path.
    Alone(usize, &'a LayerNode),
    /// A transparent map or `Whiteouts` at the path itself.
    Merge(&'a LayerNode),
    /// No node at this depth (at or above the path); every node above it
    /// is a transparent map or `Whiteouts`.
    Below(usize),
}

/// What the lower store's kind at a depth on the way decides.
#[derive(Clone, Copy, PartialEq)]
enum Probe {
    /// A transparent map stands there while the path goes on through a
    /// name a non-map could have (an index, `path`, `type`): if the lower
    /// node is not a map, the lower store shows nothing beneath it.
    Cut,
    /// `Whiteouts` stand there: if the lower node is atomic (a scalar, an
    /// array, a link) they are inert, and the lower store shows through.
    Whiteouts,
}

/// The depths on a walk where the lower store's kind may change the
/// answer, each with whether the path goes on through a name a non-map
/// could have. [`Probes::settle`] decides, reading the lower store only when
/// asked: a node that answers alone (with no `Whiteouts` above it), or a
/// lower read that finds nothing, never needs it.
struct Probes(Vec<(usize, Probe, bool)>);

/// What [`Probes::settle`] found.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Settled {
    /// The layer answers as walked.
    Layer,
    /// A transparent map at this depth cuts the lower store off beneath it.
    Hidden(usize),
    /// `Whiteouts` at this depth stand over an atomic lower value: from
    /// here down the path reads as the lower store does.
    Through(usize),
}

impl Probes {
    /// Whether the walk can only end as the layer answers it.
    fn none(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether any `Whiteouts` stand on the walk.
    fn whiteouts(&self) -> bool {
        self.0
            .iter()
            .any(|(_, probe, _)| *probe == Probe::Whiteouts)
    }

    /// Settle the walk: the shallowest probe that decides wins.
    ///
    /// For a read that found something in the lower store at `path` (its
    /// `found` is true), only probes where the path goes on through an
    /// index, `path` or `type` can decide: an atomic lower node has children
    /// by no other name, so beneath one reached by another name the lower
    /// store holds nothing. A write settles every probe.
    fn settle<L: Reader + ?Sized>(
        &self,
        lower: &mut L,
        path: &Path,
        found: bool,
    ) -> Result<Settled, Error> {
        for &(depth, probe, non_map_name) in &self.0 {
            if found && !non_map_name {
                continue;
            }
            let kind = kind_of(lower, &path.slice(0, depth))?;
            match probe {
                Probe::Cut if kind != Kind::Map => return Ok(Settled::Hidden(depth)),
                Probe::Whiteouts if kind == Kind::Atomic => return Ok(Settled::Through(depth)),
                _ => {}
            }
        }
        Ok(Settled::Layer)
    }
}

/// Walk `layer` along `path`, noting the [`Probes`] on the way.
fn meet<'a>(layer: &'a Layer, path: &Path) -> (Meet<'a>, Probes) {
    let mut probes = Probes(Vec::new());
    let Some(mut node) = layer.root.as_ref() else {
        return (Meet::Below(0), probes);
    };
    let mut depth = 0;
    loop {
        let Some(children) = node.transparent_children() else {
            return (Meet::Alone(depth, node), probes);
        };
        if depth == path.len() {
            return (Meet::Merge(node), probes);
        }
        let component = &path[depth];
        let non_map_name = may_address_non_map(component);
        if matches!(node, LayerNode::Whiteouts(_)) {
            probes.0.push((depth, Probe::Whiteouts, non_map_name));
        } else if non_map_name {
            probes.0.push((depth, Probe::Cut, true));
        }
        match PathComponent::key_of(component).and_then(|key| children.get(key.as_ref())) {
            Some(child) => node = child,
            None => return (Meet::Below(depth + 1), probes),
        }
        depth += 1;
    }
}

#[cfg(test)]
fn has_link(value: &Value) -> bool {
    match value {
        Value::Map(map) => !mergeable(map) || map.values().any(has_link),
        Value::Array(items) => items.iter().any(has_link),
        _ => false,
    }
}

/// Whether the cascade's read of `target` may differ from the lower
/// store's: the layer has a node at it, beneath it, or above it answering
/// alone, or a transparent map above it cuts the lower store off (and no
/// inert `Whiteouts` above that let the lower store through).
fn touched<L: Reader + ?Sized>(lower: &mut L, layer: &Layer, target: &Path) -> Result<bool, Error> {
    let (found, probes) = meet(layer, target);
    Ok(match probes.settle(lower, target, true)? {
        Settled::Hidden(_) => true,
        Settled::Through(_) => false,
        Settled::Layer => !matches!(found, Meet::Below(_)),
    })
}

/// Which lower links to inline.
#[derive(Clone, Copy, PartialEq)]
enum Links {
    /// Those whose target the layer touches (a read).
    Touched,
    /// Every one (a copy-up: the copy holds what each path reads as).
    All,
}

/// Inline the links beneath `value`, the lower store's value at `at`, in
/// one pass over its containers (scalars are skipped without a call).
fn inline_beneath<L: Reader + ?Sized>(
    lower: &mut L,
    layer: &Layer,
    value: &mut Value,
    at: &Path,
    links: Links,
) -> Result<(), Error> {
    match value {
        Value::Map(map) if mergeable(map) => {
            for (key, child) in map.iter_mut() {
                if matches!(child, Value::Map(_) | Value::Array(_)) {
                    let child_at = at.child(PathComponent::encode(key));
                    inline_at(lower, layer, child, &child_at, links)?;
                }
            }
        }
        Value::Array(items) => {
            for (index, child) in items.iter_mut().enumerate() {
                if matches!(child, Value::Map(_) | Value::Array(_)) {
                    inline_at(lower, layer, child, &at.child(index), links)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// `value`, the lower store's listing of its child at `at`: a link to inline
/// becomes the lower store's own read of `at`.
fn inline_at<L: Reader + ?Sized>(
    lower: &mut L,
    layer: &Layer,
    value: &mut Value,
    at: &Path,
    links: Links,
) -> Result<(), Error> {
    if is_link(value) {
        let inline = match links {
            Links::All => true,
            Links::Touched => {
                match Reference::from_value(value).and_then(|link| Path::parse(&link.path).ok()) {
                    Some(target) => touched(lower, layer, &target)?,
                    None => false,
                }
            }
        };
        if !inline {
            return Ok(());
        }
        match parsed(lower.read(at)?)? {
            Some(served) if !is_link(&served) => *value = served,
            _ => return Ok(()),
        }
    }
    inline_beneath(lower, layer, value, at, links)
}

/// The layer's `node` at `at` (a transparent map or `Whiteouts`) merged over
/// `under`, the lower store's value there.
fn merge<L: Reader + ?Sized>(
    lower: &mut L,
    layer: &Layer,
    node: &LayerNode,
    under: Option<Value>,
    at: &Path,
) -> Result<Option<Value>, Error> {
    let Some(children) = node.transparent_children() else {
        return Ok(node.materialize());
    };
    let weak = matches!(node, LayerNode::Whiteouts(_));
    let mut entries = match under {
        Some(Value::Map(map)) if mergeable(&map) => map,
        // Whiteouts over anything but a map are inert.
        Some(mut value) if weak => {
            inline_beneath(lower, layer, &mut value, at, Links::Touched)?;
            return Ok(Some(value));
        }
        None if weak => return Ok(None),
        _ => Entries::new(),
    };
    for (key, value) in entries.iter_mut() {
        if !children.contains_key(key) && matches!(value, Value::Map(_) | Value::Array(_)) {
            let child_at = at.child(PathComponent::encode(key));
            inline_at(lower, layer, value, &child_at, Links::Touched)?;
        }
    }
    for (key, child) in children {
        let under = entries.remove(key);
        let shown = if child.transparent_children().is_some() {
            let child_at = at.child(PathComponent::encode(key));
            // A listing's link abbreviates the child: merge into the child
            // itself.
            let under = match under {
                Some(link) if is_link(&link) => parsed(lower.read(&child_at)?)?,
                under => under,
            };
            merge(lower, layer, child, under, &child_at)?
        } else {
            child.materialize()
        };
        if let Some(shown) = shown {
            entries.insert(key.clone(), shown);
        }
    }
    Ok(Some(Value::Map(entries)))
}

/// A planned layer edit; applying one cannot fail.
enum Edit {
    Keep,
    Put(Path, LayerNode),
    /// A `Delete` whose missing intermediates from this depth on (where
    /// the cascade shows nothing) become `Whiteouts`.
    Whiteout(Path, usize),
    Remove(Path),
}

/// The write of `value` at `to`, where the layer's node (or the lack of
/// one) at `to` is what the write replaces.
fn land(to: &Path, value: Value) -> Edit {
    if value.is_null() {
        Edit::Put(to.clone(), LayerNode::Delete)
    } else {
        Edit::Put(to.clone(), LayerNode::from_value(value))
    }
}

/// The write of `value` at `to` beneath an absent node at `depth`.
fn fill(to: &Path, depth: usize, value: Value) -> Result<Edit, Error> {
    if value.is_null() {
        return Ok(Edit::Keep);
    }
    let mut fresh = Value::map();
    fresh.set(&to.slice(depth, to.len()), value)?;
    Ok(Edit::Put(to.slice(0, depth), LayerNode::from_value(fresh)))
}

/// The write of `value` at `to` beneath `held`, the atomic value at
/// `depth`, edited with `MemoryStore`'s `Value` methods.
fn edit_held(mut held: Value, to: &Path, depth: usize, value: Value) -> Result<Edit, Error> {
    let rest = to.slice(depth, to.len());
    if value.is_null() {
        if held.remove(&rest)?.is_none() {
            return Ok(Edit::Keep);
        }
    } else {
        held.set(&rest, value)?;
    }
    Ok(Edit::Put(to.slice(0, depth), LayerNode::from_value(held)))
}

/// The write of `value` at `to` beneath an opaque map whose `children` sit
/// at `depth`.
fn edit_alone(
    mut children: &Children,
    to: &Path,
    mut depth: usize,
    value: Value,
) -> Result<Edit, Error> {
    loop {
        let component = &to[depth];
        let Some(key) = PathComponent::key_of(component) else {
            return if value.is_null() {
                Ok(Edit::Keep)
            } else {
                Err(not_a_key(component))
            };
        };
        let child = children.get(key.as_ref());
        let at = to.slice(0, depth + 1);
        if depth + 1 == to.len() {
            return Ok(match child {
                _ if !value.is_null() => Edit::Put(at, LayerNode::from_value(value)),
                None | Some(LayerNode::Delete) => Edit::Keep,
                Some(_) => Edit::Remove(at),
            });
        }
        match child {
            Some(LayerNode::Map {
                children: beneath, ..
            }) => {
                children = beneath;
                depth += 1;
            }
            Some(LayerNode::Set(held)) => return edit_held(held.clone(), to, depth + 1, value),
            None | Some(LayerNode::Delete | LayerNode::Whiteouts(_)) => {
                return fill(to, depth + 1, value)
            }
        }
    }
}

impl<L> Cascade<L> {
    /// A cascade over `lower` with an empty layer.
    pub fn new(lower: L) -> Self {
        Self::with_layer(lower, Layer::default())
    }

    /// A cascade over `lower` with `layer` (a persisted layer, restored).
    pub fn with_layer(lower: L, layer: Layer) -> Self {
        Self {
            lower,
            layer,
            persist: None,
        }
    }

    /// A cascade over `lower` whose layer lives at `at` in `store`: restored
    /// from `store.read(at)` ([`Layer::from_value`]; nothing there, or
    /// `Null`, is an empty layer), and written back there
    /// ([`Layer::to_value`]) by every write or revert that changes it,
    /// before the cascade adopts it. An empty layer writes `Null`, deleting
    /// the value at `at`. Durability is the store's: a `structfs-json-store`
    /// `BackedStore` with `Durability::Synced`, say. Each change writes the
    /// whole layer, so it suits configuration-sized layers.
    ///
    /// **When the store write fails**, the cascade's write or revert returns
    /// the error and the cascade keeps its layer, but the store may still
    /// have taken the new one: a `BackedStore` whose save failed after the
    /// file was replaced has the refused layer on disk, and refuses further
    /// writes until `recover`. Its reads still serve the old layer, so the
    /// cascade cannot tell by reading. To reconcile, reach the store with
    /// [`store_mut`](Self::store_mut) (`recover` it, for a `BackedStore`),
    /// then [`reload`](Self::reload) to adopt the layer the store holds.
    ///
    /// Errors: the store's read error; `UnsupportedFormat` for a raw record
    /// at `at`; `InvalidArgument` for a value that is not a layer.
    pub fn persisted<S: Store + 'static>(lower: L, mut store: S, at: Path) -> Result<Self, Error> {
        let layer = load_layer(&mut store, &at)?;
        Ok(Self {
            lower,
            layer,
            persist: Some((Box::new(store), at)),
        })
    }

    /// The store a [`persisted`](Self::persisted) cascade keeps its layer
    /// in, if it is one and the store is an `S`: to recover it after a
    /// failed write, say. Writing the layer's path through it directly
    /// leaves the cascade stale until [`reload`](Self::reload).
    pub fn store_mut<S: Store + 'static>(&mut self) -> Option<&mut S> {
        let (store, _) = self.persist.as_mut()?;
        (**store).as_any_mut().downcast_mut()
    }

    /// Adopt the layer a [`persisted`](Self::persisted) cascade's store
    /// holds now (an empty layer if it holds nothing), as `persisted` reads
    /// it. A cascade that is not persisted is unchanged. On an error the
    /// cascade keeps its layer.
    pub fn reload(&mut self) -> Result<(), Error> {
        if let Some((store, at)) = self.persist.as_mut() {
            self.layer = load_layer((**store).as_store_mut(), at)?;
        }
        Ok(())
    }

    /// Apply `edit`: in place when not persisted; otherwise on a copy that
    /// is written to the store first and adopted only once written.
    /// Returns whether the layer changed.
    fn commit(&mut self, edit: Edit) -> Result<bool, Error> {
        let Some((store, at)) = self.persist.as_mut() else {
            return Ok(self.layer.edit(edit));
        };
        let mut next = self.layer.clone();
        if !next.edit(edit) {
            return Ok(false);
        }
        store.write(at, Record::parsed(next.to_value()))?;
        self.layer = next;
        Ok(true)
    }

    /// The layer of edits.
    pub fn layer(&self) -> &Layer {
        &self.layer
    }

    /// The lower store.
    pub fn lower(&self) -> &L {
        &self.lower
    }

    /// The lower store, to change it: it is live, and the change shows
    /// through wherever the layer does not cover it.
    pub fn lower_mut(&mut self) -> &mut L {
        &mut self.lower
    }

    /// Unwrap, returning `(layer, lower)`. A persistence store is dropped.
    pub fn into_parts(self) -> (Layer, L) {
        (self.layer, self.lower)
    }

    /// Drop the layer's edits at and beneath `path`, so it reads as the
    /// lower store again (beneath an opaque map, which the layer alone
    /// answers, it then reads absent). Edits above `path` stay: inside a
    /// `Set` or beneath a `Delete` there is nothing to revert. Returns
    /// whether anything changed. A [`persisted`](Self::persisted) cascade
    /// writes the change to its store first, and a failed write is returned
    /// with the layer unchanged.
    pub fn revert(&mut self, path: &Path) -> Result<bool, Error> {
        self.commit(Edit::Remove(path.clone()))
    }
}

/// `read_children` projected from `read`, as the trait's default does.
#[cfg(test)]
fn names_of_read<R: Reader + ?Sized>(
    store: &mut R,
    from: &Path,
) -> Result<Option<Vec<String>>, Error> {
    let Some(record) = store.read(from)? else {
        return Ok(None);
    };
    match record.as_value() {
        Some(value) => Ok(Some(crate::children::names_of_value(value))),
        None => Err(Error::UnsupportedFormat(record.format())),
    }
}

impl<L: Reader> Reader for Cascade<L> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        let lower = &mut self.lower;
        let layer = &self.layer;
        let (found, probes) = meet(layer, from);
        let value = match found {
            Meet::Alone(depth, node) if !probes.whiteouts() => {
                node.get_alone(&from.slice(depth, from.len()))
            }
            Meet::Alone(depth, node) => match lower.read(from)? {
                Some(record) if settle_found(lower, &probes, from)?.is_through() => {
                    return through(lower, layer, record, from);
                }
                _ => node.get_alone(&from.slice(depth, from.len())),
            },
            Meet::Merge(node) => {
                let under = match lower.read(from)? {
                    Some(record) => match settle_found(lower, &probes, from)? {
                        Settled::Through(_) => return through(lower, layer, record, from),
                        Settled::Hidden(_) => None,
                        Settled::Layer => parsed(Some(record))?,
                    },
                    None => None,
                };
                merge(lower, layer, node, under, from)?
            }
            Meet::Below(_) => {
                return match lower.read(from)? {
                    Some(record) if !settle_found(lower, &probes, from)?.is_hidden() => {
                        through(lower, layer, record, from)
                    }
                    _ => Ok(None),
                };
            }
        };
        Ok(value.map(Record::parsed))
    }

    fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
        let lower = &mut self.lower;
        match meet(&self.layer, from) {
            (Meet::Below(_), probes) => match lower.read_children(from)? {
                Some(_) if settle_found(lower, &probes, from)?.is_hidden() => Ok(None),
                names => Ok(names),
            },
            (Meet::Alone(depth, node), probes) => alone_names(lower, node, depth, &probes, from),
            (Meet::Merge(node), probes) => merged_names(lower, node, &probes, from),
        }
    }

    fn read_children_page(
        &mut self,
        from: &Path,
        offset: usize,
        limit: usize,
    ) -> Result<Option<crate::ChildPage>, Error> {
        crate::children::check_page_limit(limit)?;
        let lower = &mut self.lower;
        let names = match meet(&self.layer, from) {
            (Meet::Below(_), probes) => {
                return match lower.read_children_page(from, offset, limit)? {
                    Some(_) if settle_found(lower, &probes, from)?.is_hidden() => Ok(None),
                    page => Ok(page),
                };
            }
            (Meet::Alone(depth, node), probes) => alone_names(lower, node, depth, &probes, from)?,
            (Meet::Merge(node), probes) => merged_names(lower, node, &probes, from)?,
        };
        names
            .map(|names| crate::children::page_names(names, offset, limit))
            .transpose()
    }
}

impl Settled {
    fn is_hidden(self) -> bool {
        matches!(self, Settled::Hidden(_))
    }

    fn is_through(self) -> bool {
        matches!(self, Settled::Through(_))
    }
}

/// Settle `probes` for a read that found something in the lower store at
/// `from` (none to settle: the layer answers).
fn settle_found<L: Reader + ?Sized>(
    lower: &mut L,
    probes: &Probes,
    from: &Path,
) -> Result<Settled, Error> {
    if probes.none() {
        return Ok(Settled::Layer);
    }
    probes.settle(lower, from, true)
}

/// The lower store's `record` at `from`, a path the layer does not change,
/// with the links whose targets the layer touches inlined.
fn through<L: Reader + ?Sized>(
    lower: &mut L,
    layer: &Layer,
    record: Record,
    from: &Path,
) -> Result<Option<Record>, Error> {
    match record {
        Record::Parsed(mut value) if !layer.is_empty() => {
            inline_beneath(lower, layer, &mut value, from, Links::Touched)?;
            Ok(Some(Record::Parsed(value)))
        }
        record => Ok(Some(record)),
    }
}

/// The names at `from` beneath `node`, which answers alone at `depth`,
/// unless inert `Whiteouts` above it let the lower store through.
fn alone_names<L: Reader + ?Sized>(
    lower: &mut L,
    node: &LayerNode,
    depth: usize,
    probes: &Probes,
    from: &Path,
) -> Result<Option<Vec<String>>, Error> {
    if probes.whiteouts() {
        if let Some(listed) = lower.read_children(from)? {
            if settle_found(lower, probes, from)?.is_through() {
                return Ok(Some(listed));
            }
        }
    }
    Ok(node
        .get_alone(&from.slice(depth, from.len()))
        .map(|value| crate::children::names_of_value(&value)))
}

/// The names a read of `at` lists where the layer's `node` (a transparent
/// map or `Whiteouts`) merges into the lower store, built from the lower
/// store's names without reading its values (unless its listing cannot
/// tell a map from an array): the lower names if it holds a map there, less
/// the layer's deletes, plus the layer's children that show something.
fn merged_names<L: Reader + ?Sized>(
    lower: &mut L,
    node: &LayerNode,
    probes: &Probes,
    at: &Path,
) -> Result<Option<Vec<String>>, Error> {
    let Some(children) = node.transparent_children() else {
        return Ok(None);
    };
    let weak = matches!(node, LayerNode::Whiteouts(_));
    let listed = lower.read_children(at)?;
    let settled = match listed {
        Some(_) if !probes.none() => probes.settle(lower, at, true)?,
        _ => Settled::Layer,
    };
    let kind = match settled {
        Settled::Through(_) => return Ok(listed),
        Settled::Hidden(_) => Kind::Missing,
        Settled::Layer => kind_listed(lower, at, listed.as_deref())?,
    };
    // Raw key -> listed name, in key order as `names_of_value` lists.
    let mut names = BTreeMap::new();
    match (kind, listed) {
        (Kind::Map, Some(listed)) => {
            for name in listed {
                let key = PathComponent::key_of(&name)
                    .map_or_else(|| name.clone(), std::borrow::Cow::into_owned);
                names.insert(key, name);
            }
        }
        // Whiteouts over anything but a map are inert.
        (Kind::Atomic, listed) if weak => return Ok(listed),
        (Kind::Missing, _) if weak => return Ok(None),
        _ => {}
    }
    for (key, child) in children {
        match child {
            LayerNode::Delete => {
                names.remove(key);
            }
            // Shows something only where the lower store has the key.
            LayerNode::Whiteouts(_) => {}
            _ => {
                names
                    .entry(key.clone())
                    .or_insert_with(|| PathComponent::encode(key).into_string());
            }
        }
    }
    Ok(Some(names.into_values().collect()))
}

impl<L: Reader> Cascade<L> {
    /// Decide the layer edit for writing `value` at `to`, reading the lower
    /// store as needed. Nothing changes yet.
    fn plan(&mut self, to: &Path, value: Value) -> Result<Edit, Error> {
        let n = to.len();
        let (found, probes) = meet(&self.layer, to);
        // Writes settle every probe on the way when `Whiteouts` stand there
        // (inert ones over an atomic lower value let it through, so the
        // write edits that value as `MemoryStore` would), and the cuts for
        // a write that passes below the layer.
        let settled = if probes.whiteouts() || matches!(found, Meet::Below(depth) if depth < n) {
            probes.settle(&mut self.lower, to, false)?
        } else {
            Settled::Layer
        };
        if let Settled::Through(depth) = settled {
            return self.plan_below(to, depth, false, value);
        }
        match found {
            Meet::Merge(_) => Ok(land(to, value)),
            Meet::Alone(depth, _) if depth == n => Ok(land(to, value)),
            Meet::Alone(depth, LayerNode::Delete) => fill(to, depth, value),
            Meet::Alone(depth, LayerNode::Set(held)) => edit_held(held.clone(), to, depth, value),
            Meet::Alone(
                depth,
                LayerNode::Map { children, .. } | LayerNode::Whiteouts(children),
            ) => edit_alone(children, to, depth, value),
            Meet::Below(0) if n == 0 => Ok(land(to, value)),
            Meet::Below(depth) if depth == n => match PathComponent::key_of(&to[n - 1]) {
                Some(_) => Ok(land(to, value)),
                None if value.is_null() => Ok(Edit::Keep),
                None => Err(not_a_key(&to[n - 1])),
            },
            Meet::Below(depth) => self.plan_below(to, depth, settled.is_hidden(), value),
        }
    }

    /// [`plan`](Self::plan) where the layer has nothing from depth `top` on
    /// (above `to`), or only inert `Whiteouts` at `top`: the lower store
    /// decides whether the write passes through an atomic value (copy-up),
    /// lands on an existing parent, or creates intermediates. A delete
    /// lands even beneath something absent, so it holds if the lower store
    /// gains the path later; every intermediate it creates is `Whiteouts`,
    /// since a delete creates no parent.
    fn plan_below(
        &mut self,
        to: &Path,
        top: usize,
        cut: bool,
        value: Value,
    ) -> Result<Edit, Error> {
        let null = value.is_null();
        // The deepest node above `to` the lower store has.
        let mut deepest = None;
        if !cut {
            for depth in (top..to.len()).rev() {
                match kind_of(&mut self.lower, &to.slice(0, depth))? {
                    Kind::Missing => {}
                    kind => {
                        deepest = Some((depth, kind));
                        break;
                    }
                }
            }
        }
        // The highest atomic value above `to`: above the deepest node only
        // an array (through an index) or a link (through `path`/`type`)
        // can be one.
        let mut atomic = None;
        if let Some((bottom, kind)) = deepest {
            for depth in top..bottom {
                if may_address_non_map(&to[depth])
                    && kind_of(&mut self.lower, &to.slice(0, depth))? == Kind::Atomic
                {
                    atomic = Some(depth);
                    break;
                }
            }
            if atomic.is_none() && kind == Kind::Atomic {
                atomic = Some(bottom);
            }
        }
        if let Some(depth) = atomic {
            // Copy-up keeps content: every lower link inside the copy becomes
            // the value its path reads as, as copy-up breaks a hard link.
            let at = to.slice(0, depth);
            let mut held = parsed(self.read(&at)?)?
                .ok_or_else(|| Error::conflict("the lower store changed during the write"))?;
            inline_beneath(&mut self.lower, &self.layer, &mut held, &at, Links::All)?;
            return edit_held(held, to, depth, value);
        }
        if let Some(component) = to
            .iter()
            .skip(top)
            .find(|component| PathComponent::key_of(component).is_none())
        {
            return if null {
                Ok(Edit::Keep)
            } else {
                Err(not_a_key(component))
            };
        }
        // The layer is about to merge into the lower map at `bottom` for the
        // first time; refuse a raw record there now (`UnsupportedFormat`),
        // not on every read after. `kind_of` may have settled `Map` from its
        // listing alone.
        if let Some((bottom, Kind::Map)) = deepest {
            parsed(self.lower.read(&to.slice(0, bottom))?)?;
        }
        if null {
            // A delete creates no parent: every intermediate it needs is
            // `Whiteouts`, which show the lower store as it is now and later.
            return Ok(Edit::Whiteout(to.clone(), top));
        }
        Ok(land(to, value))
    }
}

impl<L: Reader> Writer for Cascade<L> {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        let value = data.into_value(&crate::NoCodec)?;
        let edit = self.plan(to, value)?;
        self.commit(edit)?;
        Ok(to.clone())
    }
}

/// A cloneable, shareable handle to a store.
///
/// `Reader`/`Writer` take `&mut self`, so sharing a store between owners
/// requires a lock. `Shared` is that lock, packaged: it implements the
/// store traits over `Arc<Mutex<S>>` so callers don't hand-roll the
/// wrapper. `SyncToAsync` (feature `async`) is the
/// same handle viewed through the async traits: it wraps a `Shared`, so both
/// share one lock and one poison policy.
///
/// # Poisoning
///
/// Lock poisoning is recovered from: a panic while holding the lock leaves
/// the store as it was mid-operation, and the next operation proceeds
/// against that state. This is the one policy every lock-holding wrapper in
/// this crate follows (`Shared`, `DetachedShared`, `SyncToAsync`, and
/// `SyncToAsyncLL` in the LL crate) — path-level operations are individually
/// atomic, so a half-applied operation is a stale value, not a corrupted
/// store.
pub struct Shared<S> {
    inner: Arc<Mutex<S>>,
}

impl<S> Shared<S> {
    /// Wrap a store for shared access.
    pub fn new(inner: S) -> Self {
        Self {
            inner: Arc::new(Mutex::new(inner)),
        }
    }

    /// Access the underlying store directly.
    pub fn lock(&self) -> std::sync::MutexGuard<'_, S> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The lock itself, for `SyncToAsync::inner`.
    #[cfg(feature = "async")]
    pub(crate) fn mutex(&self) -> &Mutex<S> {
        &self.inner
    }
}

impl<S> Clone for Shared<S> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<S: Reader> Reader for Shared<S> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        self.lock().read(from)
    }

    fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
        self.lock().read_children(from)
    }
    fn read_children_page(
        &mut self,
        from: &Path,
        offset: usize,
        limit: usize,
    ) -> Result<Option<crate::ChildPage>, Error> {
        self.lock().read_children_page(from, offset, limit)
    }
}

impl<S: Writer> Writer for Shared<S> {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        self.lock().write(to, data)
    }
}

/// A store that redacts matching paths on every read that can reach them.
///
/// A path matching any pattern is a *masked node*: it reads as the mask value
/// instead of its contents, and existence is preserved (a masked node that
/// exists reads `Some(mask)`, a missing one reads `None`). The redaction
/// holds for every read verb and every path that reaches the node:
///
/// - **the node itself** reads as the mask;
/// - **its descendants** read as the mask's own descendants (`None` for the
///   default scalar mask), and `read_children`/`read_children_page` of the
///   node list the mask's children (none for a scalar);
/// - **its ancestors** read with the node replaced by the mask in the
///   returned tree.
///
/// So the masked contents never leave the wrapper through reads *at the
/// paths the patterns match*, and the wrapper is read-consistent. Matching
/// is on the paths requested of this wrapper: a store that serves the same
/// node at several paths — an [`OverlayStore`](crate::overlay_store::OverlayStore)
/// redirect alias (`alias` to `data`), `MountStore`'s `ctx/help/<name>`
/// redirects to `<name>/docs` — exposes it unmasked at the other paths. Add
/// a pattern for every path that reaches the node, or wrap the store that
/// owns the node in `Masked` *before* mounting it, so every route reaches
/// it through the mask. What stays visible: the node's *name* (an
/// ancestor's listing still has the key, now holding the mask) and its
/// existence. A raw record that might contain a masked node cannot be
/// inspected, so such a read is `Error::UnsupportedFormat`; masked stores
/// must serve parsed records above masked nodes.
///
/// Writes pass through unchanged — masking is a read-side lens, not write
/// protection (wrap in [`ReadOnly`] for that).
///
/// Matching is **component-wise** via [`PathPattern`]: masking
/// `gate/api_key` does not mask `gate/api_key_other`, which a string
/// prefix check would. Map keys are matched by their address
/// ([`PathComponent::encode`](crate::PathComponent::encode)).
pub struct Masked<S> {
    inner: S,
    patterns: Vec<PathPattern>,
    mask: Value,
}

impl<S> Masked<S> {
    /// Mask paths matching `patterns` with the default `"[masked]"`.
    pub fn new(inner: S, patterns: Vec<PathPattern>) -> Self {
        Self::with_mask(inner, patterns, Value::from("[masked]"))
    }

    /// Mask with a custom mask value.
    pub fn with_mask(inner: S, patterns: Vec<PathPattern>, mask: Value) -> Self {
        Self {
            inner,
            patterns,
            mask,
        }
    }

    /// Unwrap, returning the inner store.
    pub fn into_inner(self) -> S {
        self.inner
    }

    /// The masked node at or above `path`, as `(node, rest)`: the shortest
    /// matching prefix and the part of `path` beneath it.
    fn masked_node(&self, path: &Path) -> Option<(Path, Path)> {
        (0..=path.len())
            .map(|k| path.slice(0, k))
            .find(|prefix| is_masked(&self.patterns, prefix))
            .map(|node| {
                let rest = path.slice(node.len(), path.len());
                (node, rest)
            })
    }

    /// What a read beneath the masked `node` shows at `rest`, provided the
    /// inner store has `node`: the mask's own descendant.
    fn shown(&self, rest: &Path) -> Option<Value> {
        self.mask.get(rest).cloned()
    }
}

fn is_masked(patterns: &[PathPattern], path: &Path) -> bool {
    patterns.iter().any(|pattern| pattern.matches(path))
}

/// Whether some path strictly beneath `path` could match a pattern.
fn may_mask_below(patterns: &[PathPattern], path: &Path) -> bool {
    patterns.iter().any(|pattern| match pattern {
        PathPattern::Exact(p) | PathPattern::Prefix(p) => {
            p.len() > path.len() && p.has_prefix(path)
        }
        PathPattern::PrefixSuffix { prefix, .. } => {
            path.has_prefix(prefix) || prefix.has_prefix(path)
        }
    })
}

/// Replace every masked node in `value` (read at `at`) with `mask`.
fn redact(patterns: &[PathPattern], mask: &Value, at: &Path, value: &mut Value) {
    let visit = |child: Path, node: &mut Value| {
        if is_masked(patterns, &child) {
            *node = mask.clone();
        } else if may_mask_below(patterns, &child) {
            redact(patterns, mask, &child, node);
        }
    };
    match value {
        Value::Map(map) => {
            for (key, node) in map.iter_mut() {
                visit(at.child(crate::PathComponent::encode(key)), node);
            }
        }
        Value::Array(items) => {
            for (i, node) in items.iter_mut().enumerate() {
                visit(at.child(i), node);
            }
        }
        _ => {}
    }
}

/// `record` (read at the unmasked path `at`) with its masked descendants
/// replaced by `mask`.
fn redact_record(
    patterns: &[PathPattern],
    mask: &Value,
    at: &Path,
    record: Option<Record>,
) -> Result<Option<Record>, Error> {
    if !may_mask_below(patterns, at) {
        return Ok(record);
    }
    match record {
        None => Ok(None),
        Some(Record::Parsed(mut value)) => {
            redact(patterns, mask, at, &mut value);
            Ok(Some(Record::Parsed(value)))
        }
        Some(raw) => Err(Error::UnsupportedFormat(raw.format())),
    }
}

impl<S: Reader> Reader for Masked<S> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        if let Some((node, rest)) = self.masked_node(from) {
            let Some(shown) = self.shown(&rest) else {
                return Ok(None);
            };
            // Preserve the node's existence, redact its content.
            return Ok(self.inner.read(&node)?.map(|_| Record::parsed(shown)));
        }
        let record = self.inner.read(from)?;
        redact_record(&self.patterns, &self.mask, from, record)
    }

    fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
        if let Some((node, rest)) = self.masked_node(from) {
            let Some(shown) = self.shown(&rest) else {
                return Ok(None);
            };
            return Ok(self
                .inner
                .read(&node)?
                .map(|_| crate::children::names_of_value(&shown)));
        }
        // An unmasked node keeps its names: masked children are listed,
        // and read back as the mask.
        self.inner.read_children(from)
    }

    fn read_children_page(
        &mut self,
        from: &Path,
        offset: usize,
        limit: usize,
    ) -> Result<Option<crate::ChildPage>, Error> {
        if self.masked_node(from).is_some() {
            crate::children::check_page_limit(limit)?;
            return self
                .read_children(from)?
                .map(|names| crate::children::page_names(names, offset, limit))
                .transpose();
        }
        self.inner.read_children_page(from, offset, limit)
    }
}

impl<S: Writer> Writer for Masked<S> {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        self.inner.write(to, data)
    }
}

/// A store confined to a subtree of another store.
///
/// Incoming paths are joined under `root` before reaching the inner store,
/// and result paths from writes have the root stripped (component-wise)
/// before being returned, so the root never leaks to callers. A write
/// result that escapes the root is an `Error::PermissionDenied` rather
/// than a leak.
///
/// Reads are rebased the same way: every [`Reference`](crate::Reference)
/// in a parsed value read through `Rooted` (relative to the inner store's
/// root) has the root stripped, so it resolves through `Rooted`. A read
/// whose value holds a Reference outside the root is
/// `Error::PermissionDenied`, like an escaping write result: the link could
/// not be followed and would show what lies outside.
pub struct Rooted<S> {
    root: Path,
    inner: S,
}

impl<S> Rooted<S> {
    /// Confine `inner` to the subtree at `root`.
    pub fn new(root: Path, inner: S) -> Self {
        Self { root, inner }
    }

    /// Unwrap, returning the inner store.
    pub fn into_inner(self) -> S {
        self.inner
    }
}

impl<S: Reader> Reader for Rooted<S> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        let record = self.inner.read(&self.root.join(from))?;
        rebase_links(&self.root, record)
    }

    fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
        self.inner.read_children(&self.root.join(from))
    }
    fn read_children_page(
        &mut self,
        from: &Path,
        offset: usize,
        limit: usize,
    ) -> Result<Option<crate::ChildPage>, Error> {
        self.inner
            .read_children_page(&self.root.join(from), offset, limit)
    }
}

impl<S: Writer> Writer for Rooted<S> {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        let result = self.inner.write(&self.root.join(to), data)?;
        result
            .strip_prefix(&self.root)
            .ok_or_else(|| escaped_root(&result))
    }
}

/// The error for a write result that lands outside a `Rooted` subtree.
fn escaped_root(result: &Path) -> Error {
    Error::permission_denied(format!("inner store returned path outside root: {result}"))
}

/// `record` read beneath `root` with every Reference in it rebased onto
/// `root` (see [`Rooted`]).
fn rebase_links(root: &Path, record: Option<Record>) -> Result<Option<Record>, Error> {
    match record {
        Some(Record::Parsed(mut value)) if !root.is_empty() => {
            rebase_value(root, &mut value)?;
            Ok(Some(Record::Parsed(value)))
        }
        other => Ok(other),
    }
}

fn rebase_value(root: &Path, value: &mut Value) -> Result<(), Error> {
    if let Some(mut link) = crate::Reference::from_value(value) {
        // A link whose path is no path cannot be followed anywhere; it is
        // left as it is.
        let Ok(target) = Path::parse(&link.path) else {
            return Ok(());
        };
        let Some(inside) = target.strip_prefix(root) else {
            return Err(Error::permission_denied(format!(
                "inner store returned a reference outside root: {target}"
            )));
        };
        link.path = inside.to_string();
        *value = link.to_value();
        return Ok(());
    }
    match value {
        Value::Map(map) => map.values_mut().try_for_each(|v| rebase_value(root, v)),
        Value::Array(items) => items.iter_mut().try_for_each(|v| rebase_value(root, v)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{path, MemoryStore as MapStore, Value};

    #[test]
    fn read_only_passes_reads_rejects_writes() {
        let mut inner = MapStore::new();
        inner
            .write(&path!("key"), Record::parsed(Value::from("v")))
            .unwrap();

        let mut ro = ReadOnly::new(inner);
        assert!(ro.read(&path!("key")).unwrap().is_some());

        let err = ro
            .write(&path!("key"), Record::parsed(Value::from("w")))
            .unwrap_err();
        assert!(matches!(err, Error::PermissionDenied { .. }));

        // Inner store unchanged
        let mut inner = ro.into_inner();
        assert_eq!(
            inner.read(&path!("key")).unwrap().unwrap().as_value(),
            Some(&Value::from("v"))
        );
    }

    #[test]
    fn shared_clones_access_same_store() {
        let shared = Shared::new(MapStore::new());
        let mut a = shared.clone();
        let mut b = shared;

        a.write(&path!("key"), Record::parsed(Value::from("v")))
            .unwrap();
        assert!(b.read(&path!("key")).unwrap().is_some());
    }

    #[test]
    fn shared_is_send_and_usable_across_threads() {
        let shared = Shared::new(MapStore::new());
        let mut clone = shared.clone();
        let handle = std::thread::spawn(move || {
            clone
                .write(&path!("from_thread"), Record::parsed(Value::from(1i64)))
                .unwrap();
        });
        handle.join().unwrap();
        assert!(shared.lock().read(&path!("from_thread")).unwrap().is_some());
    }

    #[test]
    fn shared_recovers_from_poisoned_lock() {
        let shared = Shared::new(MapStore::new());
        let poisoner = shared.clone();
        let _ = std::thread::spawn(move || {
            let mut guard = poisoner.lock();
            guard
                .write(&path!("before_panic"), Record::parsed(Value::from(1i64)))
                .unwrap();
            panic!("poison the lock");
        })
        .join();

        // The store is still usable and holds the state left mid-operation.
        let mut shared = shared;
        assert!(shared.read(&path!("before_panic")).unwrap().is_some());
        shared
            .write(&path!("after"), Record::parsed(Value::from(2i64)))
            .unwrap();
        assert!(shared.read(&path!("after")).unwrap().is_some());
    }

    #[test]
    fn masked_redacts_component_wise() {
        let mut inner = MapStore::new();
        inner
            .write(
                &path!("gate/api_key"),
                Record::parsed(Value::from("s3cret")),
            )
            .unwrap();
        inner
            .write(
                &path!("gate/api_key_other"),
                Record::parsed(Value::from("visible")),
            )
            .unwrap();
        inner
            .write(&path!("gate/model"), Record::parsed(Value::from("gpt-oss")))
            .unwrap();

        let mut masked = Masked::new(inner, vec![PathPattern::prefix(path!("gate/api_key"))]);

        // The secret reads as the mask; existence is preserved.
        assert_eq!(
            masked
                .read(&path!("gate/api_key"))
                .unwrap()
                .unwrap()
                .as_value(),
            Some(&Value::from("[masked]"))
        );
        // The byte-prefix bug: a component-wise sibling stays visible.
        assert_eq!(
            masked
                .read(&path!("gate/api_key_other"))
                .unwrap()
                .unwrap()
                .as_value(),
            Some(&Value::from("visible"))
        );
        // Unmasked paths pass through.
        assert_eq!(
            masked
                .read(&path!("gate/model"))
                .unwrap()
                .unwrap()
                .as_value(),
            Some(&Value::from("gpt-oss"))
        );
        // Missing masked paths stay absent — no fabricated existence.
        assert!(masked.read(&path!("gate/api_key/sub")).unwrap().is_none());
    }

    #[test]
    fn masked_passes_writes_through() {
        let inner = MapStore::new();
        let mut masked = Masked::with_mask(
            inner,
            vec![PathPattern::exact(path!("secret"))],
            Value::Null,
        );
        masked
            .write(&path!("secret"), Record::parsed(Value::from("v")))
            .unwrap();
        // Read of the freshly written secret is masked (custom mask).
        assert_eq!(
            masked.read(&path!("secret")).unwrap().unwrap().as_value(),
            Some(&Value::Null)
        );
        // The inner store holds the real value.
        let mut inner = masked.into_inner();
        assert_eq!(
            inner.read(&path!("secret")).unwrap().unwrap().as_value(),
            Some(&Value::from("v"))
        );
    }

    #[test]
    fn rooted_confines_and_strips() {
        let mut rooted = Rooted::new(path!("export/v1"), MapStore::new());

        let result = rooted
            .write(&path!("users/alice"), Record::parsed(Value::from("a")))
            .unwrap();
        // Root is stripped from the result path
        assert_eq!(result, path!("users/alice"));

        // Data actually lives under the root
        let mut inner = rooted.into_inner();
        assert!(inner
            .read(&path!("export/v1/users/alice"))
            .unwrap()
            .is_some());
    }

    #[test]
    fn rooted_reads_under_root() {
        let mut inner = MapStore::new();
        inner
            .write(&path!("jail/key"), Record::parsed(Value::from("v")))
            .unwrap();

        let mut rooted = Rooted::new(path!("jail"), inner);
        assert!(rooted.read(&path!("key")).unwrap().is_some());
        // Sibling paths outside the root are unreachable
        assert!(rooted.read(&path!("jail/key")).unwrap().is_none());
    }

    #[test]
    fn rooted_rebases_references_onto_its_root() {
        let mut overlay = crate::overlay_store::OverlayStore::new();
        let mut data = MapStore::new();
        data.write(&path!("k"), Record::parsed(Value::from("v")))
            .unwrap();
        overlay.mount(path!("jail/x"), data).unwrap();
        let mut rooted = Rooted::new(path!("jail"), overlay);
        let root = rooted.read(&path!("")).unwrap().unwrap();
        assert_eq!(
            root.as_value().unwrap().get(&path!("x")),
            Some(&crate::Reference::new("x").to_value())
        );
        crate::conformance::check_read_consistency(&mut rooted, &path!(""), 4);

        // A link out of the root is refused rather than shown.
        let mut inner = MapStore::new();
        inner
            .write(
                &path!("jail/out"),
                Record::parsed(crate::Reference::new("elsewhere/secret").to_value()),
            )
            .unwrap();
        let mut rooted = Rooted::new(path!("jail"), inner);
        assert!(matches!(
            rooted.read(&path!("")),
            Err(Error::PermissionDenied { .. })
        ));
        assert!(matches!(
            rooted.read(&path!("out")),
            Err(Error::PermissionDenied { .. })
        ));
    }

    #[test]
    fn rooted_escaping_write_result_is_error() {
        /// Store whose write returns a path outside the requested subtree.
        struct EscapingStore;

        impl Reader for EscapingStore {
            fn read(&mut self, _from: &Path) -> Result<Option<Record>, Error> {
                Ok(None)
            }
        }

        impl Writer for EscapingStore {
            fn write(&mut self, _to: &Path, _data: Record) -> Result<Path, Error> {
                Ok(path!("elsewhere/entirely"))
            }
        }

        let mut rooted = Rooted::new(path!("jail"), EscapingStore);
        let err = rooted
            .write(&path!("key"), Record::parsed(Value::Null))
            .unwrap_err();
        assert!(matches!(err, Error::PermissionDenied { .. }));
        assert!(err.to_string().contains("outside root"));
    }

    fn value_of(store: &mut impl Reader, at: &Path) -> Option<Value> {
        store
            .read(at)
            .unwrap()
            .map(|r| r.as_value().unwrap().clone())
    }

    fn secrets() -> MapStore {
        let mut inner = MapStore::new();
        for (p, v) in [
            ("g/k/sub", "deep secret"),
            ("g/k/other", "also secret"),
            ("g/open", "visible"),
            ("accounts/alice/token", "secret token 1"),
            ("accounts/bob/token", "secret token 2"),
            ("accounts/bob/name", "Bob"),
        ] {
            inner
                .write(&Path::parse(p).unwrap(), Record::parsed(Value::from(v)))
                .unwrap();
        }
        inner
    }

    fn masked_secrets() -> Masked<MapStore> {
        Masked::new(
            secrets(),
            vec![
                PathPattern::exact(path!("g/k")),
                PathPattern::prefix_suffix(path!("accounts"), path!("token")),
            ],
        )
    }

    #[test]
    fn masked_redacts_every_read_that_reaches_a_masked_node() {
        let mut masked = masked_secrets();
        let mask = Value::from("[masked]");
        // The node itself, and nothing beneath it.
        assert_eq!(value_of(&mut masked, &path!("g/k")), Some(mask.clone()));
        assert_eq!(value_of(&mut masked, &path!("g/k/sub")), None);
        assert_eq!(masked.read_children(&path!("g/k")).unwrap(), Some(vec![]));
        assert_eq!(masked.read_children(&path!("g/k/sub")).unwrap(), None);
        assert_eq!(
            masked
                .read_children_page(&path!("g/k"), 0, 5)
                .unwrap()
                .unwrap()
                .names,
            Vec::<String>::new()
        );
        // Ancestors show the mask in place of the content; the name stays.
        let g = value_of(&mut masked, &path!("g")).unwrap();
        assert_eq!(g.get(&path!("k")), Some(&mask));
        assert_eq!(g.get(&path!("open")), Some(&Value::from("visible")));
        let root = value_of(&mut masked, &path!("")).unwrap();
        assert_eq!(root.get(&path!("g/k")), Some(&mask));
        assert_eq!(root.get(&path!("accounts/bob/token")), Some(&mask));
        assert_eq!(
            root.get(&path!("accounts/bob/name")),
            Some(&Value::from("Bob"))
        );
        assert_eq!(
            masked.read_children(&path!("g")).unwrap(),
            Some(vec!["k".to_string(), "open".to_string()])
        );
        // No serialization of any read contains a secret.
        for at in ["", "g", "g/k", "accounts", "accounts/alice", "accounts/bob"] {
            let shown = format!("{:?}", value_of(&mut masked, &Path::parse(at).unwrap()));
            assert!(!shown.contains("secret"), "{at}: {shown}");
        }
        crate::conformance::check_read_consistency(&mut masked, &path!(""), 8);
    }

    #[test]
    fn masked_with_a_map_mask_serves_the_mask_tree_beneath_the_node() {
        let mask = Value::Map([("redacted".to_string(), Value::Bool(true))].into());
        let mut masked = Masked::with_mask(
            secrets(),
            vec![PathPattern::prefix(path!("g/k"))],
            mask.clone(),
        );
        assert_eq!(value_of(&mut masked, &path!("g/k")), Some(mask));
        assert_eq!(
            value_of(&mut masked, &path!("g/k/redacted")),
            Some(Value::Bool(true))
        );
        assert_eq!(value_of(&mut masked, &path!("g/k/sub")), None);
        assert_eq!(
            masked.read_children(&path!("g/k")).unwrap(),
            Some(vec!["redacted".to_string()])
        );
        // A missing masked node stays missing.
        assert_eq!(value_of(&mut masked, &path!("nothing")), None);
        crate::conformance::check_read_consistency(&mut masked, &path!(""), 8);
    }

    #[test]
    fn masked_refuses_raw_records_that_may_hide_a_masked_node() {
        use crate::test_support::RawMapStore;
        let mut inner = RawMapStore::new();
        inner
            .write(
                &path!("g"),
                Record::raw(bytes::Bytes::from_static(b"{}"), crate::Format::JSON),
            )
            .unwrap();
        let mut masked = Masked::new(inner, vec![PathPattern::exact(path!("g/k"))]);
        assert!(matches!(
            masked.read(&path!("g")),
            Err(Error::UnsupportedFormat(_))
        ));
        // A raw record nowhere near a pattern passes through.
        let mut masked = Masked::new(masked.into_inner(), vec![PathPattern::exact(path!("x"))]);
        assert!(masked.read(&path!("g")).unwrap().unwrap().is_raw());
    }

    #[test]
    fn masked_store_passes_the_conventions() {
        crate::conformance::check_conventions(&mut Masked::new(
            MapStore::new(),
            vec![PathPattern::prefix(path!("elsewhere"))],
        ));
    }

    fn mem(entries: &[(&str, Value)]) -> MapStore {
        let mut store = MapStore::new();
        for (p, v) in entries {
            store
                .write(&Path::parse(p).unwrap(), Record::parsed(v.clone()))
                .unwrap();
        }
        store
    }

    fn read_at(store: &mut impl Reader, at: &str) -> Option<Value> {
        value_of(store, &Path::parse(at).unwrap())
    }

    fn put(store: &mut impl Writer, at: &str, value: impl Into<Value>) {
        store
            .write(&Path::parse(at).unwrap(), Record::parsed(value.into()))
            .unwrap();
    }

    fn map_of(entries: &[(&str, Value)]) -> Value {
        Value::Map(
            entries
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    fn defaults() -> MapStore {
        mem(&[
            ("cfg/theme", Value::from("dark")),
            ("cfg/font", Value::from("mono")),
            ("cfg/deep/x", Value::from(1i64)),
            ("items", Value::from(vec!["a", "b", "c"])),
            ("k", Value::from("default k")),
        ])
    }

    fn round_trip(layer: &Layer) -> Layer {
        serde_json::from_str(&serde_json::to_string(layer).unwrap()).unwrap()
    }

    /// The paths the deterministic laws compare at.
    const PROBES: [&str; 17] = [
        "",
        "cfg",
        "cfg/theme",
        "cfg/font",
        "cfg/size",
        "cfg/deep",
        "cfg/deep/x",
        "cfg/deep/y",
        "items",
        "items/0",
        "items/1",
        "items/2",
        "items/3",
        "k",
        "new",
        "new/x",
        "new/x/y",
    ];

    #[test]
    fn cascade_restart_reads_the_same_and_keeps_deletes() {
        let mut cascade = Cascade::new(defaults());
        put(&mut cascade, "cfg/theme", "light");
        put(&mut cascade, "cfg/font", Value::Null);
        put(
            &mut cascade,
            "cfg/deep",
            map_of(&[("y", Value::from(2i64))]),
        );
        put(&mut cascade, "items/3", "d");
        put(&mut cascade, "new/x", 1i64);
        put(&mut cascade, "k", Value::Null);
        let mut restarted = Cascade::with_layer(defaults(), round_trip(cascade.layer()));
        assert_eq!(restarted.layer(), cascade.layer());
        for p in PROBES {
            assert_eq!(read_at(&mut restarted, p), read_at(&mut cascade, p), "{p}");
        }
        // The deleted defaults stay deleted.
        assert_eq!(read_at(&mut restarted, "cfg/font"), None);
        assert_eq!(read_at(&mut restarted, "k"), None);
        assert_eq!(
            read_at(&mut restarted, "cfg"),
            Some(map_of(&[
                ("deep", map_of(&[("y", Value::from(2i64))])),
                ("theme", Value::from("light")),
            ]))
        );
    }

    #[test]
    fn cascade_shows_lower_changes_wherever_the_layer_does_not_cover() {
        let mut cascade = Cascade::new(defaults());
        put(&mut cascade, "cfg/theme", "light");
        put(&mut cascade, "k", Value::Null);
        put(&mut cascade, "new/x", 1i64);
        let lower = cascade.lower_mut();
        put(lower, "cfg/size", 12i64); // added
        put(lower, "cfg/font", "serif"); // changed
        put(lower, "cfg/deep", Value::Null); // removed
        put(lower, "cfg/theme", "solar"); // changed beneath an override
        put(lower, "k", "new default k"); // changed beneath a delete
        put(lower, "new/y", 2i64); // added beside a deep write
        assert_eq!(
            read_at(&mut cascade, "cfg"),
            Some(map_of(&[
                ("font", Value::from("serif")),
                ("size", Value::from(12i64)),
                ("theme", Value::from("light")),
            ]))
        );
        assert_eq!(read_at(&mut cascade, "cfg/deep"), None);
        assert_eq!(read_at(&mut cascade, "k"), None);
        assert_eq!(
            read_at(&mut cascade, "new"),
            Some(map_of(&[
                ("x", Value::from(1i64)),
                ("y", Value::from(2i64))
            ]))
        );
        assert_eq!(
            cascade.read_children(&path!("cfg")).unwrap(),
            Some(["font", "size", "theme"].map(String::from).to_vec())
        );
        assert_eq!(
            cascade
                .read_children_page(&path!("cfg"), 1, 1)
                .unwrap()
                .unwrap()
                .names,
            vec!["size".to_string()]
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
    }

    #[test]
    fn cascade_delete_beneath_an_absent_parent_holds_when_the_lower_gains_it() {
        let mut cascade = Cascade::new(defaults());
        put(&mut cascade, "plugins/foo", Value::Null);
        // Beneath an existing map, two levels down.
        put(&mut cascade, "cfg/deep/gone/x", Value::Null);
        // The write reads as MemoryStore's: nothing is invented.
        assert_eq!(read_at(&mut cascade, ""), read_at(&mut defaults(), ""));
        assert_eq!(read_at(&mut cascade, "plugins"), None);
        assert_eq!(cascade.read_children(&path!("plugins")).unwrap(), None);
        assert_eq!(read_at(&mut cascade, "cfg/deep/gone"), None);
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
        // The lower store gains the deleted paths: the deletes hold.
        let lower = cascade.lower_mut();
        put(lower, "plugins/foo", "enabled");
        put(lower, "plugins/bar", "enabled");
        put(
            lower,
            "cfg/deep/gone",
            map_of(&[("x", Value::from(1i64)), ("y", Value::from(2i64))]),
        );
        assert_eq!(read_at(&mut cascade, "plugins/foo"), None);
        assert_eq!(
            read_at(&mut cascade, "plugins"),
            Some(map_of(&[("bar", Value::from("enabled"))]))
        );
        assert_eq!(
            cascade.read_children(&path!("plugins")).unwrap(),
            Some(vec!["bar".to_string()])
        );
        assert_eq!(
            read_at(&mut cascade, "cfg/deep/gone"),
            Some(map_of(&[("y", Value::from(2i64))]))
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
        // And across a restart.
        let mut restarted =
            Cascade::with_layer(snapshot(cascade.lower()), round_trip(cascade.layer()));
        assert_eq!(read_at(&mut restarted, "plugins/foo"), None);
        assert_eq!(
            read_at(&mut restarted, "plugins"),
            read_at(&mut cascade, "plugins")
        );
        // The lower store losing the parent again leaves it absent, not `{}`.
        put(cascade.lower_mut(), "plugins", Value::Null);
        assert_eq!(read_at(&mut cascade, "plugins"), None);

        // Writing through the whiteouts creates the parent, as in
        // MemoryStore, and it stays when emptied.
        let mut cascade = Cascade::new(MapStore::new());
        put(&mut cascade, "plugins/foo", Value::Null);
        put(&mut cascade, "plugins/bar", 1i64);
        put(&mut cascade, "plugins/bar", Value::Null);
        assert_eq!(read_at(&mut cascade, "plugins"), Some(Value::map()));
        put(cascade.lower_mut(), "plugins/foo", 1i64);
        assert_eq!(read_at(&mut cascade, "plugins"), Some(Value::map()));

        // A lower value other than a map at the parent shows through whole:
        // a whiteout deletes map keys only.
        let mut cascade = Cascade::new(MapStore::new());
        put(&mut cascade, "plugins/foo", Value::Null);
        put(cascade.lower_mut(), "plugins", "none");
        assert_eq!(read_at(&mut cascade, "plugins"), Some(Value::from("none")));
        let through = cascade.write(&path!("plugins/foo"), Record::parsed(Value::from(1i64)));
        assert!(
            matches!(through, Err(Error::Conflict { .. })),
            "{through:?}"
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
        let mut base = MapStore::new();
        put(&mut base, "plugins", "none");
        cascade.layer().write_to(&mut base).unwrap();
        assert_eq!(read_at(&mut base, "plugins"), Some(Value::from("none")));
    }

    #[test]
    fn cascade_whole_map_writes_are_opaque_and_deep_writes_transparent() {
        // A whole-map write hides keys the lower store gains beneath it.
        let mut cascade = Cascade::new(defaults());
        put(
            &mut cascade,
            "cfg",
            map_of(&[("theme", Value::from("light"))]),
        );
        put(cascade.lower_mut(), "cfg/size", 12i64);
        assert_eq!(
            read_at(&mut cascade, "cfg"),
            Some(map_of(&[("theme", Value::from("light"))]))
        );
        assert_eq!(read_at(&mut cascade, "cfg/size"), None);
        // A deep write shows them.
        let mut cascade = Cascade::new(defaults());
        put(&mut cascade, "cfg/theme", "light");
        put(cascade.lower_mut(), "cfg/size", 12i64);
        assert_eq!(read_at(&mut cascade, "cfg/size"), Some(Value::from(12i64)));
        assert_eq!(read_at(&mut cascade, "cfg/font"), Some(Value::from("mono")));
        // So does a deep write where the lower store has nothing yet.
        put(&mut cascade, "fresh/x", 1i64);
        put(cascade.lower_mut(), "fresh/y", 2i64);
        assert_eq!(
            read_at(&mut cascade, "fresh"),
            Some(map_of(&[
                ("x", Value::from(1i64)),
                ("y", Value::from(2i64))
            ]))
        );
        // A deep write beneath a delete is opaque: the deleted subtree does
        // not come back.
        put(&mut cascade, "cfg", Value::Null);
        put(&mut cascade, "cfg/theme", "light");
        put(cascade.lower_mut(), "cfg/other", 1i64);
        assert_eq!(
            read_at(&mut cascade, "cfg"),
            Some(map_of(&[("theme", Value::from("light"))]))
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
    }

    #[test]
    fn cascade_revert_reads_the_lower_value_again() {
        let mut cascade = Cascade::new(defaults());
        put(&mut cascade, "cfg/theme", "light");
        put(&mut cascade, "k", Value::Null);
        assert!(cascade.revert(&path!("cfg/theme")).unwrap());
        assert_eq!(
            read_at(&mut cascade, "cfg/theme"),
            Some(Value::from("dark"))
        );
        assert!(cascade.revert(&path!("k")).unwrap());
        assert_eq!(read_at(&mut cascade, "k"), Some(Value::from("default k")));
        // Emptied transparent maps go with them.
        assert!(cascade.layer().is_empty());
        assert!(!cascade.revert(&path!("cfg")).unwrap());
        // Inside an opaque map the layer alone answers: reverted, it is gone.
        put(
            &mut cascade,
            "cfg",
            map_of(&[
                ("theme", Value::from("light")),
                ("font", Value::from("serif")),
            ]),
        );
        assert!(cascade.revert(&path!("cfg/theme")).unwrap());
        assert_eq!(read_at(&mut cascade, "cfg/theme"), None);
        assert_eq!(
            read_at(&mut cascade, "cfg"),
            Some(map_of(&[("font", Value::from("serif"))]))
        );
        // Inside a `Set` there is nothing to revert; the `Set` itself is.
        put(&mut cascade, "items/3", "d");
        assert!(!cascade.revert(&path!("items/0")).unwrap());
        assert!(cascade.revert(&path!("items")).unwrap());
        assert_eq!(
            read_at(&mut cascade, "items"),
            Some(Value::from(vec!["a", "b", "c"]))
        );
        assert!(cascade.revert(&path!("")).unwrap());
        assert!(cascade.layer().is_empty());
        assert_eq!(
            read_at(&mut cascade, "cfg/theme"),
            Some(Value::from("dark"))
        );
    }

    #[test]
    fn cascade_copy_up_freezes_a_lower_array() {
        let mut cascade = Cascade::new(defaults());
        put(&mut cascade, "items/1", "B");
        assert_eq!(
            read_at(&mut cascade, "items"),
            Some(Value::from(vec!["a", "B", "c"]))
        );
        put(cascade.lower_mut(), "items", Value::from(vec!["x"]));
        assert_eq!(
            read_at(&mut cascade, "items"),
            Some(Value::from(vec!["a", "B", "c"]))
        );
        // The array conventions hold on the copy.
        let inner = cascade.write(&path!("items/0"), Record::parsed(Value::Null));
        assert!(matches!(inner, Err(Error::Conflict { .. })), "{inner:?}");
        put(&mut cascade, "items/2", Value::Null);
        assert_eq!(read_at(&mut cascade, "items/2"), None);
        put(&mut cascade, "items/2", "z");
        let gap = cascade.write(&path!("items/5"), Record::parsed(Value::from("q")));
        assert!(matches!(gap, Err(Error::Conflict { .. })), "{gap:?}");
        assert_eq!(
            read_at(&mut cascade, "items"),
            Some(Value::from(vec!["a", "B", "z"]))
        );
        // Deleting a lower array's last element copies it up too, and the
        // array rule holds against the array the cascade shows.
        put(cascade.lower_mut(), "list", Value::from(vec![1i64, 2, 3]));
        let inner = cascade.write(&path!("list/1"), Record::parsed(Value::Null));
        assert!(matches!(inner, Err(Error::Conflict { .. })), "{inner:?}");
        put(&mut cascade, "list/2", Value::Null);
        assert_eq!(
            read_at(&mut cascade, "list"),
            Some(Value::from(vec![1i64, 2]))
        );
        assert_eq!(
            read_at(cascade.lower_mut(), "list"),
            Some(Value::from(vec![1i64, 2, 3]))
        );
        // A delete that removes nothing copies nothing up.
        put(cascade.lower_mut(), "other", Value::from(vec![1i64]));
        put(&mut cascade, "other/5", Value::Null);
        put(cascade.lower_mut(), "other", Value::from(vec![2i64]));
        assert_eq!(
            read_at(&mut cascade, "other"),
            Some(Value::from(vec![2i64]))
        );
        // Writing beneath a lower scalar is a Conflict, as in MemoryStore.
        let through = cascade.write(&path!("k/x"), Record::parsed(Value::from(1i64)));
        assert!(
            matches!(through, Err(Error::Conflict { .. })),
            "{through:?}"
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
    }

    #[test]
    fn cascade_stacks_into_tiers() {
        let system = mem(&[
            ("theme", Value::from("dark")),
            ("font", Value::from("mono")),
            ("size", Value::from(10i64)),
        ]);
        let mut user = Cascade::new(Cascade::new(system));
        put(user.lower_mut(), "font", Value::Null); // org deletes a system key
        put(user.lower_mut(), "size", 11i64); // org overrides
        put(&mut user, "size", 12i64); // user overrides
        assert_eq!(
            read_at(&mut user, ""),
            Some(map_of(&[
                ("size", Value::from(12i64)),
                ("theme", Value::from("dark")),
            ]))
        );
        // Bottom-tier changes show wherever nothing covers them.
        let system = user.lower_mut().lower_mut();
        put(system, "theme", "solar");
        put(system, "font", "serif");
        put(system, "lang", "en");
        assert_eq!(
            read_at(&mut user, ""),
            Some(map_of(&[
                ("lang", Value::from("en")),
                ("size", Value::from(12i64)),
                ("theme", Value::from("solar")),
            ]))
        );
        assert!(user.revert(&path!("size")).unwrap());
        assert_eq!(read_at(&mut user, "size"), Some(Value::from(11i64)));
        crate::conformance::check_read_consistency(&mut user, &path!(""), 4);
    }

    #[test]
    fn cascade_layer_commits_into_a_base() {
        // Two sandboxes over one shared base.
        let base = Shared::new(defaults());
        let mut view = Cascade::new(base.clone());
        let mut other = Cascade::new(base.clone());
        put(&mut view, "cfg/theme", "light");
        put(&mut view, "cfg/font", Value::Null);
        put(&mut view, "cfg/deep", map_of(&[("y", Value::from(2i64))]));
        put(&mut view, "items/1", "B");
        put(&mut view, "k", Value::Null);
        put(&mut view, "new/x", 1i64);
        let before = read_at(&mut defaults(), "");
        assert_eq!(read_at(&mut base.clone(), ""), before);
        assert_eq!(read_at(&mut other, ""), before);
        let expected = read_at(&mut view, "");
        assert_eq!(view.layer().apply(before), expected);
        view.layer().write_to(&mut base.clone()).unwrap();
        assert_eq!(read_at(&mut base.clone(), ""), expected);
        // The other view now sees the committed base.
        assert_eq!(read_at(&mut other, ""), expected);
        // A transparent map the base lacks is committed whole: the view
        // showed it, emptied, as `{}`.
        let mut cascade = Cascade::new(MapStore::new());
        put(&mut cascade, "a/b", 1i64);
        put(&mut cascade, "a/b", Value::Null);
        assert_eq!(read_at(&mut cascade, "a"), Some(Value::map()));
        let mut base = MapStore::new();
        cascade.layer().write_to(&mut base).unwrap();
        assert_eq!(read_at(&mut base, "a"), Some(Value::map()));
    }

    /// A store that counts its writes, and fails them while `failing`.
    #[derive(Default)]
    struct FlakyStore {
        inner: MapStore,
        writes: usize,
        failing: bool,
    }

    impl Reader for FlakyStore {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            self.inner.read(from)
        }
    }

    impl Writer for FlakyStore {
        fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
            if self.failing {
                return Err(Error::Io(std::io::Error::other("disk full")));
            }
            self.writes += 1;
            self.inner.write(to, data)
        }
    }

    #[test]
    fn cascade_persisted_writes_each_change_before_adopting_it() {
        let store = Shared::new(FlakyStore::default());
        let at = path!("layers/config");
        let writes = || store.lock().writes;
        let stored = || read_at(&mut store.lock().inner, "layers/config");
        let mut cascade = Cascade::persisted(defaults(), store.clone(), at.clone()).unwrap();
        assert!(cascade.layer().is_empty());
        put(&mut cascade, "cfg/theme", "light");
        put(&mut cascade, "k", Value::Null);
        put(&mut cascade, "plugins/foo", Value::Null);
        assert_eq!(writes(), 3);
        assert_eq!(stored(), Some(cascade.layer().to_value()));
        // A write that changes nothing writes nothing.
        put(cascade.lower_mut(), "list", Value::from(vec![1i64]));
        put(&mut cascade, "list/5", Value::Null);
        assert!(!cascade.revert(&path!("nothing/here")).unwrap());
        assert_eq!(writes(), 3);

        // A failed store write refuses the change: the cascade reads as
        // before.
        let before = read_at(&mut cascade, "");
        let layer = cascade.layer().clone();
        store.lock().failing = true;
        let refused = cascade.write(&path!("cfg/font"), Record::parsed(Value::from("serif")));
        assert!(matches!(refused, Err(Error::Io(_))), "{refused:?}");
        let refused = cascade.write(&path!("cfg"), Record::parsed(Value::Null));
        assert!(matches!(refused, Err(Error::Io(_))), "{refused:?}");
        assert!(matches!(
            cascade.revert(&path!("cfg/theme")),
            Err(Error::Io(_))
        ));
        assert_eq!(cascade.layer(), &layer);
        assert_eq!(read_at(&mut cascade, ""), before);
        assert_eq!(stored(), Some(layer.to_value()));

        store.lock().failing = false;
        assert!(cascade.revert(&path!("cfg/theme")).unwrap());
        assert_eq!(writes(), 4);
        // Restored from the store, it reads the same.
        let lower = snapshot(cascade.lower());
        let mut restarted = Cascade::persisted(lower, store.clone(), at.clone()).unwrap();
        assert_eq!(restarted.layer(), cascade.layer());
        for p in PROBES {
            assert_eq!(read_at(&mut restarted, p), read_at(&mut cascade, p), "{p}");
        }
        // An emptied layer deletes its value.
        assert!(cascade.revert(&path!("")).unwrap());
        assert_eq!(stored(), None);
        assert!(Cascade::persisted(defaults(), store.clone(), at.clone())
            .unwrap()
            .layer()
            .is_empty());
        // A value that is not a layer is refused.
        put(
            &mut *store.lock(),
            "layers/config",
            map_of(&[("set", 1i64.into()), ("x", 1i64.into())]),
        );
        assert!(matches!(
            Cascade::persisted(defaults(), store.clone(), at),
            Err(Error::InvalidArgument { .. })
        ));
    }

    #[test]
    fn decoded_layers_keep_the_node_invariants() {
        let node = |tag: &str, body: Value| map_of(&[(tag, body)]);
        let set = |value: Value| node("set", value);
        let map = |opaque: bool, children: Value| {
            node(
                "map",
                map_of(&[("opaque", Value::Bool(opaque)), ("children", children)]),
            )
        };
        let bad = [
            // Whiteouts holding something that shows.
            node("whiteouts", map_of(&[("a", set(Value::from(1i64)))])),
            node("whiteouts", map_of(&[("a", map(false, map_of(&[])))])),
            // A set holding a mergeable map.
            map(
                false,
                map_of(&[("a", set(map_of(&[("x", Value::from(1i64))])))]),
            ),
            // An opaque map holding a transparent map or whiteouts.
            map(true, map_of(&[("a", map(false, map_of(&[])))])),
            map(true, map_of(&[("a", node("whiteouts", map_of(&[])))])),
            // Shapes no edit makes: an empty transparent map or whiteouts
            // (at the root or beneath), and a delete inside an opaque map.
            map(false, map_of(&[])),
            node("whiteouts", map_of(&[])),
            map(false, map_of(&[("a", map(false, map_of(&[])))])),
            node(
                "whiteouts",
                map_of(&[("a", node("whiteouts", map_of(&[])))]),
            ),
            map(true, map_of(&[("a", Value::from("delete"))])),
        ];
        for value in bad {
            let decoded = Layer::from_value(&value);
            assert!(
                matches!(decoded, Err(Error::InvalidArgument { .. })),
                "{value:?}: {decoded:?}"
            );
            // Serde refuses the same shapes, well-formed as they are.
            let node = LayerNode::decode(&value, &mut Vec::new()).unwrap();
            let json = serde_json::json!({ "root": node });
            let deserialized = serde_json::from_value::<Layer>(json.clone());
            let message = deserialized.unwrap_err().to_string();
            assert!(message.contains("not a Cascade layer"), "{json}: {message}");
        }
        // The shapes a cascade makes pass both ways.
        let good = [
            node("whiteouts", map_of(&[("a", Value::from("delete"))])),
            map(true, map_of(&[("a", set(Value::from(vec![1i64])))])),
            map(false, map_of(&[("a", set(Reference::new("x").to_value()))])),
        ];
        for value in good {
            let layer = Layer::from_value(&value).unwrap();
            assert_eq!(round_trip(&layer), layer);
            let json = serde_json::json!({ "root": layer.root() });
            assert_eq!(serde_json::from_value::<Layer>(json).unwrap(), layer);
        }
    }

    #[test]
    fn layer_value_encoding_is_stable_and_round_trips() {
        let mut cascade = Cascade::new(defaults());
        put(&mut cascade, "cfg/theme", "light");
        put(
            &mut cascade,
            "cfg/deep",
            map_of(&[("y", Value::from(2i64))]),
        );
        put(&mut cascade, "k", Value::Null);
        put(&mut cascade, "items/1", "B");
        put(&mut cascade, "plugins/foo", Value::Null);
        let layer = cascade.layer();
        let encoded = layer.to_value();
        // The documented shape, which is also the serde form.
        assert_eq!(
            encoded.get(&path!("map/children/k")),
            Some(&Value::from("delete"))
        );
        assert_eq!(
            encoded.get(&path!("map/children/cfg/map/opaque")),
            Some(&Value::Bool(false))
        );
        assert_eq!(
            encoded.get(&path!("map/children/cfg/map/children/theme/set")),
            Some(&Value::from("light"))
        );
        assert_eq!(
            encoded.get(&path!("map/children/plugins/whiteouts/foo")),
            Some(&Value::from("delete"))
        );
        assert_eq!(
            serde_json::to_value(layer.root().unwrap()).unwrap(),
            serde_json::to_value(&encoded).unwrap()
        );
        assert_eq!(&Layer::from_value(&encoded).unwrap(), layer);
        assert_eq!(Layer::new().to_value(), Value::Null);
        assert_eq!(Layer::from_value(&Value::Null).unwrap(), Layer::new());
        for bad in [
            Value::from("gone"),
            Value::from(1i64),
            map_of(&[("map", map_of(&[("opaque", Value::from(1i64))]))]),
            map_of(&[("whiteouts", Value::from("x"))]),
            map_of(&[("other", Value::Null)]),
        ] {
            assert!(
                matches!(Layer::from_value(&bad), Err(Error::InvalidArgument { .. })),
                "{bad:?}"
            );
        }
    }

    /// A lower store that refuses every write by panicking.
    struct PanicsOnWrite(MapStore);

    impl Reader for PanicsOnWrite {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            self.0.read(from)
        }
        fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
            self.0.read_children(from)
        }
    }

    impl Writer for PanicsOnWrite {
        fn write(&mut self, to: &Path, _data: Record) -> Result<Path, Error> {
            panic!("the lower store was written at {to}")
        }
    }

    #[test]
    fn cascade_never_writes_its_lower_store() {
        let mut cascade = Cascade::new(PanicsOnWrite(defaults()));
        put(&mut cascade, "", map_of(&[("x", Value::from(1i64))]));
        put(&mut cascade, "", Value::Null);
        put(&mut cascade, "cfg/theme", "light");
        put(&mut cascade, "cfg", Value::Null);
        put(&mut cascade, "items/1", "B");
        put(&mut cascade, "k", Value::Null);
        assert!(cascade.revert(&path!("")).unwrap());
        put(&mut cascade, "items/2", Value::Null);
        crate::conformance::check_conventions(&mut cascade);
        // A lower store that errors on write passes the conventions too.
        crate::conformance::check_conventions(&mut Cascade::new(ReadOnly::new(defaults())));
    }

    #[test]
    fn cascade_passes_the_conventions_over_a_populated_lower() {
        let lower = mem(&[
            ("k", Value::from("default k")),
            ("cfg/theme", Value::from("dark")),
            (
                "conformance_del/accounts/personal/from_lower",
                Value::from("stale"),
            ),
            ("conformance_replace/cfg/from_lower", Value::from("stale")),
            // Merges into the conventions' own deep writes.
            ("conformance_tree/users/carol", Value::from("from lower")),
            ("conformance_deep/a/sibling", Value::from(1i64)),
            (
                "conformance_array/items",
                Value::from(vec!["x", "y", "z", "w"]),
            ),
            ("conformance_leaf/value", Value::from(vec![1i64])),
        ]);
        let mut cascade = Cascade::new(lower);
        crate::conformance::check_conventions(&mut cascade);
        assert_eq!(
            read_at(&mut cascade, "conformance_tree/users/carol"),
            Some(Value::from("from lower"))
        );
        assert_eq!(
            read_at(&mut cascade, "conformance_del/accounts/personal"),
            None
        );
    }

    /// A lower store that abbreviates: every map-valued child in a listing
    /// is a link to where it lives, and the root lists `alias` as a link to
    /// `data`, which `alias` reads as.
    struct Abbreviating(MapStore);

    impl Reader for Abbreviating {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            let target = match from.iter().next() {
                Some("alias") => path!("data").join(&from.slice(1, from.len())),
                _ => from.clone(),
            };
            let Some(mut value) = parsed(self.0.read(&target)?)? else {
                return Ok(None);
            };
            if let Value::Map(map) = &mut value {
                for (key, child) in map.iter_mut() {
                    if child.is_map() {
                        let at = target.child(PathComponent::encode(key));
                        *child = Reference::new(at.to_string()).to_value();
                    }
                }
                if from.is_empty() && map.contains_key("data") {
                    map.insert("alias".into(), Reference::new("data").to_value());
                }
            }
            Ok(Some(Record::parsed(value)))
        }
    }

    #[test]
    fn cascade_inlines_lower_links_whose_target_the_layer_touches() {
        let data = || {
            Abbreviating(mem(&[
                ("data/key", Value::from("v")),
                ("data/sub/x", Value::from(1i64)),
                ("cfg/theme", Value::from("dark")),
            ]))
        };
        crate::conformance::check_read_consistency(&mut data(), &path!(""), 6);
        let mut cascade = Cascade::new(data());
        // Nothing touches `data` yet: the alias stays a link.
        put(&mut cascade, "cfg/theme", "light");
        assert_eq!(
            read_at(&mut cascade, "")
                .unwrap()
                .get(&path!("alias"))
                .cloned(),
            Some(Reference::new("data").to_value())
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
        // An edit at the target breaks the link, as copy-up breaks a hard
        // link: the alias keeps the lower value, listed in full.
        put(&mut cascade, "data/key", "edited");
        put(&mut cascade, "data/sub/x", Value::Null);
        let root = read_at(&mut cascade, "").unwrap();
        let alias = root.get(&path!("alias")).unwrap();
        assert!(!is_link(alias), "{alias:?}");
        assert_eq!(alias.get(&path!("key")), Some(&Value::from("v")));
        assert_eq!(read_at(&mut cascade, "alias/key"), Some(Value::from("v")));
        assert_eq!(
            read_at(&mut cascade, "data/key"),
            Some(Value::from("edited"))
        );
        assert_eq!(read_at(&mut cascade, "data/sub"), Some(Value::map()));
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
        // A delete above the target breaks it too.
        put(&mut cascade, "data", Value::Null);
        assert_eq!(read_at(&mut cascade, "data"), None);
        assert_eq!(read_at(&mut cascade, "alias/key"), Some(Value::from("v")));
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);

        // An overlay's mount listings are links too.
        use crate::overlay_store::{OverlayStore, RedirectMode};
        let mut overlay = OverlayStore::new();
        overlay
            .mount(
                path!("data"),
                mem(&[("key", Value::from("v")), ("sub/x", Value::from(1i64))]),
            )
            .unwrap();
        overlay
            .mount(path!("other"), mem(&[("y", Value::from(2i64))]))
            .unwrap();
        overlay
            .add_redirect(path!("alias"), path!("data"), RedirectMode::ReadOnly, None)
            .unwrap();
        let mut cascade = Cascade::new(overlay);
        put(&mut cascade, "data/key", "edited");
        put(&mut cascade, "data/sub/x", Value::Null);
        put(&mut cascade, "other/z", 3i64);
        assert_eq!(
            read_at(&mut cascade, "other"),
            Some(map_of(&[
                ("y", Value::from(2i64)),
                ("z", Value::from(3i64))
            ]))
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
    }

    fn link_list() -> Value {
        Value::Array(vec![
            Reference::new("data").to_value(),
            Value::from("plain"),
        ])
    }

    /// A lower store that serves `list` as an array whose element 0 is a
    /// link to `data` (and reads as `data`), like a handle listing.
    struct LinkArray(MapStore);

    impl Reader for LinkArray {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            let parts: Vec<&str> = from.iter().collect();
            match parts.as_slice() {
                ["list"] => Ok(Some(Record::parsed(link_list()))),
                ["list", "0", ..] => self.0.read(&path!("data").join(&from.slice(2, from.len()))),
                ["list", "1"] => Ok(Some(Record::parsed(Value::from("plain")))),
                ["list", ..] => Ok(None),
                _ => {
                    let mut value = parsed(self.0.read(from)?)?;
                    if let (true, Some(Value::Map(map))) = (from.is_empty(), &mut value) {
                        map.insert("list".into(), link_list());
                    }
                    Ok(value.map(Record::parsed))
                }
            }
        }
    }

    #[test]
    fn cascade_copy_up_keeps_what_lower_links_read_as() {
        let mut lower = LinkArray(mem(&[("data/key", Value::from("v"))]));
        crate::conformance::check_read_consistency(&mut lower, &path!(""), 6);
        let mut cascade = Cascade::new(lower);
        let data = map_of(&[("key", Value::from("v"))]);
        assert_eq!(read_at(&mut cascade, "list/0"), Some(data.clone()));
        // Edit the other element, which copies `list` up.
        put(&mut cascade, "list/1", "edited");
        assert_eq!(read_at(&mut cascade, "list/1"), Some(Value::from("edited")));
        // `list/0` was never written: it still reads as `data` did.
        assert_eq!(read_at(&mut cascade, "list/0"), Some(data.clone()));
        assert_eq!(
            read_at(&mut cascade, "list"),
            Some(Value::Array(vec![data, Value::from("edited")]))
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
    }

    /// A raw-record store that lists `doc`'s children without parsing it.
    struct ListingRaw(crate::test_support::RawMapStore);

    impl Reader for ListingRaw {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            self.0.read(from)
        }
        fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
            if *from == path!("doc") {
                return Ok(Some(vec!["title".into()]));
            }
            names_of_read(&mut self.0, from)
        }
    }

    #[test]
    fn cascade_refuses_a_write_beneath_raw_whatever_the_listing() {
        let mut lower = crate::test_support::RawMapStore::new();
        lower
            .write(
                &path!("doc"),
                Record::raw(
                    bytes::Bytes::from_static(br#"{"title":"t"}"#),
                    crate::Format::JSON,
                ),
            )
            .unwrap();
        let mut cascade = Cascade::new(ListingRaw(lower));
        for value in [Value::from(1i64), Value::Null] {
            let wrote = cascade.write(&path!("doc/extra"), Record::parsed(value));
            assert!(
                matches!(wrote, Err(Error::UnsupportedFormat(_))),
                "{wrote:?}"
            );
        }
        assert!(cascade.layer().is_empty());
        // `doc` is still readable, raw.
        assert!(cascade.read(&path!("doc")).unwrap().unwrap().is_raw());
    }

    /// A lower store whose root lists `ref` as a link to `a/0`, which `ref`
    /// reads as.
    struct AliasA0(MapStore);

    impl Reader for AliasA0 {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            if from.iter().next() == Some("ref") {
                return self.0.read(&path!("a/0").join(&from.slice(1, from.len())));
            }
            let has_target = self.0.read(&path!("a/0"))?.is_some();
            let mut value = parsed(self.0.read(from)?)?;
            if let (true, true, Some(Value::Map(map))) = (from.is_empty(), has_target, &mut value) {
                map.insert("ref".into(), Reference::new("a/0").to_value());
            }
            Ok(value.map(Record::parsed))
        }
    }

    #[test]
    fn cascade_inlines_a_link_into_a_node_the_layer_cuts_off() {
        let mut cascade = Cascade::new(AliasA0(mem(&[("a/k", Value::from(1i64))])));
        put(&mut cascade, "a/m", 2i64); // transparent map at `a`
        put(&mut cascade.lower_mut().0, "a", Value::from(vec!["x"]));
        crate::conformance::check_read_consistency(cascade.lower_mut(), &path!(""), 6);
        // The layer's map now hides the lower array: `a/0` reads absent...
        assert_eq!(
            read_at(&mut cascade, "a"),
            Some(map_of(&[("m", Value::from(2i64))]))
        );
        assert_eq!(read_at(&mut cascade, "a/0"), None);
        // ...so the root lists `ref` by value, not as a link to it.
        assert_eq!(
            read_at(&mut cascade, "").unwrap().get(&path!("ref")),
            Some(&Value::from("x"))
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
    }

    #[test]
    fn cascade_layer_answered_index_path_does_not_consult_lower() {
        use crate::test_support::RawMapStore;
        let mut cascade = Cascade::new(RawMapStore::new());
        put(&mut cascade, "m/x", 1i64);
        put(&mut cascade, "m/1", 2i64);
        cascade
            .lower_mut()
            .write(
                &path!("m"),
                Record::raw(bytes::Bytes::from_static(b"{}"), crate::Format::JSON),
            )
            .unwrap();
        // Both are `Set`s in the layer; neither needs the lower store.
        assert_eq!(read_at(&mut cascade, "m/x"), Some(Value::from(1i64)));
        let one = cascade.read(&path!("m/1"));
        assert!(
            matches!(&one, Ok(Some(r)) if r.as_value() == Some(&Value::from(2i64))),
            "{one:?}"
        );
    }

    /// A lower store that records each `read`: its path and how many value
    /// nodes it returned.
    struct Counting {
        inner: MapStore,
        reads: Vec<(Path, usize)>,
        /// The paths `read_children` was asked for.
        lists: Vec<Path>,
    }

    fn nodes(value: &Value) -> usize {
        1 + match value {
            Value::Map(map) => map.values().map(nodes).sum(),
            Value::Array(items) => items.iter().map(nodes).sum(),
            _ => 0,
        }
    }

    impl Reader for Counting {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            let record = self.inner.read(from)?;
            let size = record.as_ref().and_then(Record::as_value).map_or(0, nodes);
            self.reads.push((from.clone(), size));
            Ok(record)
        }
        fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
            self.lists.push(from.clone());
            self.inner.read_children(from)
        }
        fn read_children_page(
            &mut self,
            from: &Path,
            offset: usize,
            limit: usize,
        ) -> Result<Option<crate::ChildPage>, Error> {
            self.inner.read_children_page(from, offset, limit)
        }
    }

    /// `conns/{prefix}{id}` for each id, under a cascade.
    fn counting(prefix: &str, ids: impl IntoIterator<Item = usize>) -> Cascade<Counting> {
        let mut inner = MapStore::new();
        for id in ids {
            put(&mut inner, &format!("conns/{prefix}{id}"), id as i64);
        }
        Cascade::new(Counting {
            inner,
            reads: Vec::new(),
            lists: Vec::new(),
        })
    }

    fn take_reads(cascade: &mut Cascade<Counting>) -> Vec<(Path, usize)> {
        cascade.lower_mut().lists.clear();
        std::mem::take(&mut cascade.lower_mut().reads)
    }

    #[test]
    fn cascade_delete_means_the_same_whether_its_parent_was_present() {
        let shown = |present: bool, later: Value| {
            let lower = if present {
                mem(&[
                    ("plugins/foo", Value::from("on")),
                    ("plugins/bar", Value::from("on")),
                ])
            } else {
                MapStore::new()
            };
            let mut cascade = Cascade::new(lower);
            put(&mut cascade, "plugins/foo", Value::Null);
            put(cascade.lower_mut(), "plugins", later);
            (
                read_at(&mut cascade, "plugins"),
                cascade.read_children(&path!("plugins")).unwrap(),
            )
        };
        for later in [Value::Null, Value::from("disabled")] {
            assert_eq!(
                shown(true, later.clone()),
                shown(false, later.clone()),
                "after the lower store sets plugins = {later:?}"
            );
        }
    }

    #[test]
    fn cascade_a_lower_scalar_replacing_a_map_shows_through_a_delete() {
        let mut cascade = Cascade::new(mem(&[
            ("plugins/foo", Value::from("on")),
            ("plugins/bar", Value::from("on")),
        ]));
        put(&mut cascade, "plugins/foo", Value::Null);
        assert_eq!(
            read_at(&mut cascade, "plugins"),
            Some(map_of(&[("bar", Value::from("on"))]))
        );
        put(cascade.lower_mut(), "plugins", "disabled");
        assert_eq!(
            read_at(&mut cascade, "plugins"),
            Some(Value::from("disabled")),
            "layer: {:?}",
            cascade.layer()
        );
        assert_eq!(read_at(&mut cascade, "plugins/foo"), None);
        // Writing beneath it now is beneath a scalar, as in MemoryStore.
        let beneath = cascade.write(&path!("plugins/x"), Record::parsed(Value::from(1i64)));
        assert!(
            matches!(beneath, Err(Error::Conflict { .. })),
            "{beneath:?}"
        );
        // Through an array, the inert whiteouts let the elements show.
        put(cascade.lower_mut(), "plugins", Value::from(vec!["a", "b"]));
        assert_eq!(read_at(&mut cascade, "plugins/1"), Some(Value::from("b")));
        assert_eq!(
            cascade.read_children(&path!("plugins")).unwrap(),
            Some(vec!["0".to_string(), "1".to_string()])
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 4);
        // The lower store removing `plugins` leaves it absent, not `{}`.
        put(cascade.lower_mut(), "plugins", Value::Null);
        assert_eq!(read_at(&mut cascade, "plugins"), None);
    }

    #[test]
    fn cascade_deleting_a_present_key_costs_what_an_override_does() {
        for ids in [1..=1000, 0..=999] {
            let mut over = counting("", ids.clone());
            put(&mut over, "conns/5", "edited"); // transparent map
            let mut gone = counting("", ids);
            put(&mut gone, "conns/5", Value::Null);
            // A delete creates no parent: its intermediates are
            // `Whiteouts`, whose probes run only when a read needs them.
            assert!(matches!(gone.layer().root(), Some(LayerNode::Whiteouts(_))));
            for cascade in [&mut over, &mut gone] {
                take_reads(cascade);
                read_at(cascade, "conns/7");
                read_at(cascade, "conns/5000");
            }
            assert_eq!(over.lower().reads, gone.lower().reads);
            assert_eq!(over.lower().lists, gone.lower().lists);
        }
        // A leaf read through the delete's parents lists nothing.
        let mut cascade = counting("k", 0..10);
        put(&mut cascade, "conns/k5", Value::Null);
        take_reads(&mut cascade);
        assert_eq!(read_at(&mut cascade, "conns/k7"), Some(Value::from(7i64)));
        assert_eq!(cascade.lower().lists, Vec::<Path>::new());
        assert_eq!(take_reads(&mut cascade), vec![(path!("conns/k7"), 1)]);
    }

    #[test]
    fn cascade_reads_one_child_of_an_id_keyed_map_alone() {
        // Ids from 1, as handle ids are: no array has these names.
        let mut cascade = counting("", 1..=1000);
        put(&mut cascade, "conns/5", "edited"); // transparent map at `conns`
        take_reads(&mut cascade);
        assert_eq!(read_at(&mut cascade, "conns/7"), Some(Value::from(7i64)));
        assert_eq!(take_reads(&mut cascade), vec![(path!("conns/7"), 1)]);
        // A miss reads only itself; a layer-answered path reads nothing.
        assert_eq!(read_at(&mut cascade, "conns/5000"), None);
        assert_eq!(take_reads(&mut cascade), vec![(path!("conns/5000"), 0)]);
        assert_eq!(
            read_at(&mut cascade, "conns/5"),
            Some(Value::from("edited"))
        );
        assert_eq!(take_reads(&mut cascade), vec![]);
        // Writing another child reads nothing either.
        put(&mut cascade, "conns/9", "edited");
        assert_eq!(take_reads(&mut cascade), vec![]);

        // Ids exactly `0..n` list like an array: telling which costs one
        // read of the map, and only when the child read finds something.
        let mut cascade = counting("", 0..1000);
        put(&mut cascade, "conns/5", "edited");
        take_reads(&mut cascade);
        assert_eq!(read_at(&mut cascade, "conns/7"), Some(Value::from(7i64)));
        assert_eq!(
            take_reads(&mut cascade),
            vec![(path!("conns/7"), 1), (path!("conns"), 1001)]
        );
        assert_eq!(read_at(&mut cascade, "conns/5000"), None);
        assert_eq!(take_reads(&mut cascade), vec![(path!("conns/5000"), 0)]);
    }

    #[test]
    fn cascade_lists_and_pages_a_merged_node_from_names_alone() {
        let mut cascade = counting("k", 0..1000);
        put(&mut cascade, "conns/k5", "edited"); // transparent map at `conns`
        put(&mut cascade, "conns/k7", Value::Null);
        put(&mut cascade, "conns/new", 1i64);
        take_reads(&mut cascade);
        let page = cascade
            .read_children_page(&path!("conns"), 0, 1)
            .unwrap()
            .unwrap();
        assert_eq!(page.names, vec!["k0".to_string()]);
        let names = cascade.read_children(&path!("conns")).unwrap().unwrap();
        assert_eq!(names.len(), 1000);
        assert!(names.contains(&"new".to_string()) && !names.contains(&"k7".to_string()));
        // Neither read a lower value.
        assert_eq!(take_reads(&mut cascade), vec![]);
        // They list what a read shows.
        let read = cascade.read(&path!("conns")).unwrap().unwrap();
        assert_eq!(
            Some(names),
            read.as_value().map(crate::children::names_of_value)
        );
        // Beneath a node that answers alone, the layer lists alone.
        put(
            &mut cascade,
            "conns/k1",
            map_of(&[("a", Value::from(1i64))]),
        );
        take_reads(&mut cascade);
        assert_eq!(
            cascade.read_children(&path!("conns/k1")).unwrap(),
            Some(vec!["a".to_string()])
        );
        assert_eq!(take_reads(&mut cascade), vec![]);
    }

    #[test]
    fn cascade_handles_keys_that_need_encoding() {
        let at = |keys: &[&str]| {
            keys.iter()
                .fold(path!(""), |at, key| at.child(PathComponent::encode(key)))
        };
        let mut lower = MapStore::new();
        put(&mut lower, &at(&["a b"]).to_string(), 1i64);
        put(&mut lower, &at(&["x/y", "w v"]).to_string(), 2i64);
        put(&mut lower, &at(&["x/y", "keep"]).to_string(), 5i64);
        let mut model = snapshot(&lower);
        let mut cascade = Cascade::new(lower);
        for (to, value) in [
            (at(&["x/y", "w v"]), Value::from(3i64)),
            (at(&["x/y", "new key"]), Value::from(4i64)),
            (at(&["a b"]), Value::Null),
            (at(&["q r", "s t"]), Value::Null),
        ] {
            model.write(&to, Record::parsed(value.clone())).unwrap();
            cascade.write(&to, Record::parsed(value)).unwrap();
        }
        for probe in [at(&[]), at(&["x/y"]), at(&["x/y", "w v"]), at(&["a b"])] {
            assert_eq!(value_of(&mut cascade, &probe), value_of(&mut model, &probe));
            assert_eq!(
                cascade.read_children(&probe).unwrap(),
                model.read_children(&probe).unwrap(),
                "{probe}"
            );
        }
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
        let shown = value_of(&mut cascade, &path!(""));
        let mut base = snapshot(cascade.lower());
        assert_eq!(cascade.layer().apply(base.root().cloned()), shown);
        cascade.layer().write_to(&mut base).unwrap();
        assert_eq!(value_of(&mut base, &path!("")), shown);
        assert!(cascade.revert(&at(&["x/y", "w v"])).unwrap());
        assert_eq!(
            value_of(&mut cascade, &at(&["x/y", "w v"])),
            Some(Value::from(2i64))
        );
    }

    /// A lower store that fails every read at or beneath `broken`.
    struct Failing(MapStore);

    impl Failing {
        fn check(from: &Path) -> Result<(), Error> {
            match from.iter().next() {
                Some("broken") => Err(Error::store("failing", "read", "broken")),
                _ => Ok(()),
            }
        }
    }

    impl Reader for Failing {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            Self::check(from)?;
            self.0.read(from)
        }
        fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
            Self::check(from)?;
            self.0.read_children(from)
        }
    }

    #[test]
    fn cascade_propagates_lower_errors_only_where_it_reads_the_lower_store() {
        let mut cascade = Cascade::new(Failing(mem(&[
            ("broken/x", Value::from(1i64)),
            ("fine", Value::from(1i64)),
        ])));
        put(&mut cascade, "fine", 2i64);
        fn failed<T>(result: Result<T, Error>) -> bool {
            matches!(result, Err(Error::Store { .. }))
        }
        assert!(failed(cascade.read(&path!("broken"))));
        assert!(failed(cascade.read_children(&path!("broken/x"))));
        assert!(failed(
            cascade.write(&path!("broken/x/y"), Record::parsed(Value::from(1i64)))
        ));
        assert!(cascade.layer().root().is_some_and(|root| {
            root.transparent_children()
                .is_some_and(|children| !children.contains_key("broken"))
        }));
        // A write at `broken` itself needs nothing from the lower store, and
        // the layer then answers there alone.
        put(&mut cascade, "broken", map_of(&[("y", Value::from(2i64))]));
        assert_eq!(
            read_at(&mut cascade, "broken"),
            Some(map_of(&[("y", Value::from(2i64))]))
        );
        assert_eq!(read_at(&mut cascade, "broken/x"), None);
        assert_eq!(
            cascade.read_children(&path!("broken")).unwrap(),
            Some(vec!["y".to_string()])
        );
        assert_eq!(read_at(&mut cascade, "fine"), Some(Value::from(2i64)));
    }

    #[test]
    fn cascade_stacks_with_arrays_and_kind_changes_in_the_middle_tier() {
        let system = mem(&[
            ("items", Value::from(vec!["a", "b", "c"])),
            ("cfg/theme", Value::from("dark")),
        ]);
        let mut user = Cascade::new(Cascade::new(system));
        put(user.lower_mut(), "items/1", "B"); // org copies `items` up
        put(&mut user, "items/2", "C"); // user copies org's view up
        put(&mut user, "cfg/font", "mono"); // transparent map at `cfg`
        assert_eq!(
            read_at(&mut user, "items"),
            Some(Value::from(vec!["a", "B", "C"]))
        );
        // System changes no longer reach either copy.
        put(
            user.lower_mut().lower_mut(),
            "items",
            Value::from(vec!["z"]),
        );
        assert_eq!(
            read_at(&mut user, "items"),
            Some(Value::from(vec!["a", "B", "C"]))
        );
        assert_eq!(
            read_at(user.lower_mut(), "items"),
            Some(Value::from(vec!["a", "B", "c"]))
        );
        // Org turns `cfg` into an array: the user tier shows its own
        // children there, and nothing of the array beneath.
        put(user.lower_mut(), "cfg", Value::from(vec!["x"]));
        assert_eq!(
            read_at(&mut user, "cfg"),
            Some(map_of(&[("font", Value::from("mono"))]))
        );
        assert_eq!(read_at(&mut user, "cfg/0"), None);
        assert_eq!(
            user.read_children(&path!("cfg")).unwrap(),
            Some(vec!["font".to_string()])
        );
        crate::conformance::check_read_consistency(&mut user, &path!(""), 4);
        // Reverting the user tier shows org's array again.
        assert!(user.revert(&path!("cfg")).unwrap());
        assert_eq!(read_at(&mut user, "cfg/0"), Some(Value::from("x")));
    }

    #[test]
    fn cascade_merges_raw_records_only_where_untouched() {
        use crate::test_support::RawMapStore;
        let raw = || Record::raw(bytes::Bytes::from_static(b"{}"), crate::Format::JSON);
        let mut cascade = Cascade::new(RawMapStore::new());
        put(&mut cascade, "merged/x", 1i64);
        cascade
            .lower_mut()
            .write(&path!("untouched"), raw())
            .unwrap();
        cascade.lower_mut().write(&path!("merged"), raw()).unwrap();
        // Untouched, a raw record passes through.
        assert!(cascade.read(&path!("untouched")).unwrap().unwrap().is_raw());
        // Merging into one, or editing beneath one, is refused rather than
        // guessed.
        assert!(matches!(
            cascade.read(&path!("merged")),
            Err(Error::UnsupportedFormat(_))
        ));
        assert!(matches!(
            cascade.write(&path!("untouched/y"), Record::parsed(Value::from(1i64))),
            Err(Error::UnsupportedFormat(_))
        ));
        // A raw write is refused like `MemoryStore` refuses it.
        assert!(matches!(
            cascade.write(
                &path!("w"),
                Record::raw(bytes::Bytes::from_static(b"1"), crate::Format::JSON)
            ),
            Err(Error::UnsupportedFormat(_))
        ));
    }

    /// A seeded xorshift generator for the random-history laws.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    /// A small key alphabet: map keys, array indices, and a link's `path`.
    const KEYS: [&str; 5] = ["a", "b", "path", "0", "1"];

    fn random_path(rng: &mut Rng) -> Path {
        let depth = [0, 1, 1, 2, 2, 2, 3, 3][rng.below(8)];
        let mut at = path!("");
        for _ in 0..depth {
            at = at.child(PathComponent::try_new(KEYS[rng.below(KEYS.len())]).unwrap());
        }
        at
    }

    fn random_value(rng: &mut Rng, depth: usize) -> Value {
        match rng.below(if depth == 0 { 3 } else { 6 }) {
            0 => Value::from(rng.below(3) as i64),
            1 => Value::from(["x", "y"][rng.below(2)]),
            2 => Value::from(rng.below(2) == 0),
            3 => Value::Array(
                (0..rng.below(3))
                    .map(|_| random_value(rng, depth - 1))
                    .collect(),
            ),
            _ => Value::Map(
                (0..rng.below(3))
                    .map(|_| {
                        let key = KEYS[rng.below(KEYS.len())].to_string();
                        (key, random_value(rng, depth - 1))
                    })
                    .collect(),
            ),
        }
    }

    fn random_write(rng: &mut Rng) -> (Path, Value) {
        let at = random_path(rng);
        let value = if rng.below(10) < 3 {
            Value::Null
        } else {
            random_value(rng, 2)
        };
        (at, value)
    }

    fn random_lower(rng: &mut Rng) -> MapStore {
        let mut store = MapStore::new();
        for _ in 0..rng.below(8) {
            let (at, value) = random_write(rng);
            let _ = store.write(&at, Record::parsed(value));
        }
        store
    }

    fn snapshot(store: &MapStore) -> MapStore {
        store
            .root()
            .cloned()
            .map_or_else(MapStore::new, MapStore::with_root)
    }

    /// Every path over `KEYS`, three levels deep.
    fn random_probes() -> Vec<Path> {
        let mut probes = vec![path!("")];
        let mut level = vec![path!("")];
        for _ in 0..3 {
            level = level
                .iter()
                .flat_map(|at| {
                    KEYS.iter()
                        .map(|key| at.child(PathComponent::try_new(*key).unwrap()))
                })
                .collect();
            probes.extend(level.iter().cloned());
        }
        probes
    }

    /// Whether a read shows a mergeable map or nothing (a `Null` root counts
    /// as nothing).
    fn map_or_nothing(read: Option<Value>) -> bool {
        match read {
            None | Some(Value::Null) => true,
            Some(Value::Map(map)) => mergeable(&map),
            Some(_) => false,
        }
    }

    /// Restart and commit (laws 1 and 7) against the cascade as it is now.
    fn check_restart_and_commit(cascade: &mut Cascade<MapStore>, probes: &[Path], case: &str) {
        let shown = value_of(cascade, &path!(""));
        let mut restarted =
            Cascade::with_layer(snapshot(cascade.lower()), round_trip(cascade.layer()));
        for at in probes {
            assert_eq!(
                value_of(&mut restarted, at),
                value_of(cascade, at),
                "restart at {at}: {case}"
            );
        }
        let mut base = snapshot(cascade.lower());
        assert_eq!(
            cascade.layer().apply(base.root().cloned()),
            shown,
            "apply: {case}"
        );
        cascade.layer().write_to(&mut base).unwrap();
        assert_eq!(value_of(&mut base, &path!("")), shown, "commit: {case}");
    }

    #[test]
    fn cascade_laws_hold_for_random_histories() {
        let probes = random_probes();
        let mut rng = Rng(0x5eed_cafe_f00d_1234);
        let mut kinds = [0usize; 5];
        // Deleted paths the lower store then gained.
        let mut regained = 0;
        let discriminant = |result: &Result<Path, Error>| {
            result.as_ref().map(|_| ()).map_err(std::mem::discriminant)
        };
        for case in 0..2_000 {
            let lower = random_lower(&mut rng);
            let mut model = snapshot(&lower);
            // Persisted, so every edit also goes through `to_value` into a
            // store, and restarts come back through `from_value`.
            let saved = Shared::new(MapStore::new());
            let at = path!("layers/config");
            let mut cascade = Cascade::persisted(lower, saved.clone(), at.clone()).unwrap();
            let mut history = vec![format!("lower {:?}", model.root())];
            // Deletes beneath maps or nothing (in the cascade's view), not
            // rewritten since: they hold whatever the lower store gains.
            let mut held: Vec<Path> = Vec::new();
            // Writes follow `MemoryStore` over a snapshot of the lower store.
            for _ in 0..rng.below(10) {
                let (at, value) = random_write(&mut rng);
                history.push(format!("write {at} = {value:?}"));
                let whiteout = value.is_null()
                    && (0..at.len())
                        .all(|depth| map_or_nothing(value_of(&mut model, &at.slice(0, depth))));
                let null = value.is_null();
                let expected = model.write(&at, Record::parsed(value.clone()));
                let got = cascade.write(&at, Record::parsed(value));
                assert_eq!(
                    discriminant(&got),
                    discriminant(&expected),
                    "case {case}: {history:#?}: {got:?} vs {expected:?}"
                );
                if got.is_ok() && !null {
                    held.retain(|gone| !gone.has_prefix(&at) && !at.has_prefix(gone));
                }
                if got.is_ok() && whiteout {
                    held.push(at);
                }
            }
            let case = format!("case {case}: {history:#?}");
            for at in &probes {
                assert_eq!(
                    value_of(&mut cascade, at),
                    value_of(&mut model, at),
                    "model at {at}: {case}"
                );
            }
            check_restart_and_commit(&mut cascade, &probes, &case);
            // The store holds the layer, and a restart from it reads the same.
            let stored = value_of(&mut saved.clone(), &at);
            let encoded = Some(cascade.layer().to_value()).filter(|v| !v.is_null());
            assert_eq!(stored, encoded, "stored: {case}");
            let lower = snapshot(cascade.lower());
            let mut restarted = Cascade::persisted(lower, saved.clone(), at.clone()).unwrap();
            assert_eq!(
                restarted.layer(),
                cascade.layer(),
                "persisted restart: {case}"
            );
            for probe in &probes {
                assert_eq!(
                    value_of(&mut restarted, probe),
                    value_of(&mut cascade, probe),
                    "persisted restart at {probe}: {case}"
                );
            }
            if let Some(root) = cascade.layer().root() {
                count_nodes(root, &mut kinds);
            }
            // Law 2: the lower store is live.
            let mut changes = Vec::new();
            for _ in 0..rng.below(5) {
                let (at, value) = random_write(&mut rng);
                changes.push(format!("lower {at} = {value:?}"));
                let _ = cascade.lower_mut().write(&at, Record::parsed(value));
            }
            // The lower store gains deleted paths.
            for gone in &held {
                if rng.below(2) == 0 {
                    changes.push(format!("lower {gone} = \"gained\""));
                    let gained = cascade
                        .lower_mut()
                        .write(gone, Record::parsed(Value::from("gained")));
                    if gained.is_ok() {
                        regained += 1;
                    }
                }
            }
            let case = format!("{case}, then {changes:#?}");
            // Listings and pages name what reads show.
            for at in &probes {
                let shown = value_of(&mut cascade, at);
                let names = shown.as_ref().map(crate::children::names_of_value);
                assert_eq!(
                    cascade.read_children(at).unwrap(),
                    names,
                    "names at {at}: {case}"
                );
                let page = cascade.read_children_page(at, 0, 2).unwrap();
                assert_eq!(
                    page.map(|page| page.names),
                    names.map(|names| names.into_iter().take(2).collect::<Vec<_>>()),
                    "page at {at}: {case}"
                );
            }
            // Whiteouts hold, unless the lower store put something other
            // than a map above one (that shows through whole).
            for gone in &held {
                let shown_through = (0..gone.len())
                    .any(|depth| !map_or_nothing(value_of(&mut cascade, &gone.slice(0, depth))));
                if !shown_through {
                    assert_eq!(
                        value_of(&mut cascade, gone),
                        None,
                        "whiteout {gone}: {case}"
                    );
                }
            }
            let squashed = cascade.layer().apply(cascade.lower().root().cloned());
            for at in &probes {
                assert_eq!(
                    value_of(&mut cascade, at),
                    squashed.as_ref().and_then(|v| v.get(at)).cloned(),
                    "live at {at}: {case}"
                );
            }
            check_restart_and_commit(&mut cascade, &probes, &case);
            // (A link the generator stored would dangle, as in MemoryStore.)
            if squashed.as_ref().is_some_and(|shown| !has_link(shown)) {
                crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
            }
        }
        // The histories reached every kind of node, and tested whiteouts.
        assert!(kinds.iter().all(|&n| n > 100), "{kinds:?}");
        assert!(regained > 100, "{regained}");
    }

    /// A cascade over a random lower store after a random history, and the
    /// history.
    fn random_cascade(rng: &mut Rng) -> (Cascade<MapStore>, Vec<String>) {
        let lower = random_lower(rng);
        let mut history = vec![format!("lower {:?}", lower.root())];
        let mut cascade = Cascade::new(lower);
        for _ in 0..rng.below(10) {
            let (at, value) = random_write(rng);
            history.push(format!("write {at} = {value:?}"));
            let _ = cascade.write(&at, Record::parsed(value));
        }
        (cascade, history)
    }

    #[test]
    fn layer_to_value_round_trips_random_layers_through_a_store() {
        let mut rng = Rng(0x7a1e_0bad_cafe_0001);
        let mut kinds = [0usize; 5];
        let at = path!("layers/x");
        for case in 0..2_000 {
            let (cascade, history) = random_cascade(&mut rng);
            let layer = cascade.layer();
            if let Some(root) = layer.root() {
                count_nodes(root, &mut kinds);
            }
            let mut store = MapStore::new();
            store.write(&at, Record::parsed(layer.to_value())).unwrap();
            let back = match value_of(&mut store, &at) {
                None => Layer::new(),
                Some(value) => Layer::from_value(&value).unwrap(),
            };
            assert_eq!(&back, layer, "case {case}: {history:#?}");
            assert_eq!(&round_trip(layer), layer, "serde, case {case}");
        }
        assert!(kinds.iter().all(|&n| n > 50), "{kinds:?}");
    }

    #[test]
    fn cascade_revert_laws_hold_for_random_histories() {
        let probes = random_probes();
        let mut rng = Rng(0x0ebe_47a1_5eed_0002);
        let mut reverted = 0;
        let mut compared = 0;
        for case in 0..2_000 {
            let (mut cascade, mut history) = random_cascade(&mut rng);
            for _ in 0..rng.below(4) {
                let (at, value) = random_write(&mut rng);
                history.push(format!("lower {at} = {value:?}"));
                let _ = cascade.lower_mut().write(&at, Record::parsed(value));
            }
            let target = random_path(&mut rng);
            history.push(format!("revert {target}"));
            // Whether only merging nodes (transparent maps, `Whiteouts`)
            // over lower maps stand above `target` in the layer.
            let mut merging_above = true;
            let mut lower = snapshot(cascade.lower());
            let mut node = cascade.layer().root();
            for depth in 0..target.len() {
                let Some(here) = node else { break };
                let over_map = matches!(
                    value_of(&mut lower, &target.slice(0, depth)),
                    Some(Value::Map(map)) if mergeable(&map)
                );
                let Some(children) = here.transparent_children().filter(|_| over_map) else {
                    merging_above = false;
                    break;
                };
                node = PathComponent::key_of(&target[depth])
                    .and_then(|key| children.get(key.as_ref()));
            }
            if cascade.revert(&target).unwrap() {
                reverted += 1;
            }
            let case = format!("case {case}: {history:#?}");
            if merging_above {
                compared += 1;
                assert_eq!(
                    value_of(&mut cascade, &target),
                    value_of(cascade.lower_mut(), &target),
                    "reverted {target}: {case}"
                );
            }
            for at in &probes {
                let names = value_of(&mut cascade, at)
                    .as_ref()
                    .map(crate::children::names_of_value);
                assert_eq!(
                    cascade.read_children(at).unwrap(),
                    names,
                    "names at {at}: {case}"
                );
            }
            check_restart_and_commit(&mut cascade, &probes, &case);
            // (A link the generator stored would dangle, as in MemoryStore.)
            let shown = value_of(&mut cascade, &path!(""));
            if shown.as_ref().is_some_and(|shown| !has_link(shown)) {
                crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
            }
        }
        assert!(reverted > 200, "{reverted}");
        assert!(compared > 200, "{compared}");
    }

    /// Counts of `Set`, `Delete`, opaque map, transparent map and
    /// `Whiteouts` nodes.
    fn count_nodes(node: &LayerNode, kinds: &mut [usize; 5]) {
        match node {
            LayerNode::Set(_) => kinds[0] += 1,
            LayerNode::Delete => kinds[1] += 1,
            LayerNode::Map { opaque, children } => {
                kinds[if *opaque { 2 } else { 3 }] += 1;
                children
                    .values()
                    .for_each(|child| count_nodes(child, kinds));
            }
            LayerNode::Whiteouts(children) => {
                kinds[4] += 1;
                children
                    .values()
                    .for_each(|child| count_nodes(child, kinds));
            }
        }
    }

    #[test]
    fn cascade_opacity_holds_for_random_lowers() {
        let mut rng = Rng(0x0bad_5eed_1357_9bdf);
        for case in 0..1_000 {
            // A whole-map write hides what the lower store gains beneath it.
            let mut cascade = Cascade::new(random_lower(&mut rng));
            let at = random_path(&mut rng);
            let written = Value::Map(
                [
                    ("seed".to_string(), Value::from(1i64)),
                    ("a".to_string(), random_value(&mut rng, 1)),
                ]
                .into(),
            );
            if cascade.write(&at, Record::parsed(written.clone())).is_ok() {
                let (beneath, value) = random_write(&mut rng);
                let _ = cascade
                    .lower_mut()
                    .write(&at.join(&beneath), Record::parsed(value));
                assert_eq!(value_of(&mut cascade, &at), Some(written), "case {case}");
            }
            // A deep write shows what the lower store gains beside it (where
            // it passes through maps only: through an array it copies up).
            let mut cascade = Cascade::new(random_lower(&mut rng));
            let at = random_path(&mut rng);
            let seed = Record::parsed(Value::Map([("seed".to_string(), Value::from(1i64))].into()));
            if at.iter().any(|c| c != "a" && c != "b")
                || cascade.lower_mut().write(&at, seed).is_err()
            {
                continue;
            }
            let (x, y) = if rng.below(2) == 0 {
                ("a", "b")
            } else {
                ("b", "a")
            };
            let deep = random_value(&mut rng, 1);
            put(
                &mut cascade,
                &at.child(PathComponent::try_new(x).unwrap()).to_string(),
                deep.clone(),
            );
            let gained = random_value(&mut rng, 1);
            let beside = at.child(PathComponent::try_new(y).unwrap());
            cascade
                .lower_mut()
                .write(&beside, Record::parsed(gained.clone()))
                .unwrap();
            assert_eq!(value_of(&mut cascade, &beside), Some(gained), "case {case}");
        }
    }

    #[test]
    fn masked_matches_requested_paths_so_aliases_need_their_own_pattern() {
        use crate::overlay_store::{OverlayStore, RedirectMode};
        let overlay = || {
            let mut overlay = OverlayStore::new();
            overlay
                .mount(path!("data"), mem(&[("key", Value::from("s3cret"))]))
                .unwrap();
            overlay
                .add_redirect(path!("alias"), path!("data"), RedirectMode::ReadOnly, None)
                .unwrap();
            overlay
        };
        // The documented limitation: the alias is another path.
        let mut masked = Masked::new(overlay(), vec![PathPattern::prefix(path!("data/key"))]);
        assert!(format!("{:?}", value_of(&mut masked, &path!("alias"))).contains("s3cret"));
        // A pattern per path closes it...
        let mut masked = Masked::new(
            overlay(),
            vec![
                PathPattern::prefix(path!("data/key")),
                PathPattern::prefix(path!("alias/key")),
            ],
        );
        for at in ["", "alias", "data", "alias/key"] {
            let shown = format!("{:?}", value_of(&mut masked, &Path::parse(at).unwrap()));
            assert!(!shown.contains("s3cret"), "{at}: {shown}");
        }
        // ...as does masking the owning store before mounting it.
        let mut overlay = OverlayStore::new();
        overlay
            .mount(
                path!("data"),
                Masked::new(
                    mem(&[("key", Value::from("s3cret"))]),
                    vec![PathPattern::exact(path!("key"))],
                ),
            )
            .unwrap();
        overlay
            .add_redirect(path!("alias"), path!("data"), RedirectMode::ReadOnly, None)
            .unwrap();
        for at in ["", "alias", "data", "alias/key"] {
            let shown = format!("{:?}", value_of(&mut overlay, &Path::parse(at).unwrap()));
            assert!(!shown.contains("s3cret"), "{at}: {shown}");
        }
    }

    #[cfg(feature = "async")]
    #[tokio::test]
    async fn masked_detached_reads_redact_ancestors() {
        use crate::{DetachedFuture, DetachedReader};
        struct Detached(MapStore);
        impl DetachedReader for Detached {
            fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
                let result = self.0.read(from);
                Box::pin(async move { result })
            }
        }
        let mut masked = Masked::new(
            Detached(mem(&[("a/secret", Value::from("s3cret"))])),
            vec![PathPattern::exact(path!("a/secret"))],
        );
        for p in ["", "a", "a/secret", "a/secret/x"] {
            let read = masked
                .read_detached(&Path::parse(p).unwrap())
                .await
                .unwrap();
            assert!(!format!("{read:?}").contains("s3cret"), "{p}");
        }
    }

    #[test]
    fn masked_children_and_pages_of_ancestors_hide_nothing_secret() {
        let mut masked = Masked::new(
            mem(&[
                ("a/secret/x", Value::from("s3cret")),
                ("a/open", Value::from(1i64)),
                (
                    "list",
                    Value::Array(vec![Value::from("s3cret"), Value::from("ok")]),
                ),
            ]),
            vec![
                PathPattern::exact(path!("a/secret")),
                PathPattern::exact(path!("list/0")),
            ],
        );
        for p in ["", "a", "a/secret", "a/secret/x", "list", "list/0"] {
            let at = Path::parse(p).unwrap();
            let shown = format!("{:?}", value_of(&mut masked, &at));
            assert!(!shown.contains("s3cret"), "{p}: {shown}");
            let names = format!("{:?}", masked.read_children(&at).unwrap());
            assert!(!names.contains("s3cret"), "{p}: {names}");
        }
        let mut names = crate::ChildNames::new(masked, 10, 1000).unwrap();
        let page = crate::ChildNames::<MapStore>::address(0, 10, &path!("a/secret"));
        assert_eq!(
            names
                .read(&page.join(&path!("names")))
                .unwrap()
                .unwrap()
                .as_value(),
            Some(&Value::Array(vec![]))
        );
        let mut masked = names.into_inner();
        crate::conformance::check_read_consistency(&mut masked, &path!(""), 6);
    }
}

#[cfg(feature = "async")]
mod detached {
    use super::*;
    use crate::{DetachedFuture, DetachedReader, DetachedWriter};

    /// Shared access to a detached store. The lock covers only operation
    /// construction and is released before polling the returned future.
    /// Unlike `Shared`, this delegates to detached operations, not sync ones.
    /// Acceptance and future-drop behavior are inherited from the provider.
    ///
    /// Lock poisoning follows the crate-wide policy documented on
    /// [`Shared`]: a panic during construction is recovered from, and the
    /// next operation is constructed against the provider as it was left.
    pub struct DetachedShared<S>(Arc<Mutex<S>>);

    impl<S> DetachedShared<S> {
        /// Wrap a detached store for shared access; clones share it.
        pub fn new(inner: S) -> Self {
            Self(Arc::new(Mutex::new(inner)))
        }

        fn lock(&self) -> std::sync::MutexGuard<'_, S> {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        }
    }
    impl<S> Clone for DetachedShared<S> {
        fn clone(&self) -> Self {
            Self(self.0.clone())
        }
    }
    impl<S: DetachedReader> crate::SharedReader for DetachedShared<S> {
        fn read_shared(&self, path: Path) -> DetachedFuture<Option<Record>> {
            self.lock().read_detached(&path)
        }
    }
    impl<S: DetachedWriter> crate::SharedWriter for DetachedShared<S> {
        fn write_shared(&self, path: Path, record: Record) -> DetachedFuture<Path> {
            self.lock().write_detached(&path, record)
        }
    }
    impl<S: DetachedReader> DetachedReader for DetachedShared<S> {
        fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
            self.lock().read_detached(from)
        }
    }
    impl<S: DetachedWriter> DetachedWriter for DetachedShared<S> {
        fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
            self.lock().write_detached(to, data)
        }
    }

    impl<S: DetachedReader> DetachedReader for ReadOnly<S> {
        fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
            self.0.read_detached(from)
        }
    }
    impl<S: Send> DetachedWriter for ReadOnly<S> {
        fn write_detached(&mut self, to: &Path, _: Record) -> DetachedFuture<Path> {
            let error = Error::permission_denied(format!("store is read-only (write to {to})"));
            Box::pin(async move { Err(error) })
        }
    }
    impl<S: DetachedReader> DetachedReader for Rooted<S> {
        fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
            let operation = self.inner.read_detached(&self.root.join(from));
            let root = self.root.clone();
            Box::pin(async move { super::rebase_links(&root, operation.await?) })
        }
    }
    impl<S: DetachedWriter> DetachedWriter for Rooted<S> {
        fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
            let operation = self.inner.write_detached(&self.root.join(to), data);
            let root = self.root.clone();
            Box::pin(async move {
                let result = operation.await?;
                result
                    .strip_prefix(&root)
                    .ok_or_else(|| escaped_root(&result))
            })
        }
    }
    impl<S: DetachedReader> DetachedReader for Masked<S> {
        fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
            if let Some((node, rest)) = self.masked_node(from) {
                let Some(shown) = self.shown(&rest) else {
                    return Box::pin(async { Ok(None) });
                };
                let operation = self.inner.read_detached(&node);
                return Box::pin(
                    async move { Ok(operation.await?.map(|_| Record::parsed(shown))) },
                );
            }
            let operation = self.inner.read_detached(from);
            if !may_mask_below(&self.patterns, from) {
                return operation;
            }
            let patterns = self.patterns.clone();
            let mask = self.mask.clone();
            let at = from.clone();
            Box::pin(async move { redact_record(&patterns, &mask, &at, operation.await?) })
        }
    }
    impl<S: DetachedWriter> DetachedWriter for Masked<S> {
        fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
            self.inner.write_detached(to, data)
        }
    }
}
#[cfg(feature = "async")]
pub use detached::DetachedShared;
