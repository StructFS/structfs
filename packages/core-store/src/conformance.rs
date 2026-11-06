//! Conformance checks for the StructFS store conventions.
//!
//! StructFS asserts several semantics by convention rather than by trait
//! signature. This module makes them checkable: call these functions from
//! a store's test suite to certify it instead of re-deriving the semantics
//! by hand.
//!
//! Each check panics with a descriptive message on violation, so calling
//! one from a `#[test]` is all a store's suite needs:
//!
//! ```rust
//! use structfs_core_store::{conformance, MemoryStore};
//!
//! conformance::check_conventions(&mut MemoryStore::new());
//! ```
//!
//! The checks write under top-level components prefixed `conformance_`;
//! run them against a fresh store instance.
//!
//! [`check_read_consistency`] is read-only and applies to any [`Reader`],
//! including read-only lens stores (`meta`, `docs`) that the write checks
//! cannot exercise.

use crate::{path, Error, Format, Path, PathComponent, Reader, Record, Reference, Store, Value};

/// Run every convention check against a fresh store, then
/// [`check_read_consistency`] over everything they wrote (from the root,
/// eight levels deep).
pub fn check_conventions<S: Store>(store: &mut S) {
    check_leaf_roundtrip(store);
    check_missing_reads_none(store);
    check_deep_write_creates_intermediates(store);
    check_prefix_read_returns_children(store);
    check_read_children(store);
    check_read_children_page(store);
    check_raw_record_write(store);
    check_null_write_deletes_subtree(store);
    check_map_write_replaces_subtree(store);
    check_non_component_keys(store);
    check_array_elements(store);
    check_read_consistency(store, &path!(""), 8);
}

fn read_value<S: Reader + ?Sized>(store: &mut S, path: &Path) -> Option<Value> {
    store
        .read(path)
        .unwrap_or_else(|e| panic!("read {} failed: {}", path, e))
        .map(|record| {
            record
                .as_value()
                .unwrap_or_else(|| panic!("read {} returned a raw record", path))
                .clone()
        })
}

/// A leaf written at a path reads back equal.
pub fn check_leaf_roundtrip<S: Store>(store: &mut S) {
    let p = path!("conformance_leaf/value");
    store
        .write(&p, Record::parsed(Value::from("roundtrip")))
        .expect("leaf write failed");
    assert_eq!(
        read_value(store, &p),
        Some(Value::from("roundtrip")),
        "leaf write/read did not roundtrip"
    );
}

/// Reading a path that was never written returns `Ok(None)`.
pub fn check_missing_reads_none<S: Store>(store: &mut S) {
    assert_eq!(
        read_value(store, &path!("conformance_missing/never_written")),
        None,
        "missing path must read as None, not an error or a value"
    );
}

/// Writing a deep path creates intermediate maps.
pub fn check_deep_write_creates_intermediates<S: Store>(store: &mut S) {
    store
        .write(
            &path!("conformance_deep/a/b/c"),
            Record::parsed(Value::from(1i64)),
        )
        .expect("deep write must create intermediate maps");
    for prefix in [
        "conformance_deep",
        "conformance_deep/a",
        "conformance_deep/a/b",
    ] {
        let p = Path::parse(prefix).unwrap();
        assert!(
            matches!(read_value(store, &p), Some(Value::Map(_))),
            "intermediate {} must exist as a map after a deep write",
            prefix
        );
    }
}

/// Reading at a prefix returns a `Value::Map` containing the children.
pub fn check_prefix_read_returns_children<S: Store>(store: &mut S) {
    store
        .write(
            &path!("conformance_tree/users/alice"),
            Record::parsed(Value::from(1i64)),
        )
        .expect("write failed");
    store
        .write(
            &path!("conformance_tree/users/bob"),
            Record::parsed(Value::from(2i64)),
        )
        .expect("write failed");

    match read_value(store, &path!("conformance_tree/users")) {
        Some(Value::Map(map)) => {
            assert!(
                map.contains_key("alice") && map.contains_key("bob"),
                "prefix read must include children as map keys, got: {:?}",
                map.keys().collect::<Vec<_>>()
            );
        }
        other => panic!(
            "prefix read must return a map of children, got: {:?}",
            other
        ),
    }
}

