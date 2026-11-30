//! Composable store wrappers: capability restriction, layering, sharing,
//! path confinement, and redaction.

use std::sync::{Arc, Mutex};

use crate::{Error, Path, PathPattern, Reader, Record, Store, Value, Writer};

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

/// A layered store: reads try the primary first, then fall back to the
/// secondary; writes always go to the primary.
///
/// Where both layers hold a map at `p`, `read(p)` merges them: the
/// fallback's map (less what writes have hidden) overlaid key by key by the
/// primary's, recursively wherever both hold a map at a key, so a deep write
/// such as `cfg/font` leaves the fallback's other `cfg` children listed.
/// `read_children` and `read_children_page` list the same merged names.
/// Anywhere else the primary's value wins whole: a scalar, an array, a
/// link (a `Reference`-shaped map), or a map over a fallback that is not a
/// map (a primary map over a fallback array included). The fallback is read
/// beside a primary hit only when the primary's value is a map (listings
/// probe the fallback's names first); otherwise only on a primary miss.
///
/// # Writes hide the fallback beneath them
///
/// After a successful write at `p` (of any value, `Null` included), the
/// fallback is never consulted at or beneath `p` again: `p`'s subtree is
/// whatever the primary holds. So writing `Null` deletes — a key the
/// fallback also has does not reappear — and writing a map replaces the
/// subtree rather than letting fallback-only children show through. A fallback
/// read of a parent leaves hidden descendants out of the listing. Because
/// every write hides its path, `Cascade` is for stores that follow the store
/// conventions, not action stores whose writes mean something else (an HTTP
/// broker's request write).
///
/// The array rule holds for the array the cascade *shows*: a `Null` write to
/// an element of it other than the last is `Conflict`; deleting the last
/// hides that element and every later index of the fallback's array.
/// Writing a *value* at an index of an array only the fallback has goes to
/// the primary like any write: the primary then holds a map with that
/// numeric key, and since a primary map over a fallback array wins whole,
/// that map replaces the fallback's array in reads (rewrite the whole array
/// to edit it in place).
///
/// The fallback is assumed **immutable** for the cascade's lifetime (the
/// defaults it layers over). Tombstones are recorded only where the fallback
/// has data at write time, so a path that gains data in a live fallback
/// later may show through where an earlier write meant to hide it.
///
/// The hidden set ("tombstones") lives in memory for the `Cascade`'s lifetime
/// (shared by its detached operations) and is not persisted. It is a trie, so
/// every check costs the path's depth; a write records a tombstone only when
/// the fallback has something at or beneath the path and no tombstone above
/// already hides it, and a new tombstone absorbs the ones beneath it, so the
/// set never holds more entries than the fallback has distinct nodes that
/// writes hid. Detached writes cannot probe the fallback before they start:
/// once the primary write succeeds they read the fallback at the written
/// path (a whole read, since detached stores have no names-only verb) and
/// record a tombstone for exactly that path if it has something, without
/// the array `Conflict` check (a detached `Null` at an inner fallback array
/// element truncates the listed array there; later elements stay readable at
/// their own paths but are not listed).
///
/// With the `async` feature, detached reads and writes require a
/// `DetachedShared` fallback: `Cascade::new(primary, DetachedShared::new(fallback))`.
/// This retains access to the same fallback until a primary miss (or a
/// primary map to merge, or a finished write), without starting it
/// speculatively.
/// Errors from the primary propagate without consulting the fallback.
///
/// This is layering (like an overlay filesystem), distinct from
/// `OverlayStore`, which *routes* by path prefix. Typical use: runtime
/// overrides cascading over immutable defaults.
pub struct Cascade<A, B> {
    primary: A,
    fallback: B,
    hidden: Tombstones,
}

/// What a [`Cascade`] hides of its fallback at one node.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Hidden {
    /// The node and everything beneath it.
    all: bool,
    /// The node is an array whose elements from this index on are hidden
    /// (its last elements were deleted).
    from_index: Option<usize>,
}

/// One hidden part of a fallback subtree, relative to the read path.
enum Hide {
    /// A node (never the read path itself).
    Node(Path),
    /// The elements of the array at the path from this index on.
    From(Path, usize),
}

/// The parts of a [`Cascade`]'s fallback it no longer reads, in a trie so
/// every check costs the path's depth. A tombstone subsumes the ones beneath
/// it, and is recorded only where the fallback has something to hide.
#[derive(Clone, Default)]
struct Tombstones(Arc<Mutex<crate::PathTrie<Hidden>>>);

