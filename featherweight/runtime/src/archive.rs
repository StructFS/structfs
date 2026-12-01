//! The management store's archive
//! ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
//! *The page and blob stores*, *Checkpoints are values*, *Retention*).
//!
//! ```text
//! checkpoints/<c>        checkpoint values (or {"pending": true}, {"failed": …})
//! pages/sha256_<hex>     memory pages: 65536 Bytes each, write-once
//! blobs/sha256_<hex>     definitions and artifacts: Bytes, write-once
//! ```
//!
//! Pages and blobs are content-addressed by SHA-256. An item's count is
//! the number of checkpoints that name it, plus one for each capture,
//! import or restore in progress that selected it (a [`Provisional`]
//! guard), so a concurrent release never deletes an item out from under
//! one. An unreferenced item stays until it is deleted (`null`) or the
//! store ends.

// Captures, restores and pending entries arrive with the capture itself;
// until then only the store paths use this module.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use structfs_core_store::{Error, Path, PathComponent, Reference, Value};

/// A memory page: the wasm page size.
pub(crate) const PAGE_SIZE: usize = 65536;

/// The default bound on checkpoints per store (pending and failed entries
/// do not count).
pub(crate) const MAX_CHECKPOINTS: usize = 1024;

/// The default bound on one blob.
pub(crate) const MAX_BLOB_BYTES: u64 = 256 * 1024 * 1024;

/// The default bound on the bytes the pages and blobs hold together.
pub(crate) const DEFAULT_QUOTA: u64 = 16 * 1024 * 1024 * 1024;

/// The two content-addressed collections.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    Page,
    Blob,
}

impl Kind {
    pub(crate) fn collection(self) -> &'static str {
        match self {
            Kind::Page => "pages",
            Kind::Blob => "blobs",
        }
    }

    fn of(collection: &str) -> Option<Kind> {
        match collection {
            "pages" => Some(Kind::Page),
            "blobs" => Some(Kind::Blob),
            _ => None,
        }
    }

    /// The `Reference` to item `name`, relative to the store's root.
    pub(crate) fn link(self, name: &str) -> Value {
        Reference::new(format!("{}/{name}", self.collection())).to_value()
    }
}

/// `sha256_` and the 64 lowercase hex digits of `bytes`' SHA-256.
pub(crate) fn name_of(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut name = String::with_capacity(7 + 64);
    name.push_str("sha256_");
    for byte in digest {
        name.push_str(&format!("{byte:02x}"));
    }
    name
}

/// Whether `name` spells an item name: `sha256_` and 64 lowercase hex digits.
pub(crate) fn is_item_name(name: &str) -> bool {
    name.strip_prefix("sha256_").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// The item a Reference's path names, if it names one.
pub(crate) fn item_of(path: &str) -> Option<(Kind, String)> {
    let (collection, name) = path.split_once('/')?;
    let kind = Kind::of(collection)?;
    is_item_name(name).then(|| (kind, name.to_string()))
}

/// Every item a checkpoint value names (by its References), in order.
pub(crate) fn items_named(value: &Value) -> BTreeSet<(Kind, String)> {
    fn walk(value: &Value, out: &mut BTreeSet<(Kind, String)>) {
        if let Some(link) = Reference::from_value(value) {
            if let Some(item) = item_of(&link.path) {
                out.insert(item);
            }
            return;
        }
        match value {
            Value::Map(map) => map.values().for_each(|v| walk(v, out)),
            Value::Array(items) => items.iter().for_each(|v| walk(v, out)),
            _ => {}
        }
    }
    let mut out = BTreeSet::new();
    walk(value, &mut out);
    out
}

struct Item {
    bytes: Arc<[u8]>,
    /// Checkpoints that name it.
    refs: u64,
    /// Captures, imports and restores in progress that selected it.
    provisional: u64,
}

/// One entry of `checkpoints`.
enum Entry {
    /// A capture requested from inside its instance, not yet run.
    Pending { from: Option<u64> },
    /// It failed; released with `null`.
    Failed { from: Option<u64>, error: String },
    /// A checkpoint value, and the items it names.
    Held {
        from: Option<u64>,
        value: Value,
        items: BTreeSet<(Kind, String)>,
    },
}

impl Entry {
    fn from(&self) -> Option<u64> {
        match self {
            Entry::Pending { from } | Entry::Failed { from, .. } | Entry::Held { from, .. } => {
                *from
            }
        }
    }

    fn value(&self) -> Value {
        match self {
            Entry::Pending { .. } => {
                Value::Map(BTreeMap::from([("pending".to_string(), Value::Bool(true))]))
            }
            Entry::Failed { error, .. } => Value::Map(BTreeMap::from([(
                "failed".to_string(),
                Value::from(error.as_str()),
            )])),
            Entry::Held { value, .. } => value.clone(),
        }
    }
}

struct State {
    pages: BTreeMap<String, Item>,
    blobs: BTreeMap<String, Item>,
    checkpoints: BTreeMap<u64, Entry>,
    /// The next checkpoint id: minted in order, never reused.
    next: u64,
    /// The bytes the pages and blobs hold together.
    stored: u64,
}

impl State {
    fn items(&mut self, kind: Kind) -> &mut BTreeMap<String, Item> {
        match kind {
            Kind::Page => &mut self.pages,
            Kind::Blob => &mut self.blobs,
        }
    }

    fn held(&self) -> usize {
        self.checkpoints
            .values()
            .filter(|entry| matches!(entry, Entry::Held { .. }))
            .count()
    }
}

/// The host's bounds on one archive.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    pub(crate) quota: u64,
    pub(crate) max_blob_bytes: u64,
    pub(crate) max_checkpoints: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            quota: DEFAULT_QUOTA,
            max_blob_bytes: MAX_BLOB_BYTES,
            max_checkpoints: MAX_CHECKPOINTS,
        }
    }
}