/// `read_children` enumerates direct children at a prefix.
pub fn check_read_children<S: Store>(store: &mut S) {
    store
        .write(
            &path!("conformance_children/x"),
            Record::parsed(Value::from(1i64)),
        )
        .expect("write failed");
    store
        .write(
            &path!("conformance_children/y"),
            Record::parsed(Value::from(2i64)),
        )
        .expect("write failed");

    let mut children = store
        .read_children(&path!("conformance_children"))
        .expect("read_children failed")
        .expect("read_children must return Some at an existing prefix");
    children.sort();
    assert_eq!(
        children,
        vec!["x".to_string(), "y".to_string()],
        "read_children must enumerate direct children"
    );

    assert_eq!(
        store
            .read_children(&path!("conformance_children_missing"))
            .expect("read_children failed"),
        None,
        "read_children at a missing path must return None"
    );
}

/// `read_children_page` pages the same names `read_children` enumerates,
/// advances its cursor, reports `None` for missing paths, rejects a zero
/// limit with `Error::InvalidArgument`, and an offset past the end of the
/// listing with `Error::Conflict`.
pub fn check_read_children_page<S: Store>(store: &mut S) {
    let parent = path!("conformance_page");
    for name in ["a", "b", "c"] {
        store
            .write(
                &parent.join(&Path::parse(name).unwrap()),
                Record::parsed(Value::from(1i64)),
            )
            .expect("write failed");
    }

    let mut expected = store
        .read_children(&parent)
        .expect("read_children failed")
        .expect("read_children must return Some at an existing prefix");
    expected.sort();

    let mut collected = Vec::new();
    let mut offset = 0;
    let mut pages = 0;
    loop {
        let page = store
            .read_children_page(&parent, offset, 2)
            .expect("read_children_page failed")
            .expect("read_children_page must return Some at an existing prefix");
        assert!(
            page.names.len() <= 2,
            "a page must not exceed the requested limit"
        );
        collected.extend(page.names);
        pages += 1;
        match page.next {
            Some(next) => {
                assert!(next > offset, "next cursor must advance");
                offset = next;
            }
            None => break,
        }
        assert!(pages < 100, "paging must terminate");
    }
    collected.sort();
    assert_eq!(
        collected, expected,
        "paging must enumerate exactly the names read_children returns"
    );
    assert!(
        pages >= 2,
        "three names at limit 2 must take more than one page"
    );

    assert_eq!(
        store
            .read_children_page(&path!("conformance_page_missing"), 0, 2)
            .expect("read_children_page failed"),
        None,
        "read_children_page at a missing path must return None"
    );
    assert!(
        matches!(
            store.read_children_page(&parent, 0, 0),
            Err(Error::InvalidArgument { .. })
        ),
        "a zero page limit must be an InvalidArgument error"
    );
    assert!(
        matches!(
            store.read_children_page(&parent, expected.len() + 1, 1),
            Err(Error::Conflict { .. })
        ),
        "a cursor past the end must be a Conflict error"
    );
}

/// A `Record::Raw` write is either accepted or rejected with a codec-family
/// error (`UnsupportedFormat` or `Codec`) — never another error class, never
/// a panic. A store that accepts raw bytes must still be able to enumerate
/// children at that path (the `read_children` default cannot inspect raw
/// bytes, so such a store must override it).
pub fn check_raw_record_write<S: Store>(store: &mut S) {
    let p = path!("conformance_raw/value");
    match store.write(
        &p,
        Record::raw(bytes::Bytes::from_static(b"{}"), Format::JSON),
    ) {
        Ok(_) => {
            assert!(
                store
                    .read(&p)
                    .unwrap_or_else(|e| panic!("read {} failed: {}", p, e))
                    .is_some(),
                "an accepted raw write must read back as present"
            );
            assert!(
                store.read_children(&p).is_ok(),
                "a store that serves raw records must enumerate their children"
            );
        }
        Err(Error::UnsupportedFormat(_)) | Err(Error::Codec { .. }) => {
            assert_eq!(
                read_value(store, &p),
                None,
                "a rejected raw write must leave nothing behind"
            );
        }
        Err(other) => panic!(
            "raw write must succeed or fail with a codec-family error, got: {}",
            other
        ),
    }
}

