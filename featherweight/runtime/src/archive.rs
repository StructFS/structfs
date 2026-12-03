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

/// Check `bytes` hold a `kind` item whatever the host's bounds (a page is
/// [`PAGE_SIZE`] bytes, not all zero), named `name` when the writer named
/// it: its name, by hash.
fn named(kind: Kind, bytes: &[u8], name: Option<&str>) -> Result<String, Error> {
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

/// Bytes [`Archive::insert`] stores when they are new: copied from a
/// borrow, or taken as they are.
enum Stored<'a> {
    Copied(&'a [u8]),
    Taken(Arc<[u8]>),
}

impl Stored<'_> {
    fn len(&self) -> usize {
        match self {
            Stored::Copied(bytes) => bytes.len(),
            Stored::Taken(bytes) => bytes.len(),
        }
    }

    fn into_shared(self) -> Arc<[u8]> {
        match self {
            Stored::Copied(bytes) => Arc::from(bytes),
            Stored::Taken(bytes) => bytes,
        }
    }
}

/// A page's or blob's bytes, hashed to the item path they were read as:
/// what `ManagementStore::put_verified` stores without hashing them
/// again. Only [`VerifiedItem::new`] makes one, so only verified bytes
/// take that path. Independent items verify in parallel (it needs no
/// store).
pub struct VerifiedItem {
    kind: Kind,
    name: String,
    bytes: Arc<[u8]>,
}

impl VerifiedItem {
    /// Verify `bytes` as the item at store path `path`
    /// (`pages/sha256_<hex>` or `blobs/sha256_<hex>`): `invalid_argument`
    /// when `path` names no item, a page is not exactly a page of bytes or
    /// is all zero, or the bytes do not hash to the name — exactly what a
    /// write of them to `path` refuses, but for the host's blob bound,
    /// checked when it is stored. The store keeps these very bytes: an
    /// `Arc<[u8]>` is taken as it is (a `Vec<u8>` is copied into one).
    pub fn new(path: &str, bytes: impl Into<Arc<[u8]>>) -> Result<Self, Error> {
        let bytes = bytes.into();
        let (kind, name) =
            item_of(path).ok_or_else(|| Error::invalid_argument(format!("{path} is no item")))?;
        named(kind, &bytes, Some(&name))?;
        Ok(Self { kind, name, bytes })
    }

    /// The verified bytes.
    pub fn into_bytes(self) -> Arc<[u8]> {
        self.bytes
    }

    /// Its collection: `pages` or `blobs`.
    pub(crate) fn collection(&self) -> &'static str {
        self.kind.collection()
    }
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

/// The most bytes one checkpoint value may encode to (its pages and blobs
/// are items, not part of it).
pub(crate) const MAX_VALUE_BYTES: u64 = 16 * 1024 * 1024;

/// The most pending and failed checkpoint entries one instance's captures
/// may leave in a store: past it a new capture of that instance is
/// `overloaded` until some are released, and other instances' are not.
pub(crate) const MAX_UNSETTLED_PER_INSTANCE: usize = 64;

/// The most pending and failed checkpoint entries one store keeps, all
/// instances together.
pub(crate) const MAX_UNSETTLED: usize = 1024;

/// The id minted after `id`: `resource_limit` when the ids are exhausted
/// (never a wrap onto an id taken).
fn next_after(id: u64) -> Result<u64, Error> {
    id.checked_add(1)
        .ok_or_else(|| Error::resource_limit("the store's checkpoint ids are exhausted"))
}

/// A checkpoint value's encoded size (Value JSON), as the quota counts it.
pub(crate) fn value_size(value: &Value) -> u64 {
    use structfs_core_store::Codec;
    structfs_serde_store::MultiCodec::standard()
        .encode(value, &structfs_core_store::Format::VALUE_JSON)
        .map_or(u64::MAX, |bytes| bytes.len() as u64)
}

/// The item a field the spec defines as an item Reference names: `kind`,
/// or `invalid_argument` naming `what`.
fn item_field(value: Option<&Value>, kind: Kind, what: &str) -> Result<String, Error> {
    value
        .and_then(Reference::from_value)
        .filter(|link| link.type_info.is_none())
        .and_then(|link| item_of(&link.path))
        .filter(|(found, _)| *found == kind)
        .map(|(_, name)| name)
        .ok_or_else(|| {
            Error::invalid_argument(format!(
                "a checkpoint's {what} is a Reference to {}/sha256_<hex>",
                kind.collection()
            ))
        })
}

fn non_negative(value: &Value) -> Option<u64> {
    match value {
        Value::Unsigned(n) => Some(*n),
        Value::Integer(n) => u64::try_from(*n).ok(),
        _ => None,
    }
}

/// Whether `value` holds a Reference-shaped map anywhere.
fn has_reference(value: &Value) -> bool {
    if Reference::from_value(value).is_some() {
        return true;
    }
    match value {
        Value::Map(map) => map.values().any(has_reference),
        Value::Array(items) => items.iter().any(has_reference),
        _ => false,
    }
}