/// The checkpoints, pages and blobs of one management store.
pub(crate) struct Archive {
    state: Mutex<State>,
    limits: Mutex<Limits>,
    /// Verification mode (spec 16, *Incremental capture and the trusted
    /// hint*): every capture also hashes every page and checks the hint.
    verify: AtomicBool,
}

/// Provisional references a capture, import or restore holds on the items
/// it selected, released when it is dropped (after its commit made them
/// the checkpoint's, or after it failed).
pub(crate) struct Provisional {
    archive: Arc<Archive>,
    items: Vec<(Kind, String)>,
}

impl Provisional {
    pub(crate) fn new(archive: &Arc<Archive>) -> Self {
        Self {
            archive: archive.clone(),
            items: Vec::new(),
        }
    }

    /// The archive these references are on.
    pub(crate) fn archive(&self) -> &Arc<Archive> {
        &self.archive
    }

    /// How many references it holds.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.items.len()
    }
}

impl Drop for Provisional {
    fn drop(&mut self) {
        let mut state = self.archive.lock();
        for (kind, name) in self.items.drain(..) {
            if let Some(item) = state.items(kind).get_mut(&name) {
                item.provisional = item.provisional.saturating_sub(1);
            }
        }
    }
}

impl Archive {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                pages: BTreeMap::new(),
                blobs: BTreeMap::new(),
                checkpoints: BTreeMap::new(),
                next: 0,
                stored: 0,
            }),
            limits: Mutex::new(Limits::default()),
            verify: AtomicBool::new(false),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn limits(&self) -> Limits {
        *self.limits.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Change the host's bounds.
    pub(crate) fn set_limits(&self, change: impl FnOnce(&mut Limits)) {
        change(&mut self.limits.lock().unwrap_or_else(|e| e.into_inner()));
    }

    /// Turn verification mode on or off.
    pub(crate) fn set_verify(&self, verify: bool) {
        self.verify.store(verify, Ordering::SeqCst);
    }

    /// Whether captures verify the `written_pages` hint.
    pub(crate) fn verifies(&self) -> bool {
        self.verify.load(Ordering::SeqCst)
    }

    // === Items ===

    /// Check `bytes` may be stored as a `kind` item (named `name`, when the
    /// writer named it): its name, by hash.
    fn admit(&self, kind: Kind, bytes: &[u8], name: Option<&str>) -> Result<String, Error> {
        match kind {
            Kind::Page if bytes.len() != PAGE_SIZE => {
                return Err(Error::invalid_argument(format!(
                    "a page is exactly {PAGE_SIZE} bytes, not {}",
                    bytes.len()
                )))
            }
            Kind::Page if bytes.iter().all(|b| *b == 0) => {
                return Err(Error::invalid_argument(
                    "an all-zero page is never stored: a page absent from a memory map is zero",
                ))
            }
            Kind::Blob if bytes.len() as u64 > self.limits().max_blob_bytes => {
                return Err(Error::resource_limit(format!(
                    "a blob is at most {} bytes",
                    self.limits().max_blob_bytes
                )))
            }
            _ => {}
        }
        let hashed = name_of(bytes);
        if let Some(named) = name {
            if named != hashed {
                return Err(Error::invalid_argument(format!(
                    "{}/{named} does not match its bytes, whose name is {hashed}",
                    kind.collection()
                )));
            }
        }
        Ok(hashed)
    }

    /// Store `bytes` (already admitted as `name`); taking a provisional
    /// reference for `guard` when given, under the same lock.
    fn insert(
        &self,
        kind: Kind,
        name: String,
        bytes: &[u8],
        guard: Option<&mut Provisional>,
    ) -> Result<String, Error> {
        let quota = self.limits().quota;
        let mut state = self.lock();
        let len = bytes.len() as u64;
        let present = state.items(kind).contains_key(&name);
        if !present {
            if state.stored.saturating_add(len) > quota {
                return Err(Error::resource_limit(format!(
                    "the archive's quota of {quota} bytes is full"
                )));
            }
            state.stored += len;
            state.items(kind).insert(
                name.clone(),
                Item {
                    bytes: Arc::from(bytes),
                    refs: 0,
                    provisional: 0,
                },
            );
        }
        if let Some(guard) = guard {
            if let Some(item) = state.items(kind).get_mut(&name) {
                item.provisional += 1;
            }
            guard.items.push((kind, name.clone()));
        }
        Ok(name)
    }

    /// `write pages <Bytes>` / `write blobs <Bytes>` (`name`: written to
    /// the item's own path): its name. Something already present changes
    /// nothing.
    pub(crate) fn put(
        &self,
        kind: Kind,
        bytes: &[u8],
        name: Option<&str>,
    ) -> Result<String, Error> {
        let name = self.admit(kind, bytes, name)?;
        self.insert(kind, name, bytes, None)
    }

    /// Store a page or blob a capture selected, with a provisional
    /// reference for it.
    pub(crate) fn put_selected(
        &self,
        kind: Kind,
        bytes: &[u8],
        guard: &mut Provisional,
    ) -> Result<String, Error> {
        let name = self.admit(kind, bytes, None)?;
        self.insert(kind, name, bytes, Some(guard))
    }

    /// Take a provisional reference on an item already present (one a
    /// capture reuses, an import or restore names): `false` when it is
    /// not there.
    pub(crate) fn select(&self, kind: Kind, name: &str, guard: &mut Provisional) -> bool {
        let mut state = self.lock();
        match state.items(kind).get_mut(name) {
            Some(item) => {
                item.provisional += 1;
                guard.items.push((kind, name.to_string()));
                true
            }
            None => false,
        }
    }

    /// Take provisional references on every item `names` lists, or none:
    /// `not_found` naming the first missing one.
    pub(crate) fn select_all(
        &self,
        names: &BTreeSet<(Kind, String)>,
        guard: &mut Provisional,
    ) -> Result<(), Error> {
        let mut state = self.lock();
        if let Some((kind, name)) = names
            .iter()
            .find(|(kind, name)| !state.items(*kind).contains_key(name))
        {
            return Err(Error::not_found(Path::from_components(vec![
                kind.collection().to_string(),
                name.clone(),
            ])));
        }
        for (kind, name) in names {
            if let Some(item) = state.items(*kind).get_mut(name) {
                item.provisional += 1;
            }
            guard.items.push((*kind, name.clone()));
        }
        Ok(())
    }

    /// An item's bytes.
    pub(crate) fn get(&self, kind: Kind, name: &str) -> Option<Arc<[u8]>> {
        self.lock()
            .items(kind)
            .get(name)
            .map(|item| item.bytes.clone())
    }

    /// `write <collection>/<h> null`: delete an unreferenced item
    /// (`conflict` on a referenced one; nothing for an absent one).
    pub(crate) fn delete(&self, kind: Kind, name: &str) -> Result<(), Error> {
        let mut state = self.lock();
        let Some(item) = state.items(kind).get(name) else {
            return Ok(());
        };
        if item.refs > 0 || item.provisional > 0 {
            return Err(Error::conflict(format!(
                "{}/{name} is referenced ({} checkpoint(s), {} capture(s), import(s) or \
                 restore(s) in progress)",
                kind.collection(),
                item.refs,
                item.provisional
            )));
        }
        let len = item.bytes.len() as u64;
        state.items(kind).remove(name);
        state.stored = state.stored.saturating_sub(len);
        Ok(())
    }

    /// An item's checkpoint count and provisional count (tests).
    #[cfg(test)]
    pub(crate) fn counts(&self, kind: Kind, name: &str) -> Option<(u64, u64)> {
        self.lock()
            .items(kind)
            .get(name)
            .map(|item| (item.refs, item.provisional))
    }

    /// Every item name of `kind`, in order.
    pub(crate) fn names(&self, kind: Kind) -> Vec<String> {
        self.lock().items(kind).keys().cloned().collect()
    }

    /// Whether any item of either kind is referenced (by a checkpoint or a
    /// provisional reference).
    pub(crate) fn referenced(&self) -> Vec<(Kind, String)> {
        let state = self.lock();
        let mut out = Vec::new();
        for (kind, items) in [(Kind::Page, &state.pages), (Kind::Blob, &state.blobs)] {
            for (name, item) in items {
                if item.refs > 0 || item.provisional > 0 {
                    out.push((kind, name.clone()));
                }
            }
        }
        out
    }

    // === Checkpoints ===

    /// Refuse a new checkpoint past the bound (`resource_limit`).
    fn bounded(&self, state: &State) -> Result<(), Error> {
        let max = self.limits().max_checkpoints;
        if state.held() >= max {
            return Err(Error::resource_limit(format!(
                "the store holds {max} checkpoints, its bound; release one first"
            )));
        }
        Ok(())
    }

    /// Mint a pending checkpoint id for a capture of instance `from`.
    pub(crate) fn reserve(&self, from: Option<u64>) -> Result<u64, Error> {
        let mut state = self.lock();
        self.bounded(&state)?;
        let id = state.next;
        state.next += 1;
        state.checkpoints.insert(id, Entry::Pending { from });
        Ok(id)
    }

    /// A pending capture produced `value`: it becomes checkpoint `id`, and
    /// every item it names counts it. The capture's provisional references
    /// (`guard`) are released after, so nothing is unreferenced between.
    pub(crate) fn commit(&self, id: u64, value: Value, guard: Provisional) -> Result<(), Error> {
        let items = items_named(&value);
        let mut state = self.lock();
        if let Err(error) = self.bounded(&state) {
            let from = state.checkpoints.get(&id).and_then(Entry::from);
            state.checkpoints.insert(
                id,
                Entry::Failed {
                    from,
                    error: error.to_string(),
                },
            );
            drop(state);
            drop(guard);
            return Err(error);
        }
        if let Some((kind, name)) = items
            .iter()
            .find(|(kind, name)| !state.items(*kind).contains_key(name))
        {
            let missing = Error::not_found(Path::from_components(vec![
                kind.collection().to_string(),
                name.clone(),
            ]));
            let from = state.checkpoints.get(&id).and_then(Entry::from);
            state.checkpoints.insert(
                id,
                Entry::Failed {
                    from,
                    error: missing.to_string(),
                },
            );
            drop(state);
            drop(guard);
            return Err(missing);
        }
        for (kind, name) in &items {
            if let Some(item) = state.items(*kind).get_mut(name) {
                item.refs += 1;
            }
        }
        let from = state.checkpoints.get(&id).and_then(Entry::from);
        state
            .checkpoints
            .insert(id, Entry::Held { from, value, items });
        drop(state);
        drop(guard);
        Ok(())
    }

    /// A pending capture failed with `error`: `checkpoints/<id>` reads
    /// `{"failed": …}` until it is released.
    pub(crate) fn fail(&self, id: u64, error: &Error) {
        let mut state = self.lock();
        let from = state.checkpoints.get(&id).and_then(Entry::from);
        state.checkpoints.insert(
            id,
            Entry::Failed {
                from,
                error: error.to_string(),
            },
        );
    }

    /// Withdraw a pending id nothing will fill (a capture that was never
    /// requested from inside, refused before it ran).
    pub(crate) fn withdraw(&self, id: u64) {
        let mut state = self.lock();
        if matches!(state.checkpoints.get(&id), Some(Entry::Pending { .. })) {
            state.checkpoints.remove(&id);
        }
    }

    /// `write checkpoints <value>`: import a checkpoint value. Every item
    /// it names must be present (`not_found`, naming the first missing
    /// one); a pending or failed entry's shape is `conflict`.
    pub(crate) fn import(&self, value: Value) -> Result<u64, Error> {
        check_checkpoint(&value)?;
        let items = items_named(&value);
        let mut state = self.lock();
        self.bounded(&state)?;
        if let Some((kind, name)) = items
            .iter()
            .find(|(kind, name)| !state.items(*kind).contains_key(name))
        {
            return Err(Error::not_found(Path::from_components(vec![
                kind.collection().to_string(),
                name.clone(),
            ])));
        }
        for (kind, name) in &items {
            if let Some(item) = state.items(*kind).get_mut(name) {
                item.refs += 1;
            }
        }
        let id = state.next;
        state.next += 1;
        state.checkpoints.insert(
            id,
            Entry::Held {
                from: None,
                value,
                items,
            },
        );
        Ok(id)
    }

    /// `write checkpoints/<c> null`: release a checkpoint (or a failed
    /// entry), decrementing every item it names. A pending one is
    /// `conflict`; an absent one changes nothing.
    pub(crate) fn release(&self, id: u64) -> Result<(), Error> {
        let mut state = self.lock();
        match state.checkpoints.get(&id) {
            None => return Ok(()),
            Some(Entry::Pending { .. }) => {
                return Err(Error::conflict(format!(
                    "checkpoint {id} is pending: it becomes a checkpoint or a failure when \
                     its capture runs"
                )))
            }
            Some(_) => {}
        }
        if let Some(Entry::Held { items, .. }) = state.checkpoints.remove(&id) {
            for (kind, name) in items {
                if let Some(item) = state.items(kind).get_mut(&name) {
                    item.refs = item.refs.saturating_sub(1);
                }
            }
        }
        Ok(())
    }

    /// What `checkpoints/<id>` reads as.
    pub(crate) fn checkpoint(&self, id: u64) -> Option<Value> {
        self.lock().checkpoints.get(&id).map(Entry::value)
    }

    /// Checkpoint `id`'s value, for a restore: `not_found` when it is
    /// absent, `conflict` when pending or failed.
    pub(crate) fn checkpoint_value(&self, id: u64) -> Result<Value, Error> {
        match self.lock().checkpoints.get(&id) {
            None => Err(Error::not_found(Path::from_components(vec![
                "checkpoints".to_string(),
                id.to_string(),
            ]))),
            Some(Entry::Pending { .. }) => {
                Err(Error::conflict(format!("checkpoint {id} is pending")))
            }
            Some(Entry::Failed { .. }) => Err(Error::conflict(format!("checkpoint {id} failed"))),
            Some(Entry::Held { value, .. }) => Ok(value.clone()),
        }
    }

    /// Every checkpoint id, in order.
    pub(crate) fn ids(&self) -> Vec<u64> {
        self.lock().checkpoints.keys().copied().collect()
    }

    /// The checkpoints taken from instance `from` and still held (pending
    /// and failed entries included), in order.
    pub(crate) fn taken_from(&self, from: u64) -> Vec<u64> {
        self.lock()
            .checkpoints
            .iter()
            .filter(|(_, entry)| entry.from() == Some(from))
            .map(|(id, _)| *id)
            .collect()
    }

    /// The last checkpoint taken from instance `from` before `before` (the
    /// next one's `parent`), whatever became of it.
    pub(crate) fn parent_of(&self, from: u64, before: u64) -> Option<u64> {
        self.lock()
            .checkpoints
            .range(..before)
            .rev()
            .find(|(_, entry)| entry.from() == Some(from))
            .map(|(id, _)| *id)
    }
}