/// Writing `Value::Null` deletes the node and its entire subtree, without
/// touching siblings whose names merely share a string prefix.
pub fn check_null_write_deletes_subtree<S: Store>(store: &mut S) {
    store
        .write(
            &path!("conformance_del/accounts/personal/key"),
            Record::parsed(Value::from("secret")),
        )
        .expect("write failed");
    store
        .write(
            &path!("conformance_del/accounts_other"),
            Record::parsed(Value::from("survivor")),
        )
        .expect("write failed");

    store
        .write(
            &path!("conformance_del/accounts"),
            Record::parsed(Value::Null),
        )
        .expect("null write failed");

    assert_eq!(
        read_value(store, &path!("conformance_del/accounts")),
        None,
        "null write must delete the node"
    );
    assert_eq!(
        read_value(store, &path!("conformance_del/accounts/personal/key")),
        None,
        "null write must delete the entire subtree"
    );
    assert_eq!(
        read_value(store, &path!("conformance_del/accounts_other")),
        Some(Value::from("survivor")),
        "null write must be component-wise: string-prefix siblings survive"
    );
}

/// Writing a `Value::Map` at a parent replaces the full state under that
/// path; stale descendants do not survive.
pub fn check_map_write_replaces_subtree<S: Store>(store: &mut S) {
    store
        .write(
            &path!("conformance_replace/cfg/stale"),
            Record::parsed(Value::from("old")),
        )
        .expect("write failed");

    let mut fresh = std::collections::BTreeMap::new();
    fresh.insert("fresh".to_string(), Value::from("new"));
    store
        .write(
            &path!("conformance_replace/cfg"),
            Record::parsed(Value::Map(fresh)),
        )
        .expect("map write failed");

    assert_eq!(
        read_value(store, &path!("conformance_replace/cfg/stale")),
        None,
        "map write at a parent must sweep stale descendants"
    );
    assert_eq!(
        read_value(store, &path!("conformance_replace/cfg/fresh")),
        Some(Value::from("new")),
        "map write must install the new state"
    );
}

/// Map keys that are not plain path components, each exercised through its
/// [`PathComponent::encode`] spelling by [`check_non_component_keys`].
const ODD_KEYS: [&str; 4] = ["a-b", "", "_N_x", "a/b"];

fn spelled(parent: &Path, key: &str) -> Path {
    parent.child(PathComponent::encode(key))
}

/// Map keys that are not path components (`a-b`, `""`, `_N_x`, `a/b`) are
/// addressed by exactly one path each, their [`PathComponent::encode`]
/// spelling: reads, writes, deep writes and `Null` deletes through it reach
/// the key itself (never a shadowing literal key), `read_children` lists the
/// spellings, and no other spelling of a key reads it.
pub fn check_non_component_keys<S: Store>(store: &mut S) {
    let parent = path!("conformance_keys");
    let map: std::collections::BTreeMap<String, Value> = ODD_KEYS
        .iter()
        .enumerate()
        .map(|(i, key)| (key.to_string(), Value::from(i as i64)))
        .collect();
    store
        .write(&parent, Record::parsed(Value::Map(map.clone())))
        .expect("write failed");

    for (i, key) in ODD_KEYS.iter().enumerate() {
        assert_eq!(
            read_value(store, &spelled(&parent, key)),
            Some(Value::from(i as i64)),
            "key {key:?} must read at its encoded spelling"
        );
    }
    let mut names = store
        .read_children(&parent)
        .expect("read_children failed")
        .expect("read_children must return Some at an existing prefix");
    names.sort();
    let mut spellings: Vec<String> = ODD_KEYS
        .iter()
        .map(|key| PathComponent::encode(key).into_string())
        .collect();
    spellings.sort();
    assert_eq!(
        names, spellings,
        "read_children must list each key's encoded spelling"
    );
    // `_N_x` literally is not how the key `_N_x` is spelled.
    assert_eq!(
        read_value(
            store,
            &parent.child(PathComponent::try_new("_N_x").unwrap())
        ),
        None,
        "a key must have no address but its encoded spelling"
    );

    store
        .write(&spelled(&parent, "a-b"), Record::parsed(Value::from("two")))
        .expect("write through a spelling failed");
    store
        .write(
            &spelled(&spelled(&parent, "c d"), "e-f"),
            Record::parsed(Value::from(1i64)),
        )
        .expect("deep write through spellings failed");
    store
        .write(&spelled(&parent, ""), Record::parsed(Value::Null))
        .expect("null write through a spelling failed");

    let mut expected = map;
    expected.insert("a-b".into(), Value::from("two"));
    expected.insert(
        "c d".into(),
        Value::Map([("e-f".to_string(), Value::from(1i64))].into()),
    );
    expected.remove("");
    assert_eq!(
        read_value(store, &parent),
        Some(Value::Map(expected)),
        "writes and deletes through spellings must reach the keys themselves"
    );
}