impl Tombstones {
    fn lock(&self) -> std::sync::MutexGuard<'_, crate::PathTrie<Hidden>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Hide the fallback at and beneath `path`.
    fn hide(&self, path: &Path) {
        if self.covers(path) {
            return;
        }
        let mut trie = self.lock();
        trie.remove_subtree(path);
        trie.insert(
            path,
            Hidden {
                all: true,
                from_index: None,
            },
        );
    }

    /// Hide the elements of the array at `array` from `index` on.
    fn hide_from(&self, array: &Path, index: usize) {
        if self.covers(&array.child(index)) {
            return;
        }
        let mut trie = self.lock();
        let from = match trie.get_mut(array) {
            Some(hidden) => {
                let from = hidden.from_index.map_or(index, |n| n.min(index));
                hidden.from_index = Some(from);
                from
            }
            None => {
                trie.insert(
                    array,
                    Hidden {
                        all: false,
                        from_index: Some(index),
                    },
                );
                index
            }
        };
        // Tombstones on the elements it now hides are redundant.
        let covered: Vec<usize> = trie
            .get_subtrie(array)
            .into_iter()
            .flat_map(|node| node.children())
            .filter_map(|(name, _)| crate::PathComponent::index_of(name))
            .filter(|&i| i >= from)
            .collect();
        for i in covered {
            trie.remove_subtree(&array.child(i));
        }
    }

    /// Whether `path` is hidden: at or beneath a hidden node, or at or
    /// beneath a hidden array element.
    fn covers(&self, path: &Path) -> bool {
        let trie = self.lock();
        let mut node = &*trie;
        for k in 0..=path.len() {
            if let Some(hidden) = node.value() {
                if hidden.all {
                    return true;
                }
                let element = (k < path.len())
                    .then(|| crate::PathComponent::index_of(&path[k]))
                    .flatten();
                if let (Some(from), Some(i)) = (hidden.from_index, element) {
                    if i >= from {
                        return true;
                    }
                }
            }
            if k == path.len() {
                break;
            }
            match node.child(&path[k]) {
                Some(child) => node = child,
                None => return false,
            }
        }
        false
    }

    /// The hidden parts at and strictly beneath `path`, relative to it.
    fn below(&self, path: &Path) -> Vec<Hide> {
        let trie = self.lock();
        let Some(node) = trie.get_subtrie(path) else {
            return Vec::new();
        };
        let mut hides = Vec::new();
        for (relative, hidden) in node.iter() {
            if hidden.all && !relative.is_empty() {
                hides.push(Hide::Node(relative.clone()));
            }
            if let Some(from) = hidden.from_index {
                hides.push(Hide::From(relative, from));
            }
        }
        hides
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock().len()
    }
}

/// `record` (a fallback read at some path) with the `hidden` parts removed.
/// A raw record with hidden parts cannot be edited, so it is
/// `UnsupportedFormat`.
fn without_hidden(record: Option<Record>, hidden: &[Hide]) -> Result<Option<Record>, Error> {
    if hidden.is_empty() {
        return Ok(record);
    }
    let Some(record) = record else {
        return Ok(None);
    };
    let mut value = match record {
        Record::Parsed(value) => value,
        raw => return Err(Error::UnsupportedFormat(raw.format())),
    };
    for hide in hidden {
        match hide {
            Hide::Node(path) => {
                let n = path.len() - 1;
                match value.get_mut(&path.slice(0, n)) {
                    Some(Value::Map(map)) => {
                        if let Some(key) = crate::PathComponent::key_of(&path[n]) {
                            map.remove(key.as_ref());
                        }
                    }
                    Some(Value::Array(items)) => {
                        if let Some(index) = crate::PathComponent::index_of(&path[n]) {
                            items.truncate(index);
                        }
                    }
                    _ => {}
                }
            }
            Hide::From(path, from) => {
                if let Some(Value::Array(items)) = value.get_mut(path) {
                    items.truncate(*from);
                }
            }
        }
    }
    Ok(Some(Record::Parsed(value)))
}

type Entries = std::collections::BTreeMap<String, Value>;

/// Whether `map` is a map a [`Cascade`] merges: data, not a link (a map of
/// only a string `path` and optional `type`, read as a whole).
fn mergeable(map: &Entries) -> bool {
    !(matches!(map.get("path"), Some(Value::String(_)))
        && map.keys().all(|k| k == "path" || k == "type"))
}

/// Whether a primary read at a path may merge with the fallback's.
fn merges(record: &Record) -> bool {
    matches!(record, Record::Parsed(Value::Map(map)) if mergeable(map))
}