/// The items a checkpoint value names, and its shape checked (spec 16,
/// *What a checkpoint holds*): only its `definition`, each block's
/// `artifact` and each block's `memory.pages` are item References — the
/// only fields an item's count covers — and no other Reference appears
/// anywhere (a guest-chosen value with one is held encoded,
/// `checkpoint::guest_out`). Every other field is shape-checked, the
/// `label` at most 256 bytes, the whole at most [`MAX_VALUE_BYTES`].
/// Anything else is `invalid_argument`; a pending or failed entry's shape
/// is `conflict`.
pub(crate) fn checkpoint_items(value: &Value) -> Result<BTreeSet<(Kind, String)>, Error> {
    fn bad<T>(what: String) -> Result<T, Error> {
        Err(Error::invalid_argument(format!("a checkpoint's {what}")))
    }
    let Value::Map(map) = value else {
        return Err(Error::invalid_argument("a checkpoint is a map"));
    };
    if map.get("pending") == Some(&Value::Bool(true)) {
        return Err(Error::conflict("checkpoint is pending"));
    }
    if map.contains_key("failed") {
        return Err(Error::conflict("checkpoint failed"));
    }
    if value_size(value) > MAX_VALUE_BYTES {
        return Err(Error::resource_limit(format!(
            "a checkpoint value is at most {MAX_VALUE_BYTES} bytes"
        )));
    }
    for key in map.keys() {
        if !matches!(
            key.as_str(),
            "definition" | "label" | "instance" | "parent" | "determinism" | "scheduler" | "blocks"
        ) {
            return bad(format!("field '{key}' is not one a checkpoint holds"));
        }
    }
    let mut items = BTreeSet::new();
    items.insert((
        Kind::Blob,
        item_field(map.get("definition"), Kind::Blob, "definition")?,
    ));
    match map.get("label") {
        None => {}
        Some(Value::String(label)) if label.len() <= 256 => {}
        Some(_) => return bad("label is a string of at most 256 bytes".into()),
    }
    for key in ["instance", "parent"] {
        if map.get(key).is_some_and(|v| non_negative(v).is_none()) {
            return bad(format!("{key} is a non-negative integer"));
        }
    }
    match map.get("determinism") {
        Some(Value::Map(mode)) => {
            let seeded = match mode.get("mode") {
                Some(Value::String(m)) if m == "live" => false,
                Some(Value::String(m)) if m == "seeded" || m == "simulation" => true,
                _ => return bad("determinism.mode is live, seeded or simulation".into()),
            };
            if mode.keys().any(|k| k != "mode" && k != "seed")
                || seeded != mode.get("seed").is_some_and(|s| non_negative(s).is_some())
            {
                return bad("determinism is {mode, seed?}".into());
            }
        }
        _ => return bad("determinism is a map".into()),
    }
    match map.get("scheduler") {
        None | Some(Value::Null) => {}
        Some(Value::Map(s)) if s.len() == 1 && s.get("rng").and_then(non_negative).is_some() => {}
        Some(_) => return bad("scheduler is null or {rng}".into()),
    }
    let Some(Value::Map(blocks)) = map.get("blocks") else {
        return bad("blocks is a map".into());
    };
    // The `time` unit needs a virtual clock (spec 16, *The `time` unit*).
    let live = map.get("determinism").and_then(|d| match d {
        Value::Map(d) => d.get("mode").cloned(),
        _ => None,
    }) == Some(Value::from("live"));
    for (key, entry) in blocks {
        let Value::Map(entry) = entry else {
            return bad(format!("block '{key}' is not a map"));
        };
        items.insert((
            Kind::Blob,
            item_field(
                entry.get("artifact"),
                Kind::Blob,
                &format!("block '{key}' artifact"),
            )?,
        ));
        let status = match entry.get("status") {
            Some(Value::String(status))
                if matches!(status.as_str(), "created" | "running" | "idle" | "stopped") =>
            {
                status.as_str()
            }
            _ => return bad(format!("block '{key}' status")),
        };
        for (field, value) in entry {
            match field.as_str() {
                "artifact" => {}
                "memory" => {
                    let Value::Map(memory) = value else {
                        return bad(format!("block '{key}' memory is a map"));
                    };
                    if memory.get("page_size").and_then(non_negative) != Some(PAGE_SIZE as u64)
                        || memory
                            .keys()
                            .any(|k| !matches!(k.as_str(), "page_size" | "size" | "pages"))
                    {
                        return bad(format!(
                            "block '{key}' memory is {{page_size: 65536, size, pages}}"
                        ));
                    }
                    let size = memory
                        .get("size")
                        .and_then(non_negative)
                        .filter(|size| *size <= u64::from(u32::MAX))
                        .map_or_else(|| bad::<u64>(format!("block '{key}' memory.size")), Ok)?;
                    let pages = match memory.get("pages") {
                        Some(Value::Map(pages)) => pages,
                        None => continue,
                        Some(_) => return bad(format!("block '{key}' memory.pages is a map")),
                    };
                    for (page, link) in pages {
                        if PathComponent::id_of(page).is_none_or(|page| page >= size) {
                            return bad(format!("block '{key}' page index '{page}'"));
                        }
                        items.insert((
                            Kind::Page,
                            item_field(
                                Some(link),
                                Kind::Page,
                                &format!("block '{key}' page {page}"),
                            )?,
                        ));
                    }
                }
                "globals" => {
                    let Value::Map(globals) = value else {
                        return bad(format!("block '{key}' globals is a map"));
                    };
                    for (name, global) in globals {
                        let typed = match global {
                            Value::Map(g) if g.len() == 1 => match g.iter().next() {
                                Some((t, Value::Integer(_) | Value::Unsigned(_)))
                                    if matches!(t.as_str(), "i32" | "i64") =>
                                {
                                    true
                                }
                                Some((t, v)) if matches!(t.as_str(), "f32" | "f64") => {
                                    non_negative(v).is_some()
                                }
                                Some((t, Value::Bytes(b))) if t == "v128" => b.len() == 16,
                                _ => false,
                            },
                            _ => false,
                        };
                        if !typed {
                            return bad(format!("block '{key}' global '{name}' is not typed"));
                        }
                    }
                }
                "status" => {}
                "replay_key" if matches!(value, Value::String(_)) => {}
                // With several units, `unit` is the primary, `units[0]`.
                "unit" => {
                    let fits = match value {
                        Value::String(unit) => entry
                            .get("units")
                            .and_then(units_of)
                            .is_none_or(|units| units.first() == Some(unit)),
                        _ => false,
                    };
                    if !fits {
                        return bad(format!(
                            "block '{key}' unit is a name, the first of its units"
                        ));
                    }
                }
                "turns" if non_negative(value).is_some() => {}
                // Several units (spec 16, *What a checkpoint holds*): their
                // distinct names; the stamp a map with exactly those keys,
                // the remainder's limits in them.
                "units" => {
                    let names = units_of(value);
                    if names.is_none_or(|names| {
                        let distinct: std::collections::BTreeSet<_> = names.iter().collect();
                        names.is_empty() || distinct.len() != names.len()
                    }) {
                        return bad(format!("block '{key}' units is a list of distinct names"));
                    }
                }
                "stamp" => {
                    let fits = match (value, entry.get("units").and_then(units_of)) {
                        (Value::Map(stamp), Some(units)) => {
                            stamp.len() == units.len()
                                && units.iter().all(|unit| {
                                    stamp.get(unit.as_str()).and_then(non_negative).is_some()
                                })
                        }
                        (value, None) => non_negative(value).is_some(),
                        _ => false,
                    };
                    if !fits {
                        return bad(format!(
                            "block '{key}' stamp is a non-negative integer, or a map of its \
                             units' counters"
                        ));
                    }
                }
                // Breakpoints (spec 16): `{set, next, hit?}`, every id a
                // canonical decimal below `next`, every unit one the entry
                // declares, or `time` under a virtual clock.
                "breakpoints" => {
                    let declared: Vec<String> = match (entry.get("units"), entry.get("unit")) {
                        (Some(units), _) => units_of(units).unwrap_or_default(),
                        (None, Some(Value::String(unit))) => vec![unit.clone()],
                        _ => Vec::new(),
                    };
                    // The Block's counter in `unit` where it was captured.
                    let counter = |unit: &str| match entry.get("stamp") {
                        Some(Value::Map(stamp)) => stamp.get(unit).and_then(non_negative),
                        Some(stamp) if declared.len() == 1 => non_negative(stamp),
                        _ => None,
                    };
                    let fits = crate::breakpoint::parse(value).is_some_and(|parsed| {
                        parsed
                            .set
                            .values()
                            .chain(parsed.hit.iter().map(|(_, b)| b))
                            .all(|b| {
                                declared.contains(&b.unit)
                                    || (b.unit == crate::turn::TIME_UNIT && !live)
                            })
                            // None in force that the stamp already reached.
                            && parsed
                                .set
                                .values()
                                .all(|b| counter(&b.unit).is_none_or(|counter| b.at > counter))
                    });
                    if !fits {
                        return bad(format!(
                            "block '{key}' breakpoints is {{set, next, hit?}} in its units (or \
                             time, under a virtual clock), none in force at or below its stamp"
                        ));
                    }
                }
                "remainder" => {
                    // Limits, as `turn_limit` takes them: positive, in a
                    // unit other than the primary (`units[0]`).
                    let units = entry.get("units").and_then(units_of).unwrap_or_default();
                    let others = units.get(1..).unwrap_or_default();
                    let fits = crate::hold::TurnBudget::from_value(value).is_some_and(|rest| {
                        rest.limits
                            .iter()
                            .all(|(unit, n)| *n > 0 && others.contains(unit))
                    });
                    if !fits {
                        return bad(format!(
                            "block '{key}' remainder is a non-negative integer or {{budget, \
                             limits}}, its limits positive and in units other than the primary"
                        ));
                    }
                }
                "wake_after" => {
                    let fits = matches!(value, Value::Array(instants)
                        if instants.iter().all(|at| matches!(at, Value::Null | Value::Integer(_))));
                    if !fits {
                        return bad(format!("block '{key}' wake_after is a list of instants"));
                    }
                }
                "cursor" => {
                    let fits = matches!(value, Value::Map(cursor)
                        if cursor.len() == 1
                            && cursor.get("operations").and_then(non_negative).is_some());
                    if !fits {
                        return bad(format!("block '{key}' cursor is {{operations}}"));
                    }
                }
                "effects" => {
                    let fits = matches!(value, Value::Array(mounts)
                        if mounts.iter().all(|mount| matches!(mount, Value::String(_))));
                    if !fits {
                        return bad(format!("block '{key}' effects is a list of mounts"));
                    }
                }
                // Guest-chosen state, decoded at restore: a map, holding no
                // Reference (one is held encoded).
                "iso" | "providers" | "wake" => {
                    if !matches!(value, Value::Map(_)) || has_reference(value) {
                        return bad(format!(
                            "block '{key}' {field} is a map holding no Reference (only pages \
                             and blobs are named by Reference)"
                        ));
                    }
                }
                _ => {
                    return bad(format!(
                        "block '{key}' field '{field}' is not one a checkpoint holds, or not \
                         its shape"
                    ));
                }
            }
        }
        if status == "created" && entry.contains_key("memory") {
            return bad(format!("block '{key}' was created only, yet holds memory"));
        }
    }
    Ok(items)
}