/// Array elements keep their addresses: element `i` is read, written and
/// listed at its canonical decimal `i` only (`01` addresses nothing and a
/// write there must not touch element 1), and writing `Null` deletes only the
/// last element — deleting any other is `Error::Conflict` and leaves the
/// array unchanged, since it would shift later elements onto new indices.
pub fn check_array_elements<S: Store>(store: &mut S) {
    let items = path!("conformance_array/items");
    let abc = || Value::from(vec!["a", "b", "c"]);
    store
        .write(&items, Record::parsed(abc()))
        .expect("array write failed");
    assert_eq!(
        read_value(store, &items.join(&path!("1"))),
        Some(Value::from("b")),
        "element 1 must read at `1`"
    );
    assert_eq!(
        read_value(store, &items.join(&path!("01"))),
        None,
        "`01` must not address element 1"
    );
    assert_eq!(
        store
            .read_children(&items)
            .expect("read_children failed")
            .expect("read_children must return Some for an array"),
        vec!["0".to_string(), "1".into(), "2".into()],
        "an array's children are its indices"
    );
    let _ = store.write(
        &items.join(&path!("00")),
        Record::parsed(Value::from("overwritten")),
    );
    assert_eq!(
        read_value(store, &items),
        Some(abc()),
        "a write at `00` must not reach element 0"
    );
    let inner = store.write(&items.join(&path!("0")), Record::parsed(Value::Null));
    assert!(
        matches!(inner, Err(Error::Conflict { .. })),
        "deleting an inner array element must be a Conflict, got {inner:?}"
    );
    assert_eq!(
        read_value(store, &items),
        Some(abc()),
        "a refused delete must leave the array unchanged"
    );
    store
        .write(&items.join(&path!("2")), Record::parsed(Value::Null))
        .expect("deleting the last element must succeed");
    assert_eq!(
        read_value(store, &items),
        Some(Value::from(vec!["a", "b"])),
        "deleting the last element must leave the others at their indices"
    );
    assert_eq!(read_value(store, &items.join(&path!("2"))), None);
}

/// Whether `value` is a hypermedia link: [`Reference::from_value`], the one
/// definition (a map whose only entries are a string `path` and optionally a
/// `type`).
fn as_link(value: &Value) -> Option<Reference> {
    Reference::from_value(value)
}

/// Default for [`ReadConsistency::max_reads`].
pub const DEFAULT_MAX_READS: usize = 10_000;

/// Options for [`check_read_consistency_with`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ReadConsistency {
    /// How many levels below the root to walk.
    pub max_depth: usize,
    /// The most `read` and `read_children` calls the check may make; it
    /// fails, naming the path, when the walk would exceed this.
    pub max_reads: usize,
    /// Whether to read the targets of references that lie outside the
    /// walk's root. Off by default: reading a target may have side effects
    /// (executing a request, consuming a stream), and a target outside the
    /// root is not part of what the caller asked to certify.
    pub resolve_outside_root: bool,
    /// Where the minting store's root sits in the store under check. A
    /// Reference's `path` is relative to the root of the store that minted
    /// it, so a link `q` resolves to `link_base/q`. Empty (the default) when
    /// the store is checked directly; the mount point when it is checked
    /// through a mount tree (`ctx/registers` for a register store mounted
    /// there).
    ///
    /// One walk has one base. A tree whose References come from more than
    /// one minting root — an `OverlayStore` (whose mount-point References are
    /// relative to the overlay) with a store that mints its own References
    /// mounted beneath it, or an overlay nested in another — cannot be
    /// certified by a single walk from the outer root: walk each minting
    /// store's subtree with its own base.
    pub link_base: Path,
}

impl ReadConsistency {
    /// Walk `max_depth` levels, with [`DEFAULT_MAX_READS`], references
    /// resolved only inside the root, and an empty link base.
    pub fn new(max_depth: usize) -> Self {
        Self {
            max_depth,
            max_reads: DEFAULT_MAX_READS,
            resolve_outside_root: false,
            link_base: Path::parse("").expect("the empty path is valid"),
        }
    }

    /// Set [`link_base`](Self::link_base).
    #[must_use]
    pub fn with_link_base(mut self, base: Path) -> Self {
        self.link_base = base;
        self
    }