/// The fallback's entries overlaid by the primary's, key by key; where both
/// hold a mergeable map at a key the two merge the same way, and otherwise
/// the primary's value wins whole.
fn overlay(mut under: Entries, over: Entries) -> Entries {
    for (key, value) in over {
        let merged = match (under.remove(&key), value) {
            (Some(Value::Map(u)), Value::Map(o)) if mergeable(&u) && mergeable(&o) => {
                Value::Map(overlay(u, o))
            }
            (_, value) => value,
        };
        under.insert(key, merged);
    }
    under
}

/// A primary read `over` layered on the (already filtered) fallback read
/// `under` at the same path.
fn layer(under: Option<Record>, over: Record) -> Record {
    match (under, over) {
        (Some(Record::Parsed(Value::Map(u))), Record::Parsed(Value::Map(o)))
            if mergeable(&u) && mergeable(&o) =>
        {
            Record::Parsed(Value::Map(overlay(u, o)))
        }
        (_, over) => over,
    }
}

impl<A, B> Cascade<A, B> {
    /// Layer `primary` over `fallback`.
    pub fn new(primary: A, fallback: B) -> Self {
        Self {
            primary,
            fallback,
            hidden: Tombstones::default(),
        }
    }

    /// Unwrap, returning `(primary, fallback)`. The record of which fallback
    /// paths writes have hidden is dropped.
    pub fn into_inner(self) -> (A, B) {
        (self.primary, self.fallback)
    }
}

impl<A: Reader, B: Reader> Reader for Cascade<A, B> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        if let Some(record) = self.primary.read(from)? {
            if !merges(&record) || self.hidden.covers(from) {
                return Ok(Some(record));
            }
            let hidden = self.hidden.below(from);
            let under = without_hidden(self.fallback.read(from)?, &hidden)?;
            return Ok(Some(layer(under, record)));
        }
        if self.hidden.covers(from) {
            return Ok(None);
        }
        let hidden = self.hidden.below(from);
        without_hidden(self.fallback.read(from)?, &hidden)
    }

    fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
        if let Some(children) = self.primary.read_children(from)? {
            if !self.fallback_shows_beneath(from)? {
                return Ok(Some(children));
            }
            // Both layers have children: project from the merged read.
            return Ok(Some(match self.read(from)? {
                Some(Record::Parsed(value)) => crate::children::names_of_value(&value),
                _ => children,
            }));
        }
        if self.hidden.covers(from) {
            return Ok(None);
        }
        if self.hidden.below(from).is_empty() {
            return self.fallback.read_children(from);
        }
        // Project from the filtered read so the names match the listing.
        match self.read(from)? {
            None => Ok(None),
            Some(record) => match record.as_value() {
                Some(value) => Ok(Some(crate::children::names_of_value(value))),
                None => Err(Error::UnsupportedFormat(record.format())),
            },
        }
    }

    fn read_children_page(
        &mut self,
        from: &Path,
        offset: usize,
        limit: usize,
    ) -> Result<Option<crate::ChildPage>, Error> {
        match self.primary.read_children_page(from, offset, limit)? {
            Some(children) if !self.fallback_shows_beneath(from)? => return Ok(Some(children)),
            Some(_) => {}
            None => {
                if self.hidden.covers(from) {
                    return Ok(None);
                }
                if self.hidden.below(from).is_empty() {
                    return self.fallback.read_children_page(from, offset, limit);
                }
            }
        }
        crate::children::check_page_limit(limit)?;
        self.read_children(from)?
            .map(|names| crate::children::page_names(names, offset, limit))
            .transpose()
    }
}

impl<A, B: Reader> Cascade<A, B> {
    /// Whether the fallback has children at `from` that are not hidden
    /// wholesale, so a primary listing there may need merging.
    fn fallback_shows_beneath(&mut self, from: &Path) -> Result<bool, Error> {
        if self.hidden.covers(from) {
            return Ok(false);
        }
        Ok(matches!(self.fallback.read_children(from)?, Some(names) if !names.is_empty()))
    }
}