/// A checkpoint entry's `units`: a list of strings.
fn units_of(value: &Value) -> Option<Vec<String>> {
    let Value::Array(names) = value else {
        return None;
    };
    names
        .iter()
        .map(|name| match name {
            Value::String(name) => Some(name.clone()),
            _ => None,
        })
        .collect()
}

struct Item {
    bytes: Arc<[u8]>,
    /// Checkpoints that name it.
    refs: u64,
    /// Captures, imports and restores in progress that selected it.
    provisional: u64,
    /// Put here by an in-place observation's rollback base, and touched by
    /// nothing else since (no upload, capture, import or checkpoint): the
    /// bases delete it once none names it.
    base_owned: bool,
}

/// One entry of `checkpoints`.
enum Entry {
    /// A capture requested from inside its instance, not yet run.
    Pending { from: Option<u64> },
    /// It failed; released with `null`.
    Failed { from: Option<u64>, error: String },
    /// A checkpoint value, the items it names, and its encoded size (as the
    /// quota charges it).
    Held {
        from: Option<u64>,
        value: Value,
        items: BTreeSet<(Kind, String)>,
        size: u64,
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

    /// Pending and failed entries.
    fn unsettled(&self) -> usize {
        self.checkpoints.len() - self.held()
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
    /// A rollback base's: what it puts in the store is base-owned.
    base: bool,
}

impl Provisional {
    pub(crate) fn new(archive: &Arc<Archive>) -> Self {
        Self {
            archive: archive.clone(),
            items: Vec::new(),
            base: false,
        }
    }

    /// A rollback base's references: an item it puts in the store is
    /// base-owned until something else touches it.
    pub(crate) fn for_base(archive: &Arc<Archive>) -> Self {
        Self {
            archive: archive.clone(),
            items: Vec::new(),
            base: true,
        }
    }

    /// Give these references up, and with a rollback base's, delete every
    /// base-owned item among them that nothing names now: what a base that
    /// failed half way stored goes with it.
    pub(crate) fn abandon(mut self) {
        let items = std::mem::take(&mut self.items);
        let (archive, base) = (self.archive.clone(), self.base);
        {
            let mut state = archive.lock();
            for (kind, name) in &items {
                if let Some(item) = state.items(*kind).get_mut(name) {
                    item.provisional = item.provisional.saturating_sub(1);
                }
            }
        }
        drop(self);
        if base {
            for (kind, name) in items {
                archive.release_base_owned(kind, &name);
            }
        }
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
        self.within_blob_bound(kind, bytes)?;
        named(kind, bytes, name)
    }

    /// Refuse a blob past the host's bound.
    fn within_blob_bound(&self, kind: Kind, bytes: &[u8]) -> Result<(), Error> {
        let max = self.limits().max_blob_bytes;
        match kind {
            Kind::Blob if bytes.len() as u64 > max => Err(Error::resource_limit(format!(
                "a blob is at most {max} bytes"
            ))),
            _ => Ok(()),
        }
    }

    /// Store `bytes` (already admitted as `name`); taking a provisional
    /// reference for `guard` when given, under the same lock.
    fn insert(
        &self,
        kind: Kind,
        name: String,
        bytes: Stored<'_>,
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
                    bytes: bytes.into_shared(),
                    refs: 0,
                    provisional: 0,
                    base_owned: guard.as_ref().is_some_and(|guard| guard.base),
                },
            );
        } else if !guard.as_ref().is_some_and(|guard| guard.base) {
            // An upload or a capture of the same bytes: no base's any more.
            if let Some(item) = state.items(kind).get_mut(&name) {
                item.base_owned = false;
            }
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
        self.insert(kind, name, Stored::Copied(bytes), None)
    }