    /// Set [`max_reads`](Self::max_reads).
    #[must_use]
    pub fn with_max_reads(mut self, max_reads: usize) -> Self {
        self.max_reads = max_reads;
        self
    }

    /// Set [`resolve_outside_root`](Self::resolve_outside_root).
    #[must_use]
    pub fn with_resolve_outside_root(mut self, resolve: bool) -> Self {
        self.resolve_outside_root = resolve;
        self
    }
}

/// Every listed child reads back, and references never dangle.
///
/// [`check_read_consistency_with`] with [`ReadConsistency::new(max_depth)`](ReadConsistency::new):
/// at most [`DEFAULT_MAX_READS`] reads, reference targets resolved only
/// inside `root`.
///
/// ```rust
/// use structfs_core_store::{conformance, path, MemoryStore, Record, Value, Writer};
///
/// let mut store = MemoryStore::new();
/// store.write(&path!("users/alice/age"), Record::parsed(Value::from(30i64))).unwrap();
/// conformance::check_read_consistency(&mut store, &path!(""), 8);
/// ```
pub fn check_read_consistency<S: Reader + ?Sized>(store: &mut S, root: &Path, max_depth: usize) {
    check_read_consistency_with(store, root, &ReadConsistency::new(max_depth));
}

/// Every listed child reads back, and references never dangle.
///
/// Walks from `root` down to `options.max_depth` levels and asserts, for
/// every path `p` whose read returns a `Value::Map` (or `Value::Array`) and
/// every key `k` (or index `i`) in it:
///
/// - `read(p/k)` returns `Some(v)` — never `None` or an error — where `k`
///   is addressed by its [`PathComponent::encode`] spelling; and
/// - either `v` equals `read(p)[k]` (by [`Value::semantic_eq`]), or
///   `read(p)[k]` is a link `{"path": q, "type"?: ...}` abbreviating the
///   child, and `read(q)` agrees with `v`.
///
/// A link is a map whose only entries are a string `path` and optionally a
/// `type` (the canonical [`Reference`] shape); a map with any other entry is
/// data. Every link met on the walk must resolve: `read(q)` is `Some`. A
/// link's path is relative to the root of the store that minted it, so it
/// is resolved at [`link_base`](ReadConsistency::link_base)`/q` — set the
/// base to the mount point when checking a store through a mount tree.
///
/// **Reference targets are read.** Only targets inside `root` are, unless
/// [`resolve_outside_root`](ReadConsistency::resolve_outside_root) is set;
/// an abbreviation whose target lies outside is accepted unchecked. A read
/// can have side effects (a broker executing a request, a stream consuming
/// data), so choose the root, and set up the store, accordingly.
///
/// Conversely, every name `read_children(p)` returns must be a single path
/// component that reads back as present at `p/name`, and a path that reads
/// as neither a map nor an array must have no children.
///
/// The walk descends into what `read(p/k)` returns, not into the parent's
/// copy, so abbreviated children are checked as served; it does not walk
/// into link targets. Two consecutive reads must agree, so run this against
/// a store in a quiescent state; stores whose reads draw fresh values
/// (clocks, random sources) cannot pass and should be checked at roots that
/// avoid those paths.
///
/// # Panics
///
/// Panics with a descriptive message on the first violation, if `root`
/// itself reads as `None`, if any read on the walk fails, or if the walk
/// needs more than `options.max_reads` reads.
pub fn check_read_consistency_with<S: Reader + ?Sized>(
    store: &mut S,
    root: &Path,
    options: &ReadConsistency,
) {
    let mut walk = Walk {
        store,
        root,
        options,
        reads: 0,
    };
    let Some(value) = walk.read(root) else {
        panic!("read-consistency root {root} must be readable")
    };
    let mut pending = vec![(root.clone(), value, 0usize)];
    while let Some((at, node, depth)) = pending.pop() {
        if let Some(link) = as_link(&node) {
            walk.resolve(&at, &link);
        }
        if depth >= options.max_depth {
            continue;
        }
        let entries: Vec<(Path, String, &Value)> = match &node {
            Value::Map(map) => map
                .iter()
                .map(|(k, v)| (spelled(&at, k), format!("{k:?}"), v))
                .collect(),
            Value::Array(items) => items
                .iter()
                .enumerate()
                .map(|(i, v)| (at.child(i), i.to_string(), v))
                .collect(),
            _ => {
                let names = walk.children(&at);
                assert!(
                    names.is_empty(),
                    "read({at}) is {node:?}, not a map or array, but read_children({at}) \
                     names {names:?}"
                );
                continue;
            }
        };
        for (child, key, listed) in entries {
            let Some(served) = walk.read(&child) else {
                panic!("read({at}) lists {key}, but read({child}) is None");
            };
            if !served.semantic_eq(listed) {
                let Some(link) = as_link(listed) else {
                    panic!(
                        "read({child}) differs from read({at})[{key}] and the \
                         listed value is not a Reference:\n  listed: {listed:?}\n  \
                         served: {served:?}"
                    );
                };
                if let Some(target) = walk.resolve(&at, &link) {
                    assert!(
                        target.semantic_eq(&served),
                        "read({at})[{key}] links to `{}`, but read({child}) and \
                         read({}) disagree:\n  child:  {served:?}\n  target: {target:?}",
                        link.path,
                        link.path
                    );
                }
            }
            pending.push((child, served, depth + 1));
        }
        for name in walk.children(&at) {
            let Ok(component) = PathComponent::try_new(name.as_str()) else {
                panic!("read_children({at}) names `{name}`, which is not a single path component");
            };
            let child = at.child(component);
            assert!(
                walk.read(&child).is_some(),
                "read_children({at}) names `{name}`, but read({child}) is None"
            );
        }
    }
}