impl<A: Store, B: Reader> Cascade<A, B> {
    /// What a write at `to` must hide of the fallback once it succeeds,
    /// checking the array rule against the array the cascade shows: a `Null`
    /// write to an element other than the last is `Conflict`.
    fn hiding_for(&mut self, to: &Path, data: &Record) -> Result<Option<Hiding>, Error> {
        let mut hiding = Hiding::Node;
        if let (Some(Value::Null), Some((last, parent))) = (
            data.as_value(),
            to.len().checked_sub(1).map(|n| (&to[n], to.slice(0, n))),
        ) {
            if let Some(index) = crate::PathComponent::index_of(last) {
                if let Some(Value::Array(items)) =
                    self.read(&parent)?.and_then(|r| r.as_value().cloned())
                {
                    if index + 1 < items.len() {
                        return Err(Error::conflict(format!(
                            "cannot delete element {index} of an array of {}: later \
                             elements would change address; write the whole array \
                             without it instead",
                            items.len()
                        )));
                    }
                    if index < items.len() {
                        hiding = Hiding::From(parent, index);
                    }
                }
            }
        }
        if self.hidden.covers(to) {
            return Ok(None);
        }
        // Only hide what the fallback has; a fallback that cannot say is
        // assumed to have something.
        if matches!(self.fallback.read_children(to), Ok(None)) {
            return Ok(None);
        }
        Ok(Some(hiding))
    }
}

/// How a successful write hides the fallback.
enum Hiding {
    /// The written path and everything beneath it.
    Node,
    /// The array's elements from the index on (the last was deleted).
    From(Path, usize),
}