/// A checkpoint value's shape, as an import checks it: a map whose
/// `definition` is a blob Reference and whose `blocks` is a map. A
/// pending or failed entry's shape is `conflict`.
fn check_checkpoint(value: &Value) -> Result<(), Error> {
    let Value::Map(map) = value else {
        return Err(Error::invalid_argument("a checkpoint is a map"));
    };
    if map.get("pending") == Some(&Value::Bool(true)) {
        return Err(Error::conflict("checkpoint is pending"));
    }
    if map.contains_key("failed") {
        return Err(Error::conflict("checkpoint failed"));
    }
    let definition = map
        .get("definition")
        .and_then(Reference::from_value)
        .and_then(|link| item_of(&link.path));
    if !matches!(definition, Some((Kind::Blob, _))) {
        return Err(Error::invalid_argument(
            "a checkpoint's definition is a Reference to a blob",
        ));
    }
    if !matches!(map.get("blocks"), Some(Value::Map(_))) {
        return Err(Error::invalid_argument("a checkpoint's blocks is a map"));
    }
    Ok(())
}

// === The store paths ===

/// A read beneath `checkpoints`, `pages` or `blobs` (`first` is which),
/// `rest` the path beneath it.
pub(crate) fn read(archive: &Archive, first: &str, rest: &Path) -> Result<Option<Value>, Error> {
    let parts: Vec<&str> = rest.iter().collect();
    if first == "checkpoints" {
        return Ok(match parts.as_slice() {
            [] => Some(Value::Map(
                archive
                    .ids()
                    .into_iter()
                    .map(|id| {
                        (
                            id.to_string(),
                            Reference::new(format!("checkpoints/{id}")).to_value(),
                        )
                    })
                    .collect(),
            )),
            [id, ..] => {
                let Some(id) = PathComponent::id_of(id) else {
                    return Ok(None);
                };
                archive
                    .checkpoint(id)
                    .and_then(|value| value.get(&rest.slice(1, rest.len())).cloned())
            }
        });
    }
    let Some(kind) = Kind::of(first) else {
        return Ok(None);
    };
    Ok(match parts.as_slice() {
        [] => Some(Value::Map(
            archive
                .names(kind)
                .into_iter()
                .map(|name| {
                    let link = kind.link(&name);
                    (name, link)
                })
                .collect(),
        )),
        [name] => archive
            .get(kind, name)
            .map(|bytes| Value::Bytes(bytes.to_vec())),
        _ => None,
    })
}