/// The state of one [`check_read_consistency_with`] walk.
struct Walk<'a, S: ?Sized> {
    store: &'a mut S,
    root: &'a Path,
    options: &'a ReadConsistency,
    reads: usize,
}

impl<S: Reader + ?Sized> Walk<'_, S> {
    fn charge(&mut self, at: &Path) {
        self.reads += 1;
        assert!(
            self.reads <= self.options.max_reads,
            "read-consistency walk exceeded its budget of {} reads at {at}; \
             raise max_reads or lower max_depth",
            self.options.max_reads
        );
    }

    fn read(&mut self, at: &Path) -> Option<Value> {
        self.charge(at);
        read_value(self.store, at)
    }

    fn children(&mut self, at: &Path) -> Vec<String> {
        self.charge(at);
        self.store
            .read_children(at)
            .unwrap_or_else(|e| panic!("read_children({at}) failed: {e}"))
            .unwrap_or_else(|| panic!("read_children({at}) is None for a readable path"))
    }

    /// Read a link's target, which must be present. `None` when the target
    /// lies outside the root and the options leave it unresolved.
    fn resolve(&mut self, at: &Path, link: &Reference) -> Option<Value> {
        let relative = Path::parse(&link.path).unwrap_or_else(|e| {
            panic!(
                "reference under {at} has an invalid path `{}`: {e}",
                link.path
            )
        });
        let target = self.options.link_base.join(&relative);
        if !self.options.resolve_outside_root && !target.has_prefix(self.root) {
            return None;
        }
        let value = self.read(&target);
        assert!(
            value.is_some(),
            "dangling reference under {at}: `{}` (at {target}) reads None",
            link.path
        );
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MemoryStore, Writer};

    #[test]
    fn memory_store_is_conformant() {
        check_conventions(&mut MemoryStore::new());
    }

    fn map(entries: &[(&str, Value)]) -> Value {
        Value::Map(
            entries
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn memory_store_is_read_consistent() {
        let mut store = MemoryStore::new();
        store
            .write(
                &path!("tree"),
                Record::parsed(map(&[
                    ("plain", Value::from(1i64)),
                    ("my-key", Value::from("needs encoding")),
                    ("", Value::from("empty")),
                    ("_N_x", Value::from("looks encoded")),
                    ("a/b", map(&[("c-d", Value::from(2i64))])),
                    (
                        "list",
                        Value::Array(vec![Value::from("a"), map(&[("x", Value::Null)])]),
                    ),
                    (
                        "link",
                        Reference::with_type("tree/plain", "integer").to_value(),
                    ),
                    ("nan", Value::Float(f64::NAN)),
                    // Data with a `path` field is not a link; it need not resolve.
                    (
                        "example",
                        map(&[
                            ("path", Value::from("/nowhere")),
                            ("note", Value::from("x")),
                        ]),
                    ),
                ])),
            )
            .unwrap();
        check_read_consistency(&mut store, &path!(""), 8);
        check_read_consistency(&mut store, &path!("tree/list"), 1);
    }

    /// A read-only store serving a fixed tree, with deliberate violations
    /// layered on top.
    struct Lens {
        tree: Value,
        /// Paths whose reads are overridden (`None` hides them).
        overrides: Vec<(Path, Option<Value>)>,
        /// Extra names `read_children` reports at the root.
        extra_children: Vec<String>,
    }

    impl Lens {
        fn new(tree: Value) -> Self {
            Self {
                tree,
                overrides: Vec::new(),
                extra_children: Vec::new(),
            }
        }
        fn with(mut self, at: Path, value: Option<Value>) -> Self {
            self.overrides.push((at, value));
            self
        }
    }

    impl Reader for Lens {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            if let Some((_, value)) = self.overrides.iter().find(|(at, _)| at == from) {
                return Ok(value.clone().map(Record::parsed));
            }
            Ok(self.tree.get(from).cloned().map(Record::parsed))
        }
        fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
            let Some(record) = self.read(from)? else {
                return Ok(None);
            };
            let mut names = crate::children::names_of_value(record.as_value().unwrap());
            if from.is_empty() {
                names.extend(self.extra_children.iter().cloned());
            }
            Ok(Some(names))
        }
    }

    fn tree() -> Value {
        map(&[
            ("title", Value::from("t")),
            ("items", Value::Array(vec![Value::from(1i64)])),
            ("detail", Reference::new("detail").to_value()),
        ])
    }

    #[test]
    fn lens_with_abbreviating_references_passes() {
        // `detail` is listed as a link to itself and served in full.
        let full = map(&[("a", Value::from(1i64))]);
        let mut lens = Lens::new(tree())
            .with(path!("detail"), Some(full))
            .with(path!("detail/a"), Some(Value::from(1i64)));
        check_read_consistency(&mut lens, &path!(""), 4);
    }

    #[test]
    #[should_panic(expected = "read(a) and read(elsewhere) disagree")]
    fn abbreviation_that_disagrees_with_its_target_fails() {
        let tree = map(&[
            ("a", Reference::new("elsewhere").to_value()),
            ("elsewhere", Value::from(1i64)),
        ]);
        let mut lens = Lens::new(tree).with(path!("a"), Some(Value::from(2i64)));
        check_read_consistency(&mut lens, &path!(""), 4);
    }

    #[test]
    fn targets_outside_the_root_are_not_read_by_default() {
        // `sub/gone` links outside `sub` to a missing path.
        let tree = map(&[(
            "sub",
            map(&[("gone", Reference::new("missing").to_value())]),
        )]);
        check_read_consistency(&mut Lens::new(tree), &path!("sub"), 4);
    }

    #[test]
    #[should_panic(expected = "dangling reference under sub")]
    fn targets_outside_the_root_are_read_on_request() {
        let tree = map(&[(
            "sub",
            map(&[("gone", Reference::new("missing").to_value())]),
        )]);
        check_read_consistency_with(
            &mut Lens::new(tree),
            &path!("sub"),
            &ReadConsistency::new(4).with_resolve_outside_root(true),
        );
    }

    /// A store mounted at `mnt` whose links are relative to its own root.
    fn mounted(link_to: &str) -> Lens {
        let tree = map(&[(
            "mnt",
            map(&[
                ("a", Reference::new(link_to).to_value()),
                ("b", Value::from(1i64)),
            ]),
        )]);
        Lens::new(tree).with(path!("mnt/a"), Some(Value::from(1i64)))
    }

    #[test]
    fn links_resolve_against_the_link_base() {
        let options = ReadConsistency::new(4).with_link_base(path!("mnt"));
        check_read_consistency_with(&mut mounted("b"), &path!("mnt"), &options);
    }

    #[test]
    #[should_panic(expected = "(at mnt/missing) reads None")]
    fn a_dangling_link_under_a_link_base_fails() {
        let options = ReadConsistency::new(4).with_link_base(path!("mnt"));
        check_read_consistency_with(&mut mounted("missing"), &path!("mnt"), &options);
    }

    #[test]
    #[should_panic(expected = "exceeded its budget of 3 reads")]
    fn read_budget_is_enforced() {
        check_read_consistency_with(
            &mut Lens::new(tree()),
            &path!(""),
            &ReadConsistency::new(4).with_max_reads(3),
        );
    }

    #[test]
    #[should_panic(expected = "names `a/b`, which is not a single path component")]
    fn multi_segment_child_name_fails() {
        let mut lens = Lens::new(tree());
        lens.extra_children.push("a/b".into());
        check_read_consistency(&mut lens, &path!(""), 4);
    }

    #[test]
    #[should_panic(expected = "lists \"title\", but read(title) is None")]
    fn listed_key_that_reads_none_fails() {
        check_read_consistency(
            &mut Lens::new(tree()).with(path!("title"), None),
            &path!(""),
            4,
        );
    }

    #[test]
    #[should_panic(expected = "[\"title\"] and the listed value is not a Reference")]
    fn listed_key_that_reads_differently_fails() {
        let mut lens = Lens::new(tree()).with(path!("title"), Some(Value::from("other")));
        check_read_consistency(&mut lens, &path!(""), 4);
    }

    #[test]
    #[should_panic(expected = "lists 0, but read(items/0) is None")]
    fn array_index_that_reads_none_fails() {
        let mut lens = Lens::new(tree()).with(path!("items/0"), None);
        check_read_consistency(&mut lens, &path!(""), 4);
    }

    #[test]
    #[should_panic(expected = "dangling reference under")]
    fn dangling_reference_fails() {
        let tree = map(&[("gone", Reference::new("missing").to_value())]);
        check_read_consistency(&mut Lens::new(tree), &path!(""), 4);
    }

    #[test]
    #[should_panic(expected = "names `ghost`, but read(ghost) is None")]
    fn unreadable_child_name_fails() {
        let mut lens = Lens::new(tree());
        lens.extra_children.push("ghost".into());
        check_read_consistency(&mut lens, &path!(""), 4);
    }

    #[test]
    #[should_panic(expected = "not a map or array, but read_children() names")]
    fn a_scalar_with_children_fails() {
        let mut lens = Lens::new(Value::from("scalar"));
        lens.extra_children.push("ghost".into());
        check_read_consistency(&mut lens, &path!(""), 4);
    }

    #[test]
    #[should_panic(expected = "deleting an inner array element must be a Conflict")]
    fn shifting_array_deletes_fail_the_array_check() {
        /// Deletes array elements by shifting, the way `Vec::remove` does.
        struct Shifting(MemoryStore);
        impl Reader for Shifting {
            fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
                self.0.read(from)
            }
        }
        impl crate::Writer for Shifting {
            fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
                let n = to.len().saturating_sub(1);
                let index = to.iter().last().and_then(PathComponent::index_of);
                if let (Some(Value::Null), Some(i)) = (data.as_value(), index) {
                    let parent = to.slice(0, n);
                    if let Some(Value::Array(mut items)) = read_value(&mut self.0, &parent) {
                        items.remove(i);
                        return self.0.write(&parent, Record::parsed(Value::Array(items)));
                    }
                }
                self.0.write(to, data)
            }
        }
        check_array_elements(&mut Shifting(MemoryStore::new()));
    }

    #[test]
    #[should_panic(expected = "must be readable")]
    fn unreadable_root_fails() {
        check_read_consistency(&mut Lens::new(tree()), &path!("nowhere"), 4);
    }

    #[test]
    fn depth_bounds_the_walk() {
        // The violation sits two levels down; a depth-1 walk stops above it.
        let tree = map(&[("a", map(&[("b", map(&[("c", Value::from(1i64))]))]))]);
        let mut lens = Lens::new(tree).with(path!("a/b/c"), None);
        check_read_consistency(&mut lens, &path!(""), 1);
    }

    #[test]
    fn raw_serving_store_passes_raw_check() {
        use crate::test_support::RawMapStore;
        use crate::{Path, Reader};

        /// A raw-holding store that honours the children contract by
        /// overriding `read_children`.
        struct RawListing(RawMapStore);
        impl Reader for RawListing {
            fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
                self.0.read(from)
            }
            fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
                Ok(self.0.read(from)?.map(|_| Vec::new()))
            }
        }
        impl crate::Writer for RawListing {
            fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
                self.0.write(to, data)
            }
        }
        check_raw_record_write(&mut RawListing(RawMapStore::new()));
    }

    #[test]
    #[should_panic(expected = "must enumerate their children")]
    fn raw_store_without_children_override_fails_raw_check() {
        use crate::test_support::RawMapStore;
        check_raw_record_write(&mut RawMapStore::new());
    }
}