    /// Store an item an import verified ([`VerifiedItem::new`] hashed it
    /// to its name): as [`Self::put`] with its name, without hashing or
    /// copying its bytes again. Crate-private: only a `VerifiedItem`
    /// reaches it.
    pub(crate) fn put_verified(&self, item: VerifiedItem) -> Result<String, Error> {
        self.within_blob_bound(item.kind, &item.bytes)?;
        self.insert(item.kind, item.name, Stored::Taken(item.bytes), None)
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
        self.insert(kind, name, Stored::Copied(bytes), Some(guard))
    }

    /// Store a page a capture hashed already (`name` is its hash, and it is
    /// not all zero), with a provisional reference; whether it was new.
    pub(crate) fn put_hashed_page(
        &self,
        name: String,
        bytes: &[u8],
        guard: &mut Provisional,
    ) -> Result<bool, Error> {
        let new = !self.lock().pages.contains_key(&name);
        self.insert(Kind::Page, name, Stored::Copied(bytes), Some(guard))?;
        Ok(new)
    }

    /// Take a provisional reference on an item already present (one a
    /// capture reuses, an import or restore names): `false` when it is
    /// not there.
    pub(crate) fn select(&self, kind: Kind, name: &str, guard: &mut Provisional) -> bool {
        let mut state = self.lock();
        match state.items(kind).get_mut(name) {
            Some(item) => {
                item.provisional += 1;
                if !guard.base {
                    item.base_owned = false;
                }
                guard.items.push((kind, name.to_string()));
                true
            }
            None => false,
        }
    }