/// A write beneath `checkpoints`, `pages` or `blobs`: the path it answers
/// (relative to the store's root).
pub(crate) fn write(
    archive: &Archive,
    first: &str,
    rest: &Path,
    value: Value,
) -> Result<Path, Error> {
    let parts: Vec<&str> = rest.iter().collect();
    let path = |items: Vec<String>| Path::from_components(items);
    if first == "checkpoints" {
        return match (parts.as_slice(), value) {
            ([], Value::Null) => Err(Error::invalid_argument(
                "checkpoints are released one at a time: write null to checkpoints/<c>",
            )),
            ([], value) => {
                let id = archive.import(value)?;
                Ok(path(vec!["checkpoints".into(), id.to_string()]))
            }
            ([id], value) => {
                let Some(id) = PathComponent::id_of(id) else {
                    return Err(Error::invalid_argument(format!(
                        "'{id}' spells no checkpoint id"
                    )));
                };
                if !value.is_null() {
                    return match archive.checkpoint(id) {
                        Some(_) => Err(Error::conflict(format!("checkpoint {id} is immutable"))),
                        None => Err(Error::not_found(rest.clone())),
                    };
                }
                archive.release(id)?;
                Ok(path(vec!["checkpoints".into(), id.to_string()]))
            }
            _ => Err(Error::permission_denied(
                "a checkpoint value is immutable; release it whole",
            )),
        };
    }
    let Some(kind) = Kind::of(first) else {
        return Err(Error::not_found(rest.clone()));
    };
    match (parts.as_slice(), value) {
        ([], Value::Null) => Err(Error::invalid_argument(format!(
            "{first} are deleted one at a time: write null to {first}/<h>"
        ))),
        ([name], Value::Null) => {
            if !is_item_name(name) {
                return Err(Error::invalid_argument(format!(
                    "'{name}' spells no {first} name (sha256_ and 64 lowercase hex digits)"
                )));
            }
            archive.delete(kind, name)?;
            Ok(path(vec![first.into(), name.to_string()]))
        }
        (named, Value::Bytes(bytes)) if named.len() <= 1 => {
            if let Some(name) = named.first() {
                if !is_item_name(name) {
                    return Err(Error::invalid_argument(format!(
                        "'{name}' spells no {first} name (sha256_ and 64 lowercase hex digits)"
                    )));
                }
            }
            let name = archive.put(kind, &bytes, named.first().copied())?;
            Ok(path(vec![first.into(), name]))
        }
        ([] | [_], other) => Err(Error::invalid_argument(format!(
            "{first} take Bytes, not {}",
            kind_name(&other)
        ))),
        _ => Err(Error::not_found(rest.clone())),
    }
}