impl<A: Store, B: Reader> Writer for Cascade<A, B> {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        let hiding = self.hiding_for(to, &data)?;
        let written = self.primary.write(to, data)?;
        match hiding {
            Some(Hiding::Node) => self.hidden.hide(to),
            Some(Hiding::From(array, index)) => self.hidden.hide_from(&array, index),
            None => {}
        }
        Ok(written)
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
    fn cascade_layers_reads_and_writes_to_primary() {
        let mut fallback = MapStore::new();
        fallback
            .write(&path!("base"), Record::parsed(Value::from("default")))
            .unwrap();
        fallback
            .write(&path!("both"), Record::parsed(Value::from("under")))
            .unwrap();

        let mut primary = MapStore::new();
        primary
            .write(&path!("both"), Record::parsed(Value::from("over")))
            .unwrap();

        let mut cascade = Cascade::new(primary, fallback);

        // Fallback shows through where primary has nothing
        assert_eq!(
            cascade.read(&path!("base")).unwrap().unwrap().as_value(),
            Some(&Value::from("default"))
        );
        // Primary wins where both exist
        assert_eq!(
            cascade.read(&path!("both")).unwrap().unwrap().as_value(),
            Some(&Value::from("over"))
        );
        // Missing everywhere
        assert!(cascade.read(&path!("missing")).unwrap().is_none());

        // Writes land in primary only
        cascade
            .write(&path!("new"), Record::parsed(Value::from("x")))
            .unwrap();
        let (mut primary, mut fallback) = cascade.into_inner();
        assert!(primary.read(&path!("new")).unwrap().is_some());
        assert!(fallback.read(&path!("new")).unwrap().is_none());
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

    fn layered() -> Cascade<MapStore, MapStore> {
        let mut fallback = MapStore::new();
        for (p, v) in [
            ("k", "fallback k"),
            ("cfg/theme", "dark"),
            ("cfg/font", "mono"),
            ("conformance_del/accounts/personal/from_fallback", "stale"),
            ("conformance_replace/cfg/from_fallback", "stale"),
            // Merges into the conventions' own deep writes.
            ("conformance_tree/users/carol", "from fallback"),
        ] {
            fallback
                .write(&Path::parse(p).unwrap(), Record::parsed(Value::from(v)))
                .unwrap();
        }
        Cascade::new(MapStore::new(), fallback)
    }

    #[test]
    fn cascade_null_write_deletes_instead_of_revealing_the_fallback() {
        let mut cascade = layered();
        cascade
            .write(&path!("k"), Record::parsed(Value::from("primary k")))
            .unwrap();
        cascade
            .write(&path!("k"), Record::parsed(Value::Null))
            .unwrap();
        assert_eq!(value_of(&mut cascade, &path!("k")), None);
        // Deleting a key only the fallback has hides it too.
        cascade
            .write(&path!("cfg/font"), Record::parsed(Value::Null))
            .unwrap();
        assert_eq!(value_of(&mut cascade, &path!("cfg/font")), None);
        // ...and a fallback-served parent no longer lists it.
        assert_eq!(
            value_of(&mut cascade, &path!("cfg")),
            Some(Value::Map(
                [("theme".to_string(), Value::from("dark"))].into()
            ))
        );
        assert_eq!(
            cascade.read_children(&path!("cfg")).unwrap(),
            Some(vec!["theme".to_string()])
        );
        assert_eq!(
            cascade
                .read_children_page(&path!("cfg"), 0, 1)
                .unwrap()
                .unwrap()
                .names,
            vec!["theme".to_string()]
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!("cfg"), 4);
        // A later write shows again, from the primary.
        cascade
            .write(&path!("cfg/font"), Record::parsed(Value::from("serif")))
            .unwrap();
        assert_eq!(
            value_of(&mut cascade, &path!("cfg/font")),
            Some(Value::from("serif"))
        );
        // Writing a map replaces the subtree: no fallback child shows through.
        cascade
            .write(&path!("cfg"), Record::parsed(Value::map()))
            .unwrap();
        cascade
            .write(&path!("cfg"), Record::parsed(Value::Null))
            .unwrap();
        assert_eq!(value_of(&mut cascade, &path!("cfg/theme")), None);
        assert_eq!(cascade.read_children(&path!("cfg")).unwrap(), None);
    }

    #[test]
    fn cascade_hidden_array_elements_truncate_the_fallback_listing() {
        let mut fallback = MapStore::new();
        fallback
            .write(
                &path!("items"),
                Record::parsed(Value::from(vec!["a", "b", "c"])),
            )
            .unwrap();
        let mut cascade = Cascade::new(MapStore::new(), fallback);
        // Deleting the fallback's last elements (the primary has no `items`)
        // hides them and every later index, so no index shifts.
        for last in ["items/2", "items/1"] {
            cascade
                .write(&Path::parse(last).unwrap(), Record::parsed(Value::Null))
                .unwrap();
        }
        assert_eq!(
            value_of(&mut cascade, &path!("items")),
            Some(Value::from(vec!["a"]))
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!("items"), 2);
    }

    #[test]
    fn cascade_passes_the_conventions_over_a_populated_fallback() {
        crate::conformance::check_conventions(&mut layered());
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

    #[test]
    fn cascade_inner_fallback_array_delete_follows_the_array_rule() {
        let fallback = || mem(&[("items", Value::from(vec!["a", "b", "c"]))]);
        let mut cascade = Cascade::new(MapStore::new(), fallback());
        for inner in ["items/0", "items/1"] {
            let result = cascade.write(&Path::parse(inner).unwrap(), Record::parsed(Value::Null));
            assert!(
                matches!(result, Err(Error::Conflict { .. })),
                "{inner}: {result:?}"
            );
        }
        assert_eq!(
            value_of(&mut cascade, &path!("items")),
            Some(Value::from(vec!["a", "b", "c"]))
        );
        // Deleting from the end works, and deleted elements stay deleted.
        cascade
            .write(&path!("items/2"), Record::parsed(Value::Null))
            .unwrap();
        cascade
            .write(&path!("items/1"), Record::parsed(Value::Null))
            .unwrap();
        assert_eq!(
            value_of(&mut cascade, &path!("items")),
            Some(Value::from(vec!["a"]))
        );
        assert_eq!(value_of(&mut cascade, &path!("items/1")), None);
        assert_eq!(value_of(&mut cascade, &path!("items/2")), None);
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 4);
        // The conventions hold over a fallback with an array of its own.
        crate::conformance::check_conventions(&mut Cascade::new(
            MapStore::new(),
            mem(&[(
                "conformance_array/items",
                Value::from(vec!["x", "y", "z", "w"]),
            )]),
        ));
    }

    #[test]
    fn cascade_write_delete_rewrite_deep_and_map_replace() {
        let fallback = mem(&[
            ("cfg/theme", Value::from("dark")),
            ("cfg/font", Value::from("mono")),
            ("cfg/deep/x", Value::from(1i64)),
        ]);
        let mut cascade = Cascade::new(MapStore::new(), fallback);
        let write = |c: &mut Cascade<MapStore, MapStore>, p: &str, v: Value| {
            c.write(&Path::parse(p).unwrap(), Record::parsed(v))
                .unwrap();
        };
        write(&mut cascade, "cfg/font", Value::from("serif"));
        write(&mut cascade, "cfg/font", Value::Null);
        assert_eq!(value_of(&mut cascade, &path!("cfg/font")), None);
        write(&mut cascade, "cfg/font", Value::from("sans"));
        assert_eq!(
            value_of(&mut cascade, &path!("cfg/font")),
            Some(Value::from("sans"))
        );
        write(&mut cascade, "cfg", Value::Null);
        write(&mut cascade, "cfg/deep/y", Value::from(2i64));
        assert_eq!(value_of(&mut cascade, &path!("cfg/deep/x")), None);
        assert_eq!(value_of(&mut cascade, &path!("cfg/theme")), None);
        write(&mut cascade, "cfg", Value::map());
        assert_eq!(value_of(&mut cascade, &path!("cfg/deep")), None);
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
        // `cfg` absorbed the narrower tombstone at `cfg/font`.
        assert_eq!(cascade.hidden.len(), 1);
    }

    #[test]
    fn cascade_tombstones_are_recorded_only_where_the_fallback_has_data() {
        // An empty fallback: nothing to hide, however many writes.
        let mut cascade = Cascade::new(MapStore::new(), MapStore::new());
        for i in 0..20_000usize {
            cascade
                .write(&path!("log").child(i), Record::parsed(Value::from(1i64)))
                .unwrap();
        }
        assert_eq!(cascade.hidden.len(), 0);
        // A populated fallback: one tombstone per hidden fallback node, and
        // writes beneath a hidden node add none.
        let mut cascade = Cascade::new(
            MapStore::new(),
            mem(&[("a/x", Value::from(1i64)), ("b", Value::from(2i64))]),
        );
        cascade
            .write(&path!("a"), Record::parsed(Value::map()))
            .unwrap();
        for i in 0..1_000usize {
            cascade
                .write(&path!("a").child(i), Record::parsed(Value::from(1i64)))
                .unwrap();
            cascade
                .write(&path!("c").child(i), Record::parsed(Value::from(1i64)))
                .unwrap();
        }
        assert_eq!(cascade.hidden.len(), 1);
        cascade
            .write(&path!("b"), Record::parsed(Value::Null))
            .unwrap();
        assert_eq!(cascade.hidden.len(), 2);
        assert_eq!(value_of(&mut cascade, &path!("b")), None);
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

    /// A detached cascade over in-memory layers, read synchronously through
    /// its detached reads (whose futures are ready at once).
    #[cfg(feature = "async")]
    struct Now<S>(S);

    #[cfg(feature = "async")]
    impl<S: crate::DetachedReader + Sync> Reader for Now<S> {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            let mut operation = self.0.read_detached(from);
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            match operation.as_mut().poll(&mut cx) {
                std::task::Poll::Ready(result) => result,
                std::task::Poll::Pending => panic!("in-memory read parked"),
            }
        }
    }

    #[cfg(feature = "async")]
    type DetachedCascade = Cascade<Shared<MapStore>, crate::DetachedShared<Shared<MapStore>>>;

    #[cfg(feature = "async")]
    fn detached_over(fallback: MapStore) -> Now<DetachedCascade> {
        Now(Cascade::new(
            Shared::new(MapStore::new()),
            crate::DetachedShared::new(Shared::new(fallback)),
        ))
    }

    #[cfg(feature = "async")]
    #[tokio::test]
    async fn cascade_detached_null_on_a_numeric_map_key_hides_only_that_key() {
        use crate::DetachedWriter;
        let fallback = mem(&[
            ("log/3", Value::from("three")),
            ("log/4", Value::from("four")),
            ("log/10", Value::from("ten")),
        ]);
        let mut cascade = detached_over(fallback);
        cascade
            .0
            .write_detached(&path!("log/3"), Record::parsed(Value::Null))
            .await
            .unwrap();
        assert_eq!(value_of(&mut cascade, &path!("log/3")), None);
        assert_eq!(
            value_of(&mut cascade, &path!("log/4")),
            Some(Value::from("four"))
        );
        assert_eq!(
            cascade.read_children(&path!("log")).unwrap(),
            Some(vec!["10".to_string(), "4".to_string()])
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
    }

    #[cfg(feature = "async")]
    #[tokio::test]
    async fn cascade_detached_array_delete_lists_consistently() {
        use crate::DetachedWriter;
        let fallback = mem(&[("items", Value::from(vec!["a", "b", "c"]))]);
        let mut cascade = detached_over(fallback);
        cascade
            .0
            .write_detached(&path!("items/0"), Record::parsed(Value::Null))
            .await
            .unwrap();
        // The listed array is cut at the hidden element.
        assert_eq!(
            value_of(&mut cascade, &path!("items")),
            Some(Value::Array(vec![]))
        );
        assert_eq!(
            cascade.read_children(&path!("items")).unwrap(),
            Some(vec![])
        );
        assert_eq!(
            cascade
                .read_children_page(&path!("items"), 0, 10)
                .unwrap()
                .map(|page| page.names),
            Some(vec![])
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 4);
    }

    #[cfg(feature = "async")]
    #[tokio::test]
    async fn cascade_detached_reads_merge_and_writes_compact_their_tombstones() {
        use crate::DetachedWriter;
        let write = |c: &mut Now<DetachedCascade>, p: &Path, v: Value| {
            c.0.write_detached(p, Record::parsed(v))
        };
        // Nothing in the fallback: no tombstone, however many writes.
        let mut cascade = detached_over(MapStore::new());
        for i in 0..20_000usize {
            write(&mut cascade, &path!("log").child(i), Value::from(1i64))
                .await
                .unwrap();
        }
        assert_eq!(cascade.0.hidden.len(), 0);
        // One tombstone per hidden fallback node; an ancestor absorbs them,
        // and writes beneath it add none.
        let mut cascade = detached_over(mem(&[
            ("cfg/theme", Value::from("dark")),
            ("cfg/font", Value::from("mono")),
            (
                "b",
                Value::from((0..100i64).map(Value::from).collect::<Vec<_>>()),
            ),
        ]));
        write(&mut cascade, &path!("cfg/font"), Value::from("serif"))
            .await
            .unwrap();
        write(&mut cascade, &path!("cfg/size"), Value::from(12i64))
            .await
            .unwrap();
        assert_eq!(cascade.0.hidden.len(), 1);
        assert_eq!(
            value_of(&mut cascade, &path!("cfg")),
            Some(Value::Map(
                [
                    ("font".to_string(), Value::from("serif")),
                    ("size".to_string(), Value::from(12i64)),
                    ("theme".to_string(), Value::from("dark")),
                ]
                .into()
            ))
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 4);
        for i in 0..100usize {
            write(&mut cascade, &path!("b").child(i), Value::from(0i64))
                .await
                .unwrap();
        }
        assert_eq!(cascade.0.hidden.len(), 101);
        write(&mut cascade, &path!("b"), Value::map())
            .await
            .unwrap();
        for i in 0..1_000usize {
            write(&mut cascade, &path!("b").child(i), Value::from(1i64))
                .await
                .unwrap();
        }
        assert_eq!(cascade.0.hidden.len(), 2);
        assert_eq!(
            cascade.read_children(&path!("b")).unwrap().unwrap().len(),
            1_000
        );
    }

    #[test]
    fn cascade_deep_writes_merge_with_the_fallback_map() {
        let fallback = mem(&[
            ("cfg/theme", Value::from("dark")),
            ("cfg/font", Value::from("mono")),
            ("cfg/deep/x", Value::from(1i64)),
            ("cfg/link/a", Value::from(1i64)),
            ("items", Value::from(vec!["a", "b"])),
        ]);
        let mut cascade = Cascade::new(MapStore::new(), fallback);
        let write = |c: &mut Cascade<MapStore, MapStore>, p: &str, v: Value| {
            c.write(&Path::parse(p).unwrap(), Record::parsed(v))
                .unwrap();
        };
        write(&mut cascade, "cfg/font", Value::from("serif"));
        write(&mut cascade, "cfg/deep/y", Value::from(2i64));
        let deep = Value::Map(
            [
                ("x".to_string(), Value::from(1i64)),
                ("y".to_string(), Value::from(2i64)),
            ]
            .into(),
        );
        assert_eq!(
            value_of(&mut cascade, &path!("cfg/deep")),
            Some(deep.clone())
        );
        let cfg = value_of(&mut cascade, &path!("cfg")).unwrap();
        assert_eq!(cfg.get(&path!("theme")), Some(&Value::from("dark")));
        assert_eq!(cfg.get(&path!("font")), Some(&Value::from("serif")));
        assert_eq!(cfg.get(&path!("deep")), Some(&deep));
        let names = ["deep", "font", "link", "theme"].map(String::from).to_vec();
        assert_eq!(cascade.read_children(&path!("cfg")).unwrap(), Some(names));
        assert_eq!(
            cascade
                .read_children_page(&path!("cfg"), 1, 2)
                .unwrap()
                .unwrap()
                .names,
            vec!["font".to_string(), "link".to_string()]
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
        // A link the primary holds is read whole, not merged into.
        write(&mut cascade, "cfg/link/path", Value::from("cfg/theme"));
        assert_eq!(
            value_of(&mut cascade, &path!("cfg/link")),
            Some(Value::Map(
                [("path".to_string(), Value::from("cfg/theme"))].into()
            ))
        );
        assert_eq!(
            cascade.read_children(&path!("cfg/link")).unwrap(),
            Some(vec!["path".to_string()])
        );
        // A primary map over a fallback array still wins whole.
        write(&mut cascade, "items/5", Value::from("z"));
        assert_eq!(
            cascade.read_children(&path!("items")).unwrap(),
            Some(vec!["5".to_string()])
        );
        // A map write still replaces the subtree.
        write(&mut cascade, "cfg", Value::map());
        assert_eq!(cascade.read_children(&path!("cfg")).unwrap(), Some(vec![]));
        assert_eq!(
            cascade
                .read_children_page(&path!("cfg"), 0, 5)
                .unwrap()
                .unwrap()
                .names,
            Vec::<String>::new()
        );
    }

    #[test]
    fn cascade_tombstones_compact_beneath_a_covering_one() {
        let items = (0..3i64)
            .map(|x| Value::Map([("x".to_string(), Value::from(x))].into()))
            .collect::<Vec<_>>();
        let mut cascade = Cascade::new(MapStore::new(), mem(&[("items", Value::Array(items))]));
        let null = || Record::parsed(Value::Null);
        for i in 0..3usize {
            cascade
                .write(&path!("items").child(i).join(&path!("x")), null())
                .unwrap();
        }
        assert_eq!(cascade.hidden.len(), 3);
        // Deleting the last element hides it and absorbs its tombstone.
        cascade.write(&path!("items/2"), null()).unwrap();
        assert_eq!(cascade.hidden.len(), 3);
        cascade.write(&path!("items/1"), null()).unwrap();
        assert_eq!(cascade.hidden.len(), 2);
        // Hiding the array absorbs everything beneath it.
        cascade.write(&path!("items"), null()).unwrap();
        assert_eq!(cascade.hidden.len(), 1);
        assert_eq!(value_of(&mut cascade, &path!("items")), None);
    }

    #[test]
    fn cascade_null_on_a_numeric_map_key_is_a_map_delete() {
        let fallback = mem(&[("m/1", Value::from(1i64)), ("m/2", Value::from(2i64))]);
        let mut cascade = Cascade::new(MapStore::new(), fallback);
        cascade
            .write(&path!("m/1"), Record::parsed(Value::Null))
            .unwrap();
        assert_eq!(value_of(&mut cascade, &path!("m/1")), None);
        assert_eq!(
            value_of(&mut cascade, &path!("m/2")),
            Some(Value::from(2i64))
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
    }

    #[test]
    fn cascade_index_write_over_a_fallback_array_replaces_it_with_a_map() {
        let fallback = mem(&[("items", Value::from(vec!["a", "b", "c"]))]);
        let mut cascade = Cascade::new(MapStore::new(), fallback);
        cascade
            .write(&path!("items/2"), Record::parsed(Value::Null))
            .unwrap();
        cascade
            .write(&path!("items/1"), Record::parsed(Value::Null))
            .unwrap();
        assert_eq!(
            value_of(&mut cascade, &path!("items")),
            Some(Value::from(vec!["a"]))
        );
        // The documented consequence of "the primary wins whole".
        cascade
            .write(&path!("items/1"), Record::parsed(Value::from("z")))
            .unwrap();
        assert_eq!(
            value_of(&mut cascade, &path!("items")),
            Some(Value::Map([("1".to_string(), Value::from("z"))].into()))
        );
        crate::conformance::check_read_consistency(&mut cascade, &path!(""), 6);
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
    // The shared fallback is intentional: after awaiting a primary miss we
    // must still access the SAME fallback, without borrowing the Cascade or
    // speculatively constructing an effectful fallback operation.
    impl<A: DetachedReader, B: DetachedReader + 'static> DetachedReader
        for Cascade<A, DetachedShared<B>>
    {
        fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
            let primary = self.primary.read_detached(from);
            let mut fallback = self.fallback.clone();
            let hidden = self.hidden.clone();
            let path = from.clone();
            Box::pin(async move {
                if let Some(record) = primary.await? {
                    if !merges(&record) || hidden.covers(&path) {
                        return Ok(Some(record));
                    }
                    let below = hidden.below(&path);
                    let under = without_hidden(fallback.read_detached(&path).await?, &below)?;
                    return Ok(Some(layer(under, record)));
                }
                if hidden.covers(&path) {
                    return Ok(None);
                }
                let below = hidden.below(&path);
                without_hidden(fallback.read_detached(&path).await?, &below)
            })
        }
    }
    impl<A: DetachedWriter, B: DetachedReader + 'static> DetachedWriter
        for Cascade<A, DetachedShared<B>>
    {
        fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
            // A detached write cannot consult the fallback before it starts,
            // so once the primary write succeeds it probes the fallback and
            // hides exactly the written path if the fallback has something
            // there (or cannot say). (Reads truncate a fallback array at a
            // hidden element, so its listing never shows a shifted index.)
            let operation = self.primary.write_detached(to, data);
            let mut fallback = self.fallback.clone();
            let hidden = self.hidden.clone();
            let to = to.clone();
            Box::pin(async move {
                let written = operation.await?;
                if !hidden.covers(&to) && !matches!(fallback.read_detached(&to).await, Ok(None)) {
                    hidden.hide(&to);
                }
                Ok(written)
            })
        }
    }
}
#[cfg(feature = "async")]
pub use detached::DetachedShared;