    /// Delete `name` if it is base-owned and nothing names it now: what a
    /// dropped rollback base leaves behind (spec 16). An item anything else
    /// put, selected or named stays.
    pub(crate) fn release_base_owned(&self, kind: Kind, name: &str) {
        let mut state = self.lock();
        let Some(item) = state.items(kind).get(name) else {
            return;
        };
        if !item.base_owned || item.refs > 0 || item.provisional > 0 {
            return;
        }
        let len = item.bytes.len() as u64;
        state.items(kind).remove(name);
        state.stored = state.stored.saturating_sub(len);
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
    #[cfg(test)]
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

    /// Charge a checkpoint value of `size` bytes to the quota.
    fn charge(&self, state: &mut State, size: u64) -> Result<(), Error> {
        let quota = self.limits().quota;
        if state.stored.saturating_add(size) > quota {
            return Err(Error::resource_limit(format!(
                "the archive's quota of {quota} bytes is full"
            )));
        }
        state.stored += size;
        Ok(())
    }

    /// Mint a pending checkpoint id for a capture of instance `from`:
    /// `overloaded` while that instance's captures have left
    /// [`MAX_UNSETTLED_PER_INSTANCE`] pending and failed entries, or the
    /// store holds [`MAX_UNSETTLED`] (until a capture runs or a failure is
    /// released).
    pub(crate) fn reserve(&self, from: Option<u64>) -> Result<u64, Error> {
        let mut state = self.lock();
        self.bounded(&state)?;
        let own = state
            .checkpoints
            .values()
            .filter(|entry| !matches!(entry, Entry::Held { .. }) && entry.from() == from)
            .count();
        if own >= MAX_UNSETTLED_PER_INSTANCE {
            return Err(Error::overloaded(format!(
                "instance {} has {MAX_UNSETTLED_PER_INSTANCE} pending and failed checkpoints; \
                 release its failed ones first",
                from.map_or("?".to_string(), |from| from.to_string())
            )));
        }
        if state.unsettled() >= MAX_UNSETTLED {
            return Err(Error::overloaded(format!(
                "the store holds {MAX_UNSETTLED} pending and failed checkpoints; release the \
                 failed ones first"
            )));
        }
        let id = state.next;
        state.next = next_after(id)?;
        state.checkpoints.insert(id, Entry::Pending { from });
        Ok(id)
    }

    /// A pending capture produced `value`: it becomes checkpoint `id`, and
    /// every item it names counts it. The capture's provisional references
    /// (`guard`) are released after, so nothing is unreferenced between.
    pub(crate) fn commit(&self, id: u64, value: Value, guard: Provisional) -> Result<(), Error> {
        let checked = checkpoint_items(&value);
        let size = value_size(&value);
        let mut state = self.lock();
        let items = match checked {
            Ok(items) => items,
            Err(error) => {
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
        };
        if let Err(error) = self
            .bounded(&state)
            .and_then(|()| self.charge(&mut state, size))
        {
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
            state.stored = state.stored.saturating_sub(size);
            drop(state);
            drop(guard);
            return Err(missing);
        }
        for (kind, name) in &items {
            if let Some(item) = state.items(*kind).get_mut(name) {
                item.refs += 1;
                item.base_owned = false;
            }
        }
        let from = state.checkpoints.get(&id).and_then(Entry::from);
        state.checkpoints.insert(
            id,
            Entry::Held {
                from,
                value,
                items,
                size,
            },
        );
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

    /// `write checkpoints <value>`: import a checkpoint value, its shape
    /// checked strictly ([`checkpoint_items`]). Every item it names must be
    /// present (`not_found`, naming the first missing one); a pending or
    /// failed entry's shape is `conflict`.
    pub(crate) fn import(&self, value: Value) -> Result<u64, Error> {
        self.import_at(None, value)
    }

    /// Never mint `id` or any id below it: `resource_limit` when no id
    /// would be left after it.
    pub(crate) fn skip_through(&self, id: u64) -> Result<(), Error> {
        let mut state = self.lock();
        state.next = state.next.max(next_after(id)?);
        Ok(())
    }

    /// Import a checkpoint value as id `at` (the next id when `None`):
    /// ids are minted in order, so `at` below the next is `conflict`; the
    /// ids after it continue from it.
    pub(crate) fn import_at(&self, at: Option<u64>, value: Value) -> Result<u64, Error> {
        let items = checkpoint_items(&value)?;
        let size = value_size(&value);
        let mut state = self.lock();
        self.bounded(&state)?;
        if let Some(at) = at {
            if at < state.next {
                return Err(Error::conflict(format!(
                    "checkpoint id {at} is taken: the store mints from {}",
                    state.next
                )));
            }
        }
        if let Some((kind, name)) = items
            .iter()
            .find(|(kind, name)| !state.items(*kind).contains_key(name))
        {
            return Err(Error::not_found(Path::from_components(vec![
                kind.collection().to_string(),
                name.clone(),
            ])));
        }
        let id = at.unwrap_or(state.next);
        let after = next_after(id)?;
        self.charge(&mut state, size)?;
        for (kind, name) in &items {
            if let Some(item) = state.items(*kind).get_mut(name) {
                item.refs += 1;
                item.base_owned = false;
            }
        }
        state.next = after;
        state.checkpoints.insert(
            id,
            Entry::Held {
                from: None,
                value,
                items,
                size,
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
        if let Some(Entry::Held { items, size, .. }) = state.checkpoints.remove(&id) {
            for (kind, name) in items {
                if let Some(item) = state.items(kind).get_mut(&name) {
                    item.refs = item.refs.saturating_sub(1);
                }
            }
            state.stored = state.stored.saturating_sub(size);
        }
        Ok(())
    }

    /// Checkpoint `id`'s value, with provisional references on every item
    /// it names taken under the same lock (so a release and a delete
    /// between cannot take an item out from under a restore): `not_found`
    /// when it is absent, `conflict` when pending or failed.
    pub(crate) fn checkpoint_selected(
        &self,
        id: u64,
        guard: &mut Provisional,
    ) -> Result<Value, Error> {
        let mut state = self.lock();
        let (value, items) = match state.checkpoints.get(&id) {
            None => {
                return Err(Error::not_found(Path::from_components(vec![
                    "checkpoints".to_string(),
                    id.to_string(),
                ])))
            }
            Some(Entry::Pending { .. }) => {
                return Err(Error::conflict(format!("checkpoint {id} is pending")))
            }
            Some(Entry::Failed { .. }) => {
                return Err(Error::conflict(format!("checkpoint {id} failed")))
            }
            Some(Entry::Held { value, items, .. }) => (value.clone(), items.clone()),
        };
        for (kind, name) in items {
            if let Some(item) = state.items(kind).get_mut(&name) {
                item.provisional += 1;
            }
            guard.items.push((kind, name));
        }
        Ok(value)
    }

    /// What `checkpoints/<id>` reads as.
    pub(crate) fn checkpoint(&self, id: u64) -> Option<Value> {
        self.lock().checkpoints.get(&id).map(Entry::value)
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
            _ => Err(Error::conflict(
                "a checkpoint value is immutable; release it whole",
            )),
        };
    }
    let Some(kind) = Kind::of(first) else {
        return Err(Error::invalid_argument(format!(
            "{first}/{rest} is no path of the store"
        )));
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
        _ => Err(Error::invalid_argument(format!(
            "{first}/{rest} is no path of the store: an item is written whole"
        ))),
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

    fn map(entries: Vec<(&str, Value)>) -> Value {
        Value::Map(
            entries
                .into_iter()
                .map(|(key, value)| (key.to_string(), value))
                .collect(),
        )
    }

    fn checkpoint(page: &str, blob: &str) -> Value {
        map(vec![
            ("definition", Kind::Blob.link(blob)),
            ("determinism", map(vec![("mode", Value::from("live"))])),
            (
                "blocks",
                map(vec![(
                    "a/c",
                    map(vec![
                        ("status", Value::from("idle")),
                        ("artifact", Kind::Blob.link(blob)),
                        (
                            "globals",
                            map(vec![("g", map(vec![("i32", Value::Integer(-3))]))]),
                        ),
                        (
                            "iso",
                            map(vec![("timers", map(vec![("tag", Value::from("t"))]))]),
                        ),
                        ("stamp", Value::Unsigned(9)),
                        ("cursor", map(vec![("operations", Value::Unsigned(3))])),
                        ("effects", Value::Array(vec![Value::from("services/out")])),
                        (
                            "memory",
                            map(vec![
                                ("page_size", Value::Unsigned(PAGE_SIZE as u64)),
                                ("size", Value::Unsigned(2)),
                                ("pages", map(vec![("0", Kind::Page.link(page))])),
                            ]),
                        ),
                    ]),
                )]),
            ),
        ])
    }

    /// `value` with the field at `at` set to `to` (or removed, for `None`).
    fn with(value: &Value, at: &str, to: Option<Value>) -> Value {
        let mut value = value.clone();
        let path = Path::parse(at).unwrap();
        let mut node = &mut value;
        for part in path.iter().take(path.len() - 1) {
            let Value::Map(map) = node else { panic!() };
            node = map.get_mut(part).unwrap();
        }
        let Value::Map(map) = node else { panic!() };
        let last = path.iter().last().unwrap().to_string();
        match to {
            Some(to) => map.insert(last, to),
            None => map.remove(&last),
        };
        value
    }

    /// Archive S1, S3: an import is checked strictly, and only the fields
    /// the spec names are counted as items — a Reference anywhere else
    /// (a guest's timer tag included) is refused, never counted.
    #[test]
    fn an_import_is_strict_and_counts_only_its_items() {
        let archive = Archive::new();
        let p = archive.put(Kind::Page, &page(1), None).unwrap();
        let q = archive.put(Kind::Page, &page(2), None).unwrap();
        let b = archive.put(Kind::Blob, b"def", None).unwrap();
        let good = checkpoint(&p, &b);
        let refused = [
            with(&good, "label", Some(Kind::Page.link(&q))),
            with(
                &good,
                "x",
                Some(Reference::new("nowhere/at/all").to_value()),
            ),
            with(&good, "label", Some(Value::from("l".repeat(257)))),
            with(&good, "determinism", None),
            with(&good, "determinism/mode", Some(Value::from("fast"))),
            with(&good, "scheduler", Some(Value::from(1))),
            with(&good, "instance", Some(Value::Integer(-1))),
        ];
        for value in refused {
            let error = archive.import(value.clone()).unwrap_err();
            assert!(
                matches!(error, Error::InvalidArgument { .. }),
                "{error}: {value:?}"
            );
        }
        let blocks = [
            ("status", Some(Value::from("dancing"))),
            ("artifact", Some(Kind::Page.link(&p))),
            ("artifact", None),
            ("iso/timers/tag", Some(Kind::Page.link(&q))),
            ("memory/page_size", Some(Value::Unsigned(4096))),
            ("memory/pages/2", Some(Kind::Page.link(&q))),
            ("memory/pages/0", Some(Kind::Blob.link(&b))),
            ("memory/pages/0", Some(Value::from("pages/x"))),
            ("globals/g", Some(map(vec![("i32", Value::from("x"))]))),
            (
                "globals/g",
                Some(map(vec![("v128", Value::Bytes(vec![0; 3]))])),
            ),
            // Archive R2-N3: only the known block fields, in their shapes.
            ("extra", Some(Value::from(1))),
            ("stamp", Some(Value::from("s"))),
            ("replay_key", Some(Value::from(1))),
            ("cursor/operations", Some(Value::from("x"))),
            ("effects", Some(Value::Array(vec![Value::from(1)]))),
            ("wake_after", Some(Value::Array(vec![Value::from("x")]))),
            ("iso", Some(Value::from("x"))),
        ];
        for (at, to) in blocks {
            let Value::Map(top) = &good else { panic!() };
            let Some(Value::Map(entries)) = top.get("blocks") else {
                panic!()
            };
            let entry = with(&entries["a/c"], at, to);
            let mut value = good.clone();
            if let Value::Map(top) = &mut value {
                top.insert("blocks".into(), map(vec![("a/c", entry)]));
            }
            let error = archive.import(value.clone()).unwrap_err();
            assert!(
                matches!(error, Error::InvalidArgument { .. }),
                "{at}: {error}"
            );
        }
        // A block entry that is not a map.
        let mut value = good.clone();
        if let Value::Map(top) = &mut value {
            top.insert("blocks".into(), map(vec![("k", Value::from(7))]));
        }
        assert!(matches!(
            archive.import(value),
            Err(Error::InvalidArgument { .. })
        ));
        assert!(archive.referenced().is_empty());
        archive.import(good).unwrap();
        assert_eq!(archive.counts(Kind::Page, &q), Some((0, 0)));
        assert_eq!(archive.counts(Kind::Page, &p), Some((1, 0)));
    }

    /// Archive S4, W2: checkpoint values are charged to the quota, and a
    /// deleted item or a released checkpoint gives its bytes back.
    #[test]
    fn the_quota_charges_values_and_refunds_deletes() {
        let archive = Archive::new();
        let b = archive.put(Kind::Blob, b"def", None).unwrap();
        let p = archive.put(Kind::Page, &page(1), None).unwrap();
        let value = checkpoint(&p, &b);
        let size = value_size(&value);
        // Room for the items and not the value.
        archive.set_limits(|limits| limits.quota = PAGE_SIZE as u64 + 3 + size - 1);
        assert!(matches!(
            archive.import(value.clone()),
            Err(Error::ResourceLimit { .. })
        ));
        archive.set_limits(|limits| limits.quota = PAGE_SIZE as u64 + 3 + size);
        let id = archive.import(value.clone()).unwrap();
        assert!(matches!(
            archive.put(Kind::Blob, b"x", None),
            Err(Error::ResourceLimit { .. })
        ));
        archive.release(id).unwrap();
        archive.put(Kind::Blob, b"x", None).unwrap();
        // A full quota, an item deleted: there is room again.
        archive.set_limits(|limits| limits.quota = PAGE_SIZE as u64 + 4);
        assert!(matches!(
            archive.put(Kind::Blob, b"y", None),
            Err(Error::ResourceLimit { .. })
        ));
        archive.delete(Kind::Page, &p).unwrap();
        archive.put(Kind::Blob, b"y", None).unwrap();
    }

    /// Archive S5: pending and failed entries are bounded.
    #[test]
    fn pending_and_failed_entries_are_bounded() {
        let archive = Archive::new();
        let ids: Vec<u64> = (0..MAX_UNSETTLED_PER_INSTANCE)
            .map(|_| archive.reserve(Some(0)).unwrap())
            .collect();
        assert!(matches!(
            archive.reserve(Some(0)),
            Err(Error::Overloaded { .. })
        ));
        archive.fail(ids[0], &Error::conflict("no"));
        assert!(matches!(
            archive.reserve(Some(0)),
            Err(Error::Overloaded { .. })
        ));
        // Archive R2-N1: one instance's backlog leaves others' captures be.
        archive.reserve(Some(1)).unwrap();
        archive.release(ids[0]).unwrap();
        archive.reserve(Some(0)).unwrap();
        // The store-wide bound, across instances.
        let mut instance = 2;
        while archive.lock().unsettled() < MAX_UNSETTLED {
            if archive.reserve(Some(instance)).is_err() {
                instance += 1;
            }
        }
        assert!(matches!(
            archive.reserve(Some(instance + 1)),
            Err(Error::Overloaded { .. })
        ));
    }

    /// Archive N1: a restore's read of a checkpoint and its references on
    /// the items are one step, so a release and a delete after it cannot
    /// take an item away.
    #[test]
    fn a_selected_checkpoint_keeps_its_items() {
        let archive = Archive::new();
        let p = archive.put(Kind::Page, &page(1), None).unwrap();
        let b = archive.put(Kind::Blob, b"def", None).unwrap();
        let id = archive.import(checkpoint(&p, &b)).unwrap();
        let mut guard = Provisional::new(&archive);
        let value = archive.checkpoint_selected(id, &mut guard).unwrap();
        assert_eq!(value, checkpoint(&p, &b));
        archive.release(id).unwrap();
        assert!(matches!(
            archive.delete(Kind::Page, &p),
            Err(Error::Conflict { .. })
        ));
        drop(guard);
        archive.delete(Kind::Page, &p).unwrap();
        assert!(matches!(
            archive.checkpoint_selected(id, &mut Provisional::new(&archive)),
            Err(Error::NotFound { .. })
        ));
    }

    /// Archive B1: a directory's checkpoints are imported at their own ids,
    /// and the ids minted after continue past them.
    #[test]
    fn an_import_at_an_id_keeps_it() {
        let archive = Archive::new();
        let p = archive.put(Kind::Page, &page(1), None).unwrap();
        let b = archive.put(Kind::Blob, b"def", None).unwrap();
        assert_eq!(archive.import_at(Some(3), checkpoint(&p, &b)).unwrap(), 3);
        assert!(matches!(
            archive.import_at(Some(2), checkpoint(&p, &b)),
            Err(Error::Conflict { .. })
        ));
        assert_eq!(archive.import(checkpoint(&p, &b)).unwrap(), 4);
        assert_eq!(archive.reserve(None).unwrap(), 5);
    }

    /// Archive R3-S1: the ids never overflow — an import at, or a skip
    /// through, the last id, and a mint past it, are `resource_limit`, and
    /// change nothing.
    #[test]
    fn checkpoint_ids_never_overflow() {
        let archive = Archive::new();
        let p = archive.put(Kind::Page, &page(1), None).unwrap();
        let b = archive.put(Kind::Blob, b"def", None).unwrap();
        assert!(matches!(
            archive.import_at(Some(u64::MAX), checkpoint(&p, &b)),
            Err(Error::ResourceLimit { .. })
        ));
        assert!(archive.referenced().is_empty());
        assert!(matches!(
            archive.skip_through(u64::MAX),
            Err(Error::ResourceLimit { .. })
        ));
        archive.skip_through(u64::MAX - 2).unwrap();
        assert_eq!(archive.reserve(None).unwrap(), u64::MAX - 1);
        assert!(matches!(
            archive.reserve(None),
            Err(Error::ResourceLimit { .. })
        ));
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

    /// The import path that skips the second hash: a verified item is
    /// stored exactly when a write of its bytes to its own path would be,
    /// under the same name, and refused with the same kind of error —
    /// nothing a verified import accepts is refused, and nothing a write
    /// refuses gets in.
    #[test]
    fn a_verified_item_is_stored_exactly_as_a_write_to_its_path() {
        let valid_page = name_of(&page(1));
        let blob = name_of(b"abcde");
        let cases: Vec<(String, Vec<u8>)> = vec![
            (format!("pages/{valid_page}"), page(1)),
            (format!("blobs/{blob}"), b"abcde".to_vec()),
            (format!("blobs/{}", name_of(b"abcd")), b"abcd".to_vec()),
            // A flipped byte, a short page, an all-zero page (named by
            // its hash), a page under the blob collection's name.
            (format!("pages/{valid_page}"), page(2)),
            (format!("pages/{}", name_of(&[1; 10])), vec![1; 10]),
            (
                format!("pages/{}", name_of(&[0; PAGE_SIZE])),
                vec![0; PAGE_SIZE],
            ),
            (format!("blobs/{valid_page}"), page(1)),
            // No item path at all.
            (format!("checkpoints/{valid_page}"), page(1)),
            ("pages/sha256_short".to_string(), page(1)),
        ];
        for (path, bytes) in cases {
            let written = Archive::new();
            let verified = Archive::new();
            for archive in [&written, &verified] {
                archive.set_limits(|limits| limits.max_blob_bytes = 4);
            }
            let (first, rest) = path.split_once('/').unwrap();
            let by_write = write(
                &written,
                first,
                &Path::parse(rest).unwrap(),
                Value::Bytes(bytes.clone()),
            )
            .map(|at| at.to_string());
            let by_import = VerifiedItem::new(&path, bytes)
                .and_then(|item| verified.put_verified(item))
                .map(|name| format!("{first}/{name}"));
            match (&by_write, &by_import) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "{path}"),
                (Err(a), Err(b)) => assert_eq!(
                    std::mem::discriminant(a),
                    std::mem::discriminant(b),
                    "{path}: {a} / {b}"
                ),
                _ => panic!("{path}: a write {by_write:?}, a verified import {by_import:?}"),
            }
            for kind in [Kind::Page, Kind::Blob] {
                assert_eq!(written.names(kind), verified.names(kind), "{path}");
            }
        }
    }

    /// A verified item's bytes are stored as they are, not copied: what
    /// the store serves is the very buffer the import read.
    #[test]
    fn a_verified_item_is_stored_without_a_copy() {
        let archive = Archive::new();
        let bytes: Arc<[u8]> = Arc::from(page(1));
        let item = VerifiedItem::new(&format!("pages/{}", name_of(&bytes)), bytes.clone()).unwrap();
        let name = archive.put_verified(item).unwrap();
        let stored = archive.get(Kind::Page, &name).unwrap();
        assert!(Arc::ptr_eq(&stored, &bytes));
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
            archive.checkpoint_selected(id, &mut Provisional::new(&archive)),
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
        // Immutable (conflict, whole or in part); released with null.
        assert!(matches!(
            write(&archive, "checkpoints", &path!("0"), value),
            Err(Error::Conflict { .. })
        ));
        assert!(matches!(
            write(&archive, "checkpoints", &path!("0/label"), Value::from("x")),
            Err(Error::Conflict { .. })
        ));
        // Beneath an item is no path of the store (archive N2).
        for to in [Value::Null, Value::Bytes(page(9))] {
            let error = write(
                &archive,
                "pages",
                &Path::from_components(vec![name.clone(), "more".into()]),
                to,
            )
            .unwrap_err();
            assert!(
                matches!(&error, Error::InvalidArgument { message } if message.contains(&format!("pages/{name}/more"))),
                "{error}"
            );
        }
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