fn kind_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Integer(_) | Value::Unsigned(_) => "an integer",
        Value::Float(_) => "a float",
        Value::String(_) => "a string",
        Value::Bytes(_) => "bytes",
        Value::Array(_) => "an array",
        Value::Map(_) => "a map",
        _ => "another kind of value",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::path;

    fn page(byte: u8) -> Vec<u8> {
        let mut page = vec![0u8; PAGE_SIZE];
        page[17] = byte;
        page
    }

    fn checkpoint(page: &str, blob: &str) -> Value {
        Value::Map(BTreeMap::from([
            ("definition".to_string(), Kind::Blob.link(blob)),
            (
                "blocks".to_string(),
                Value::Map(BTreeMap::from([(
                    "a/c".to_string(),
                    Value::Map(BTreeMap::from([(
                        "memory".to_string(),
                        Value::Map(BTreeMap::from([(
                            "pages".to_string(),
                            Value::Map(BTreeMap::from([("0".to_string(), Kind::Page.link(page))])),
                        )])),
                    )])),
                )])),
            ),
        ]))
    }

    #[test]
    fn items_are_content_addressed_and_checked() {
        let archive = Archive::new();
        let name = archive.put(Kind::Page, &page(1), None).unwrap();
        assert!(is_item_name(&name), "{name}");
        // Again, by its own name: nothing changes.
        assert_eq!(
            archive.put(Kind::Page, &page(1), Some(&name)).unwrap(),
            name
        );
        assert_eq!(archive.names(Kind::Page).len(), 1);
        // A page of another length, an all-zero page, a mismatched name.
        for (bytes, named) in [
            (vec![1u8; 10], None),
            (vec![0u8; PAGE_SIZE], None),
            (page(2), Some(name.as_str())),
        ] {
            assert!(matches!(
                archive.put(Kind::Page, &bytes, named),
                Err(Error::InvalidArgument { .. })
            ));
        }
        // Blobs take any length up to the bound.
        archive.set_limits(|limits| limits.max_blob_bytes = 4);
        assert!(archive.put(Kind::Blob, b"abcd", None).is_ok());
        assert!(matches!(
            archive.put(Kind::Blob, b"abcde", None),
            Err(Error::ResourceLimit { .. })
        ));
        // The quota bounds everything stored.
        archive.set_limits(|limits| limits.quota = PAGE_SIZE as u64 + 4);
        assert!(matches!(
            archive.put(Kind::Page, &page(3), None),
            Err(Error::ResourceLimit { .. })
        ));
    }

    #[test]
    fn checkpoints_count_their_items_and_release_them() {
        let archive = Archive::new();
        let p = archive.put(Kind::Page, &page(1), None).unwrap();
        let b = archive.put(Kind::Blob, b"def", None).unwrap();
        let id = archive.import(checkpoint(&p, &b)).unwrap();
        assert_eq!(archive.counts(Kind::Page, &p), Some((1, 0)));
        assert!(matches!(
            archive.delete(Kind::Page, &p),
            Err(Error::Conflict { .. })
        ));
        archive.release(id).unwrap();
        assert_eq!(archive.counts(Kind::Page, &p), Some((0, 0)));
        assert!(archive.referenced().is_empty());
        archive.delete(Kind::Page, &p).unwrap();
        assert!(archive.get(Kind::Page, &p).is_none());
        // An import naming a missing item is refused, naming it.
        let missing = archive.import(checkpoint(&p, &b)).unwrap_err();
        assert!(
            matches!(&missing, Error::NotFound { path } if path.to_string().contains(&p)),
            "{missing}"
        );
        // Pending and failed shapes are conflicts.
        let pending = Value::Map(BTreeMap::from([("pending".into(), Value::Bool(true))]));
        assert!(matches!(
            archive.import(pending),
            Err(Error::Conflict { .. })
        ));
    }

    #[test]
    fn a_provisional_reference_survives_a_concurrent_release() {
        let archive = Archive::new();
        let p = archive.put(Kind::Page, &page(1), None).unwrap();
        let b = archive.put(Kind::Blob, b"def", None).unwrap();
        let first = archive.import(checkpoint(&p, &b)).unwrap();
        // A capture reuses the page, then the only checkpoint naming it is
        // released: the page survives.
        let mut guard = Provisional::new(&archive);
        assert!(archive.select(Kind::Page, &p, &mut guard));
        assert!(archive.select(Kind::Blob, &b, &mut guard));
        let id = archive.reserve(None).unwrap();
        archive.release(first).unwrap();
        assert!(matches!(
            archive.delete(Kind::Page, &p),
            Err(Error::Conflict { .. })
        ));
        archive.commit(id, checkpoint(&p, &b), guard).unwrap();
        assert_eq!(archive.counts(Kind::Page, &p), Some((1, 0)));
    }

    #[test]
    fn pending_entries_read_pending_and_refuse_release() {
        let archive = Archive::new();
        let id = archive.reserve(Some(4)).unwrap();
        assert_eq!(
            archive.checkpoint(id).unwrap().get(&path!("pending")),
            Some(&Value::Bool(true))
        );
        assert!(matches!(archive.release(id), Err(Error::Conflict { .. })));
        assert!(matches!(
            archive.checkpoint_value(id),
            Err(Error::Conflict { .. })
        ));
        assert_eq!(archive.taken_from(4), vec![id]);
        archive.fail(id, &Error::conflict("no"));
        assert!(archive
            .checkpoint(id)
            .unwrap()
            .get(&path!("failed"))
            .is_some());
        archive.release(id).unwrap();
        assert!(archive.checkpoint(id).is_none());
        // Ids are never reused.
        assert_eq!(archive.reserve(None).unwrap(), id + 1);
    }

    #[test]
    fn the_bound_counts_only_held_checkpoints() {
        let archive = Archive::new();
        archive.set_limits(|limits| limits.max_checkpoints = 1);
        let b = archive.put(Kind::Blob, b"def", None).unwrap();
        let p = archive.put(Kind::Page, &page(1), None).unwrap();
        let pending = archive.reserve(None).unwrap();
        archive.import(checkpoint(&p, &b)).unwrap();
        assert!(matches!(
            archive.import(checkpoint(&p, &b)),
            Err(Error::ResourceLimit { .. })
        ));
        // The pending capture fails at its commit.
        assert!(archive
            .commit(pending, checkpoint(&p, &b), Provisional::new(&archive))
            .is_err());
        assert!(archive
            .checkpoint(pending)
            .unwrap()
            .get(&path!("failed"))
            .is_some());
    }

    #[test]
    fn the_paths_read_and_write() {
        let archive = Archive::new();
        let written = write(&archive, "pages", &path!(""), Value::Bytes(page(9))).unwrap();
        let name = written[1].to_string();
        assert_eq!(
            read(
                &archive,
                "pages",
                &Path::from_components(vec![name.clone()])
            )
            .unwrap(),
            Some(Value::Bytes(page(9)))
        );
        let listing = read(&archive, "pages", &path!("")).unwrap().unwrap();
        assert_eq!(
            listing.get(&Path::from_components(vec![name.clone(), "path".into()])),
            Some(&Value::String(format!("pages/{name}")))
        );
        assert!(matches!(
            write(&archive, "pages", &path!(""), Value::from("x")),
            Err(Error::InvalidArgument { .. })
        ));
        assert!(matches!(
            write(&archive, "pages", &path!("bad"), Value::Null),
            Err(Error::InvalidArgument { .. })
        ));
        assert!(matches!(
            write(&archive, "checkpoints", &path!(""), Value::Null),
            Err(Error::InvalidArgument { .. })
        ));
        let blob = write(&archive, "blobs", &path!(""), Value::Bytes(b"d".to_vec())).unwrap();
        let value = checkpoint(&name, &blob[1]);
        let id = write(&archive, "checkpoints", &path!(""), value.clone()).unwrap();
        assert_eq!(id, path!("checkpoints/0"));
        assert_eq!(
            read(&archive, "checkpoints", &path!("0")).unwrap(),
            Some(value.clone())
        );
        // Immutable; released with null.
        assert!(matches!(
            write(&archive, "checkpoints", &path!("0"), value),
            Err(Error::Conflict { .. })
        ));
        write(&archive, "checkpoints", &path!("0"), Value::Null).unwrap();
        assert_eq!(read(&archive, "checkpoints", &path!("0")).unwrap(), None);
        // The page is unreferenced again: it may be deleted.
        write(
            &archive,
            "pages",
            &Path::from_components(vec![name]),
            Value::Null,
        )
        .unwrap();
        assert_eq!(archive.names(Kind::Page).len(), 0);
    }
}
