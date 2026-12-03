//! Checkpoints of held instances, and restores from them
//! ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
//! *Checkpoints*).
//!
//! A capture is an action on an instance's holds (`crate::hold`): once its
//! hold is established, each Block with state answers its part at its gate
//! — its memory as content-addressed pages, its mutable globals, its `/iso`
//! state, turns and transcript cursor — and [`assemble`] adds the
//! instance-wide fields and the definition and artifact blobs. Pages are
//! written incrementally: with the Block's `written_pages` hint, only the
//! pages it reports, the pages replies were written into, and pages past
//! the last capture's size are hashed; the rest are the last committed
//! capture's. Verification mode hashes every page and checks the hint.
//!
//! A restore ([`RestorePlan`]) instantiates the checkpoint's definition
//! afresh; each Block with state grows its memory to the captured size,
//! zeroes it, copies the captured pages in and sets its globals before its
//! first turn.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use structfs_core_store::{Error, Path, Reference, Value};

use crate::archive::{name_of, Archive, Kind, Provisional, PAGE_SIZE};

// === Guest-chosen values ===

/// The one key of an envelope: a guest-chosen value held as its Value
/// JSON text.
const ENCODED: &str = "encoded";

/// Whether `value` holds a Reference-shaped map (only `path` and an
/// optional `type`) anywhere.
fn holds_reference(value: &Value) -> bool {
    if Reference::from_value(value).is_some() {
        return true;
    }
    match value {
        Value::Map(map) => map.values().any(holds_reference),
        Value::Array(items) => items.iter().any(holds_reference),
        _ => false,
    }
}

fn is_envelope(value: &Value) -> bool {
    matches!(value, Value::Map(map) if map.len() == 1 && matches!(map.get(ENCODED), Some(Value::String(_))))
}

/// A guest-chosen value (a timer or watch tag, the declared interface, a
/// wake set, a provider's state) as a checkpoint holds it: as is, unless
/// it would put a Reference-shaped map into the checkpoint (a checkpoint's
/// only References are its pages and blobs; spec 16, *What a checkpoint
/// holds*), when it is held as its Value JSON text, `{"encoded": "…"}`.
/// An envelope-shaped value is encoded too, so [`guest_in`] is exact —
/// except that Value JSON carries one NaN, so a NaN payload inside an
/// encoded value comes back as the canonical NaN. A value Value JSON
/// cannot encode (past its depth bound) fails the capture.
pub(crate) fn guest_out(value: Value) -> Result<Value, Error> {
    if !holds_reference(&value) && !is_envelope(&value) {
        return Ok(value);
    }
    use structfs_core_store::Codec;
    let bytes = structfs_serde_store::MultiCodec::standard()
        .encode(&value, &structfs_core_store::Format::VALUE_JSON)
        .map_err(|e| Error::invalid_argument(format!("a guest value cannot be held: {e}")))?;
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|e| Error::invalid_argument(format!("a guest value cannot be held: {e}")))?;
    Ok(Value::Map(BTreeMap::from([(
        ENCODED.to_string(),
        Value::String(text),
    )])))
}

/// The `/iso` fields a Block chooses the contents of, held through
/// [`guest_out`].
pub(crate) const GUEST_ISO_FIELDS: [&str; 4] = ["timers", "watches", "unread", "interface"];

/// The guest's value [`guest_out`] held.
pub(crate) fn guest_in(value: Value) -> Result<Value, Error> {
    if !is_envelope(&value) {
        return Ok(value);
    }
    let Value::Map(map) = value else {
        unreachable!("an envelope is a map")
    };
    let Some(Value::String(text)) = map.get(ENCODED) else {
        unreachable!("an envelope holds text")
    };
    use structfs_core_store::Codec;
    structfs_serde_store::MultiCodec::standard()
        .decode(
            &bytes::Bytes::from(text.clone().into_bytes()),
            &structfs_core_store::Format::VALUE_JSON,
        )
        .map_err(|e| Error::invalid_argument(format!("an encoded guest value: {e}")))
}

// === Capturing ===

/// One capture in progress: the archive it writes to, the provisional
/// references on everything it selected, and — once it ends — whether it
/// committed (a Block's dirty pages are cleared only then).
pub(crate) struct CaptureJob {
    archive: Arc<Archive>,
    guard: Mutex<Option<Provisional>>,
    committed: Mutex<Option<bool>>,
}

impl CaptureJob {
    pub(crate) fn new(archive: &Arc<Archive>) -> Arc<Self> {
        Self::with_guard_of(archive, Provisional::new(archive))
    }

    /// A rollback base's capture: what it puts in the page store is
    /// base-owned (`Archive::release_base_owned`).
    fn for_base(archive: &Arc<Archive>) -> Arc<Self> {
        Self::with_guard_of(archive, Provisional::for_base(archive))
    }

    fn with_guard_of(archive: &Arc<Archive>, guard: Provisional) -> Arc<Self> {
        Arc::new(Self {
            archive: archive.clone(),
            guard: Mutex::new(Some(guard)),
            committed: Mutex::new(None),
        })
    }

    pub(crate) fn archive(&self) -> &Arc<Archive> {
        &self.archive
    }

    fn with_guard<T>(&self, work: impl FnOnce(&mut Provisional) -> T) -> Result<T, Error> {
        let mut guard = self.guard.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(guard) => Ok(work(guard)),
            None => Err(Error::conflict("the capture has already ended")),
        }
    }

    /// Commit the checkpoint `value` as `id`; its provisional references go
    /// with it.
    pub(crate) fn commit(&self, id: u64, value: Value) -> Result<(), Error> {
        let guard = self
            .guard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .ok_or_else(|| Error::conflict("the capture has already ended"))?;
        let result = self.archive.commit(id, value, guard);
        *self.committed.lock().unwrap_or_else(|e| e.into_inner()) = Some(result.is_ok());
        result
    }

    /// A base's capture that failed: its references go, and the pages it
    /// stored that nothing else names with them.
    fn abandon(&self) {
        let guard = self.guard.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(guard) = guard {
            guard.abandon();
        }
    }

    /// Whether it committed: `None` until it ended (and for one that
    /// failed before its commit).
    fn committed(&self) -> bool {
        *self.committed.lock().unwrap_or_else(|e| e.into_inner()) == Some(true)
    }
}

/// The canonical rendering of `value` (sorted keys, no whitespace), as a
/// definition blob holds it.
pub(crate) fn canonical(value: &Value) -> Result<Vec<u8>, Error> {
    let json = structfs_serde_store::value_to_json(value.clone())?;
    serde_json::to_vec(&json).map_err(|e| Error::invalid_argument(e.to_string()))
}

/// The whole checkpoint value: the instance-wide fields, the definition
/// and artifact blobs (written now), and each Block's entry — its `part`
/// when it was asked, `{status: created}` when it has no state yet.
pub(crate) fn assemble(
    job: &CaptureJob,
    info: &crate::hold::InstanceInfo,
    spec: &crate::hold::CaptureSpec,
    parent: Option<u64>,
    blocks: &[(String, crate::hold::Loaded, bool)],
    mut parts: BTreeMap<String, Value>,
) -> Result<Value, Error> {
    let archive = job.archive();
    let definition = canonical(&info.definition)?;
    let definition =
        job.with_guard(|guard| archive.put_selected(Kind::Blob, &definition, guard))??;
    let mut entries = BTreeMap::new();
    for (key, loaded, asked) in blocks {
        let artifact = loaded.artifact.as_ref().ok_or_else(|| {
            Error::conflict(format!(
                "cannot checkpoint: block '{key}' was loaded without its artifact's bytes"
            ))
        })?;
        let artifact =
            job.with_guard(|guard| archive.put_selected(Kind::Blob, artifact, guard))??;
        let mut entry = match (asked, parts.remove(key)) {
            (true, Some(Value::Map(part))) => part,
            _ => BTreeMap::from([("status".to_string(), Value::from("created"))]),
        };
        entry.insert("artifact".to_string(), Kind::Blob.link(&artifact));
        if let Some(key) = &loaded.replay_key {
            entry.insert("replay_key".to_string(), Value::from(key.as_str()));
        }
        if let Some(unit) = &loaded.unit {
            entry.insert("unit".to_string(), Value::from(unit.as_str()));
        }
        // Several units: their names in index order (spec 16, *What a
        // checkpoint holds*); the part's stamp is a map of them.
        if let Some(units) = &loaded.units {
            entry.insert(
                "units".to_string(),
                Value::Array(units.iter().map(|u| Value::from(u.as_str())).collect()),
            );
        }
        entries.insert(key.clone(), Value::Map(entry));
    }
    // Read when the hold was established (`hold::Holds::capture`).
    let scheduler = match info.scheduler_rng {
        Some(rng) => Value::Map(BTreeMap::from([("rng".to_string(), Value::Unsigned(rng))])),
        None => Value::Null,
    };
    let mut value = BTreeMap::from([
        ("definition".to_string(), Kind::Blob.link(&definition)),
        ("instance".to_string(), Value::Unsigned(spec.from)),
        ("determinism".to_string(), info.determinism.clone()),
        ("scheduler".to_string(), scheduler),
        ("blocks".to_string(), Value::Map(entries)),
    ]);
    if let Some(label) = &spec.label {
        value.insert("label".to_string(), Value::from(label.as_str()));
    }
    if let Some(parent) = parent {
        value.insert("parent".to_string(), Value::Unsigned(parent));
    }
    Ok(Value::Map(value))
}

/// A memory image: its size in pages and its non-zero pages by name.
#[derive(Clone, Debug, Default)]
pub(crate) struct Image {
    size: u32,
    pages: BTreeMap<u32, String>,
}

/// A Block's capture state, kept by its driver across captures: the image
/// of the last committed capture, the pages that may have changed since
/// (every `written_pages` report and every page a reply was written into,
/// kept until a capture commits), and the capture whose commit is not yet
/// known.
#[derive(Default)]
pub(crate) struct Tracker {
    last: Option<Image>,
    dirty: BTreeSet<u32>,
    staged: Option<(Arc<CaptureJob>, Image)>,
    /// The rollback base of in-place observations at this boundary (spec
    /// 16): reused by every observation until the Block runs again.
    pub(crate) base: Option<RollbackBase>,
    /// The last rollback base, once the Block ran past it
    /// ([`Self::retire_base`]): the next base is incremental against it,
    /// so an instance never captured pays a full capture once, not at
    /// every pause. It is newer than any capture (a capture drops it).
    previous: Option<RollbackBase>,
    /// The pages rollback bases hashed, in all (a driver counter).
    pub(crate) base_pages_hashed: u64,
    /// The pages in-place observations have rolled back, in all.
    pub(crate) rolled_back: u64,
    /// An ordinary turn a breakpoint trimmed and stopped (spec 16,
    /// *Breakpoints*): its untrimmed targets and the stamp it began at.
    /// Its rest — those targets less what the Block has spent since, steps
    /// included — runs at the release as a continuation, and a capture
    /// holds it as `remainder`.
    pub(crate) owed: Option<(crate::hold::TurnBudget, Option<crate::transcript::Stamp>)>,
}

impl Tracker {
    /// The rest [`Self::owed`] comes to with the Block at `now`; `None`
    /// when nothing is owed or the rest is empty.
    pub(crate) fn rest_owed(
        &self,
        now: Option<&crate::transcript::Stamp>,
        primary: &str,
    ) -> Option<crate::hold::TurnBudget> {
        let (untrimmed, from) = self.owed.as_ref()?;
        untrimmed.rest(from.as_ref()?, now?, primary)
    }
}

impl Tracker {
    /// A restored Block's: the checkpoint's image is the last capture, and
    /// nothing has changed since.
    pub(crate) fn restored(plan: &BlockPlan) -> Self {
        Self {
            last: Some(Image {
                size: plan.size,
                pages: plan.pages.clone(),
            }),
            ..Self::default()
        }
    }

    /// What `written_pages` reported was lost (its bitmap could not be
    /// read after the call reset the guest's tracking): the next capture
    /// hashes every page.
    pub(crate) fn forget(&mut self) {
        self.last = None;
        self.staged = None;
        self.previous = None;
    }

    /// The Block runs again: the base no longer describes it, but is kept
    /// as the next base's starting point, its pages with it (one base's
    /// worth at most, beside the store's checkpoints).
    pub(crate) fn retire_base(&mut self) {
        if let Some(base) = self.base.take() {
            self.previous = Some(base);
        }
    }

    /// A capture called into the guest (its `written_pages` call reset
    /// the tracking a base relies on): neither base describes it, and the
    /// capture is newer than both.
    pub(crate) fn drop_bases(&mut self) {
        self.base = None;
        self.previous = None;
    }

    /// Settle the previous capture: committed, its image is the last and
    /// its dirty pages are clean; failed, they stay dirty.
    fn settle(&mut self) {
        if let Some((job, image)) = self.staged.take() {
            if job.committed() {
                self.last = Some(image);
                self.dirty.clear();
            }
        }
    }
}

// === In-place observation (spec 16, *Inspecting a held instance in place*) ===

/// The image an in-place observation rolls back to: an incremental
/// capture at the boundary, internal and unminted — the last committed
/// capture's image plus every page of the dirty union, written to the page
/// store with provisional references, held until the Block runs again. The
/// previous base, when the Block has run past one since its last capture,
/// stands in for that capture: the image plus the pages written since it.
/// A Block never captured gets a full capture once; a fork's first is its
/// checkpoint's image plus what changed since.
pub(crate) struct RollbackBase {
    job: Arc<CaptureJob>,
    image: Image,
}

impl RollbackBase {
    /// Take the base of `data` (`hint`: what `written_pages` reported now;
    /// `host`: the pages replies were written into since the last capture,
    /// or base). The dirty union is kept: the base commits nothing.
    pub(crate) fn take(
        data: &[u8],
        tracker: &mut Tracker,
        hint: Option<BTreeSet<u32>>,
        host: BTreeSet<u32>,
        archive: &Arc<Archive>,
    ) -> Result<Self, Error> {
        // A capture staged and not yet known to have committed stays
        // staged: the base commits nothing, and must not settle it (which
        // would forget its image while its commit is still on the way).
        let staged = tracker.staged.take();
        let mut previous = tracker.previous.take();
        let taken = loop {
            let job = CaptureJob::for_base(archive);
            let (taken, image) = match &previous {
                // Incremental against the previous base: what
                // `written_pages` and the replies reported since it (the
                // call that took it reset the guest's tracking, and
                // observations since were rolled back to it). The dirty
                // union since the last capture keeps them too.
                Some(previous) => {
                    tracker.dirty.extend(hint.iter().flatten().copied());
                    tracker.dirty.extend(host.iter().copied());
                    let mut since = Tracker {
                        last: Some(previous.image.clone()),
                        ..Tracker::default()
                    };
                    let taken = capture_pages(data, &mut since, hint.clone(), host.clone(), &job);
                    (taken, since.staged.take().map(|(_, image)| image))
                }
                None => {
                    let taken = capture_pages(data, tracker, hint.clone(), host.clone(), &job);
                    (taken, tracker.staged.take().map(|(_, image)| image))
                }
            };
            match taken {
                // The previous base and the pages written since do not fit
                // the archive's quota together: it goes, and the base is
                // taken whole (a full hash, as without it).
                Err(Error::ResourceLimit { .. }) if previous.is_some() => {
                    job.abandon();
                    previous = None;
                }
                Err(error) => {
                    job.abandon();
                    break Err(error);
                }
                Ok((_, counts)) => {
                    // Dropped once the new base selected the pages it shares.
                    drop(previous.take());
                    break Ok((
                        counts,
                        Self {
                            job,
                            image: image.unwrap_or_default(),
                        },
                    ));
                }
            }
        };
        tracker.staged = staged;
        let (counts, base) = taken?;
        tracker.base_pages_hashed += counts.hashed;
        Ok(base)
    }

    /// Page `page`'s bytes in the base; `None` for a zero page.
    fn page(&self, page: u32) -> Result<Option<Arc<[u8]>>, Error> {
        match self.image.pages.get(&page) {
            None => Ok(None),
            Some(name) => self
                .job
                .archive()
                .get(Kind::Page, name)
                .map(Some)
                .ok_or_else(|| {
                    Error::conflict(format!("the rollback base lost page {page} ({name})"))
                }),
        }
    }

    /// Whether `data`'s page `page` differs from the base.
    fn differs(&self, data: &[u8], page: u32) -> Result<bool, Error> {
        let at = page as usize * PAGE_SIZE;
        let now = &data[at..at + PAGE_SIZE];
        Ok(match self.page(page)? {
            Some(bytes) => *now != *bytes,
            None => now.iter().any(|b| *b != 0),
        })
    }

    /// Every page of `data` that differs from the base (O(memory)).
    pub(crate) fn differing(&self, data: &[u8]) -> Result<BTreeSet<u32>, Error> {
        let mut pages = BTreeSet::new();
        for page in 0..(data.len() / PAGE_SIZE) as u32 {
            if page >= self.image.size || self.differs(data, page)? {
                pages.insert(page);
            }
        }
        Ok(pages)
    }

    /// Whether every byte of page `page` that differs from the base lies in
    /// one of `wrote` (the host's own writes, which no hint reports).
    pub(crate) fn only_host_wrote(
        &self,
        data: &[u8],
        page: u32,
        wrote: &[std::ops::Range<usize>],
    ) -> Result<bool, Error> {
        let at = page as usize * PAGE_SIZE;
        let base = self.page(page)?;
        for offset in 0..PAGE_SIZE {
            let then = base.as_ref().map_or(0, |bytes| bytes[offset]);
            if data[at + offset] != then && !wrote.iter().any(|r| r.contains(&(at + offset))) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Put `pages` of `data` back as the base holds them.
    pub(crate) fn restore(&self, data: &mut [u8], pages: &BTreeSet<u32>) -> Result<(), Error> {
        for page in pages {
            if *page >= self.image.size {
                continue;
            }
            let at = *page as usize * PAGE_SIZE;
            let Some(slice) = data.get_mut(at..at + PAGE_SIZE) else {
                continue;
            };
            match self.page(*page)? {
                Some(bytes) => slice.copy_from_slice(&bytes),
                None => slice.fill(0),
            }
        }
        Ok(())
    }
}

/// A base goes with its pages: its provisional references are released,
/// and every page it put in the page store that nothing else names now (no
/// checkpoint, no capture or import in progress) is deleted, so a debugger
/// loop of steps and observations never fills the store (spec 16).
impl Drop for RollbackBase {
    fn drop(&mut self) {
        drop(
            self.job
                .guard
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take(),
        );
        // Only what a base put there (base-owned: an upload, a capture or
        // a checkpoint of the same bytes disowns it) and nothing names now;
        // a page another base still holds goes when that base does.
        for name in self.image.pages.values() {
            self.job.archive().release_base_owned(Kind::Page, name);
        }
    }
}

/// [`capture_pages`] for a Block that may hold rollback bases: when the
/// capture does not fit the archive's quota beside them, they go (the
/// capture is newer than both, which drops them anyway) and it is taken
/// again, with what the first attempt reported kept in the dirty union.
pub(crate) fn capture_beside_bases(
    data: &[u8],
    tracker: &mut Tracker,
    hint: Option<BTreeSet<u32>>,
    host_written: BTreeSet<u32>,
    job: &Arc<CaptureJob>,
) -> Result<(Value, PageCounts), Error> {
    let hinted = hint.is_some();
    match capture_pages(data, tracker, hint, host_written, job) {
        Err(Error::ResourceLimit { .. })
            if tracker.base.is_some() || tracker.previous.is_some() =>
        {
            tracker.drop_bases();
            capture_pages(
                data,
                tracker,
                hinted.then(BTreeSet::new),
                BTreeSet::new(),
                job,
            )
        }
        taken => taken,
    }
}

/// Which pages of a memory of `size` pages a capture hashes: all of them
/// on a first capture, without a hint, or under verification; otherwise
/// those `dirty` names and those past the last capture's size.
pub(crate) fn pages_to_hash(
    size: u32,
    last: Option<&Image>,
    dirty: &BTreeSet<u32>,
    hinted: bool,
    verify: bool,
) -> Vec<u32> {
    match last {
        Some(last) if hinted && !verify => (0..size)
            .filter(|page| dirty.contains(page) || *page >= last.size)
            .collect(),
        _ => (0..size).collect(),
    }
}

/// How a capture of one memory went: pages hashed and pages new to the
/// store (tests read them).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PageCounts {
    pub(crate) hashed: u64,
    pub(crate) stored: u64,
}

/// Capture `memory` as pages (spec 16, *Incremental capture and the
/// trusted hint*). `hint` is what `written_pages` reported now (`None`
/// without the export), `host_written` the pages replies were written
/// into since the last capture. Answers `memory`'s value.
pub(crate) fn capture_pages(
    data: &[u8],
    tracker: &mut Tracker,
    hint: Option<BTreeSet<u32>>,
    host_written: BTreeSet<u32>,
    job: &Arc<CaptureJob>,
) -> Result<(Value, PageCounts), Error> {
    tracker.settle();
    let size = (data.len() / PAGE_SIZE) as u32;
    let hinted = hint.is_some();
    // Lost bits are kept: everything reported since the last commit.
    tracker.dirty.extend(hint.unwrap_or_default());
    tracker.dirty.extend(host_written);
    let verify = job.archive().verifies();
    let hashed: BTreeSet<u32> =
        pages_to_hash(size, tracker.last.as_ref(), &tracker.dirty, hinted, verify)
            .into_iter()
            .collect();
    let mut counts = PageCounts::default();
    let mut pages = BTreeMap::new();
    let bytes = |page: u32| &data[page as usize * PAGE_SIZE..(page as usize + 1) * PAGE_SIZE];
    let changed = |page: u32| match &tracker.last {
        Some(last) => !(hinted && !tracker.dirty.contains(&page) && page < last.size),
        None => true,
    };
    for page in 0..size {
        let previous = tracker
            .last
            .as_ref()
            .and_then(|last| last.pages.get(&page).cloned());
        let name = if hashed.contains(&page) {
            counts.hashed += 1;
            let content = bytes(page);
            let name = (!content.iter().all(|b| *b == 0)).then(|| name_of(content));
            // Verification: a page the hint said was unchanged must be.
            if !changed(page) && name != previous {
                return Err(Error::conflict(format!(
                    "written_pages under-reported page {page}"
                )));
            }
            name
        } else {
            previous
        };
        let Some(name) = name else { continue };
        let reused = !hashed.contains(&page)
            && job.with_guard(|guard| job.archive().select(Kind::Page, &name, guard))?;
        let name = match reused {
            true => name,
            false => {
                // New, or a reused page someone deleted since: hashed and
                // stored again, under the name its bytes have now.
                let content = bytes(page);
                let name = match hashed.contains(&page) {
                    true => name,
                    false => {
                        counts.hashed += 1;
                        if content.iter().all(|b| *b == 0) {
                            continue;
                        }
                        name_of(content)
                    }
                };
                if job.with_guard(|guard| {
                    job.archive().put_hashed_page(name.clone(), content, guard)
                })?? {
                    counts.stored += 1;
                }
                name
            }
        };
        pages.insert(page, name);
    }
    let value = Value::Map(BTreeMap::from([
        ("page_size".to_string(), Value::Unsigned(PAGE_SIZE as u64)),
        ("size".to_string(), Value::Unsigned(u64::from(size))),
        (
            "pages".to_string(),
            Value::Map(
                pages
                    .iter()
                    .map(|(page, name)| (page.to_string(), Kind::Page.link(name)))
                    .collect(),
            ),
        ),
    ]));
    tracker.staged = Some((job.clone(), Image { size, pages }));
    Ok((value, counts))
}

/// A global's value, type-tagged so it is exact (`f32`/`f64` as IEEE
/// bits, `v128` as Bytes); `None` for a reference-typed global, which
/// cannot be captured.
pub(crate) fn global_value(value: &wasmtime::Val) -> Option<Value> {
    let (tag, value) = match value {
        wasmtime::Val::I32(n) => ("i32", Value::Integer(i64::from(*n))),
        wasmtime::Val::I64(n) => ("i64", Value::Integer(*n)),
        wasmtime::Val::F32(bits) => ("f32", Value::Unsigned(u64::from(*bits))),
        wasmtime::Val::F64(bits) => ("f64", Value::Unsigned(*bits)),
        wasmtime::Val::V128(v) => ("v128", Value::Bytes(v.as_u128().to_le_bytes().to_vec())),
        _ => return None,
    };
    Some(Value::Map(BTreeMap::from([(tag.to_string(), value)])))
}

/// The wasm value a captured global's tagged value names.
fn global_of(value: &Value) -> Option<wasmtime::Val> {
    let Value::Map(map) = value else { return None };
    let (tag, value) = map.iter().next()?;
    let unsigned = || match value {
        Value::Unsigned(n) => Some(*n),
        Value::Integer(n) => u64::try_from(*n).ok(),
        _ => None,
    };
    let signed = || match value {
        Value::Integer(n) => Some(*n),
        Value::Unsigned(n) => i64::try_from(*n).ok(),
        _ => None,
    };
    Some(match tag.as_str() {
        "i32" => wasmtime::Val::I32(i32::try_from(signed()?).ok()?),
        "i64" => wasmtime::Val::I64(signed()?),
        "f32" => wasmtime::Val::F32(u32::try_from(unsigned()?).ok()?),
        "f64" => wasmtime::Val::F64(unsigned()?),
        "v128" => match value {
            Value::Bytes(bytes) => {
                let bytes: [u8; 16] = bytes.as_slice().try_into().ok()?;
                wasmtime::Val::V128(u128::from_le_bytes(bytes).into())
            }
            _ => return None,
        },
        _ => return None,
    })
}

/// Every mutable global the instance exports and its value now: what an
/// observation turn puts back (spec 16, *Globals are restored, always*).
pub(crate) fn saved_globals<T>(
    store: &mut wasmtime::Store<T>,
    instance: &wasmtime::Instance,
) -> Vec<(wasmtime::Global, wasmtime::Val)> {
    let globals: Vec<wasmtime::Global> = instance
        .exports(&mut *store)
        .filter_map(|export| export.into_global())
        .collect();
    let mut saved = Vec::new();
    for global in globals {
        if global.ty(&*store).mutability() == wasmtime::Mutability::Var {
            let value = global.get(&mut *store);
            saved.push((global, value));
        }
    }
    saved
}

/// Put [`saved_globals`] back.
pub(crate) fn restore_globals<T>(
    store: &mut wasmtime::Store<T>,
    saved: Vec<(wasmtime::Global, wasmtime::Val)>,
) -> Result<(), Error> {
    for (global, value) in saved {
        global
            .set(&mut *store, value)
            .map_err(|e| Error::conflict(format!("cannot restore a global: {e}")))?;
    }
    Ok(())
}

/// Every mutable global the instance exports, by name, type-tagged.
pub(crate) fn capture_globals<T>(
    store: &mut wasmtime::Store<T>,
    instance: &wasmtime::Instance,
) -> Result<Value, Error> {
    let globals: Vec<(String, wasmtime::Global)> = instance
        .exports(&mut *store)
        .filter_map(|export| {
            let name = export.name().to_string();
            export.into_global().map(|global| (name, global))
        })
        .collect();
    let mut map = BTreeMap::new();
    for (name, global) in globals {
        if global.ty(&*store).mutability() != wasmtime::Mutability::Var {
            continue;
        }
        let value = global.get(&mut *store);
        let value = global_value(&value).ok_or_else(|| {
            Error::conflict(format!(
                "cannot checkpoint: the mutable global '{name}' holds a reference"
            ))
        })?;
        map.insert(name, value);
    }
    Ok(Value::Map(map))
}

// === Restoring ===

/// One Block's state in a checkpoint, as a restore takes it.
#[derive(Clone, Debug)]
pub(crate) struct BlockPlan {
    /// `running`, `idle` or `stopped`.
    pub(crate) status: String,
    pub(crate) size: u32,
    pub(crate) pages: BTreeMap<u32, String>,
    pub(crate) globals: BTreeMap<String, Value>,
    pub(crate) iso: Value,
    pub(crate) wake: Option<Value>,
    /// The fixed instants of the wake set's time wakes.
    pub(crate) wake_after: Option<Vec<Option<i64>>>,
    /// The rest of a split turn: its budget, and its limits.
    pub(crate) remainder: Option<crate::hold::TurnBudget>,
    pub(crate) stamp: Option<crate::transcript::Stamp>,
    /// Every unit the Block declares, in index order (the primary first):
    /// its `units`, or its one `unit`.
    pub(crate) units: Vec<String>,
    /// Its breakpoints (`{set, next, hit?}`), when it had any.
    pub(crate) breakpoints: Option<Value>,
    pub(crate) turns: u64,
    pub(crate) cursor: Option<u64>,
    pub(crate) providers: Vec<(String, Value)>,
    pub(crate) effects: Vec<String>,
    /// The handle id of the instance the checkpoint was taken of (its
    /// `instance`): the instance whose recording a restore's replay
    /// continues, so a recorded management write by that handle was the
    /// Block's own (spec 16, *Sinks*).
    pub(crate) instance: Option<u64>,
}

/// What a restore takes from a checkpoint: each Block's state by its key
/// with any `#n` instance count removed, the archive its pages come from,
/// and the provisional references held on them until every Block has
/// copied them in.
pub(crate) struct RestorePlan {
    pub(crate) blocks: BTreeMap<String, Arc<BlockPlan>>,
    /// Every Block's artifact blob (created ones' too), by base key: what
    /// a restore loads, never the definition's paths.
    pub(crate) artifacts: BTreeMap<String, String>,
    /// Every Block's recorded replay key, by base key.
    pub(crate) replay_keys: BTreeMap<String, Option<String>>,
    /// Every Block's recorded unit declaration (`units`, when it declares
    /// several), by base key.
    pub(crate) units: BTreeMap<String, Option<Vec<String>>>,
    pub(crate) archive: Arc<Archive>,
    pub(crate) guard: Mutex<Option<Provisional>>,
    /// Blocks with state that have not yet copied their pages in.
    remaining: std::sync::atomic::AtomicUsize,
    /// Blocks named in a restore's `replay`: each continues in replay from
    /// its cursor, through this transcript.
    pub(crate) replay: BTreeMap<String, Replay>,
}

/// One Block's entry in a restore's `replay` (spec 16, *Restoring*): the
/// transcript it continues through, and where it hands off live.
#[derive(Clone)]
pub(crate) struct Replay {
    pub(crate) transcript: crate::namespace::HostStore,
    /// `None`: it replays to the transcript's end.
    pub(crate) until: Option<Until>,
}

/// Where a restored Block's replay hands off live: an operation horizon
/// (the transcript's first `n` operations, as a checkpoint's `cursor`
/// counts them), or a point in one of its units (a stamp is one in the
/// primary), landed at as a seek to a unit lands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Until {
    Operations(u64),
    Point(crate::transcript::UnitPoint),
}

impl Until {
    /// `{"operations": n}`, `{"stamp": n}` or `{"unit": u, "at": n}`, `n` a
    /// non-negative integer and `u` a string; any other shape is
    /// `invalid_argument`.
    pub(crate) fn from_value(key: &str, value: &Value) -> Result<Self, Error> {
        let malformed = || {
            Error::invalid_argument(format!(
                "replay.{key}.until is {{\"operations\": n}}, {{\"stamp\": n}} or {{\"unit\": \
                 u, \"at\": n}}, n a non-negative integer"
            ))
        };
        let Value::Map(map) = value else {
            return Err(malformed());
        };
        if map.len() == 2 {
            let (Some(Value::String(unit)), Some(at)) = (map.get("unit"), map.get("at")) else {
                return Err(malformed());
            };
            return Ok(Until::Point(crate::transcript::UnitPoint {
                unit: Some(unit.clone()),
                at: number(Some(at)).ok_or_else(malformed)?,
            }));
        }
        let mut fields = map.iter();
        let (Some((field, n)), None) = (fields.next(), fields.next()) else {
            return Err(malformed());
        };
        let n = number(Some(n)).ok_or_else(malformed)?;
        match field.as_str() {
            "operations" => Ok(Until::Operations(n)),
            "stamp" => Ok(Until::Point(crate::transcript::UnitPoint::stamp(n))),
            _ => Err(malformed()),
        }
    }
}

impl Replay {
    /// A `replay` entry: a transcript name, or `{"transcript": name,
    /// "until"?: …}`. Answers the name and the `until`; any other shape is
    /// `invalid_argument`.
    pub(crate) fn parse(key: &str, value: &Value) -> Result<(String, Option<Until>), Error> {
        let malformed = || {
            Error::invalid_argument(format!(
                "replay.{key} names a transcript by a string, or is {{\"transcript\": name, \
                 \"until\": …}}"
            ))
        };
        match value {
            Value::String(name) => Ok((name.clone(), None)),
            Value::Map(map) => {
                if map.keys().any(|k| k != "transcript" && k != "until") {
                    return Err(malformed());
                }
                let Some(Value::String(name)) = map.get("transcript") else {
                    return Err(malformed());
                };
                let until = map
                    .get("until")
                    .map(|until| Until::from_value(key, until))
                    .transpose()?;
                Ok((name.clone(), until))
            }
            _ => Err(malformed()),
        }
    }

    /// Check `until` against the Block's checkpoint state and the
    /// transcript, before anything runs: before the checkpoint's own
    /// cursor or stamp, or past the transcript's end, is `conflict`.
    pub(crate) async fn check(
        &self,
        key: &str,
        block: Option<&BlockPlan>,
        live: bool,
    ) -> Result<(), Error> {
        // A Block replays on from its checkpoint's cursor: one without a
        // cursor (it was not recording, or it ran live after a landing)
        // has no place in a transcript to continue from.
        if block.is_some_and(|block| block.cursor.is_none()) {
            return Err(Error::conflict(format!(
                "replay.{key}: the checkpoint holds no transcript cursor for that block (its \
                 state is not a point of any transcript), so it cannot continue in replay"
            )));
        }
        let Some(until) = self.until.clone() else {
            return Ok(());
        };
        let refused = |why: String| Error::conflict(format!("replay.{key}.until: {why}"));
        let Some(block) = block else {
            return Err(refused(
                "the checkpoint holds no state of that block, so it starts fresh and replays \
                 nothing"
                    .into(),
            ));
        };
        let lines = crate::transcript::read_log(&self.transcript).await?;
        match until {
            Until::Operations(n) => {
                let cursor = block.cursor.unwrap_or(0);
                if n < cursor {
                    return Err(refused(format!(
                        "operation {n} is before the checkpoint's cursor, operation {cursor}"
                    )));
                }
                let total = crate::transcript::operation_count(&lines)?;
                if n > total {
                    return Err(refused(format!(
                        "operation {n} is past the transcript's end: it holds only {total} \
                         operations"
                    )));
                }
                // An operation horizon is a boundary: inside a recorded
                // turn, the rest of the turn would run live, held or not.
                // A stamp lands inside a turn precisely (it splits it).
                if let Some((before, after)) = crate::transcript::turn_around(&lines, n)? {
                    let after = match after {
                        Some(after) => format!("operation {after}"),
                        None => "none (the transcript ends inside the turn)".to_string(),
                    };
                    return Err(refused(format!(
                        "operation {n} falls inside a recorded turn: the nearest turn \
                         boundaries are operation {before} before it and {after} after it (an \
                         `until` stamp lands inside a turn)"
                    )));
                }
            }
            Until::Point(point) => {
                let n = point.at;
                // A unit the Block does not declare is malformed for it
                // (spec 16, *Restoring*); the primary, named, is the stamp.
                let unit = match point.unit.as_deref() {
                    None => None,
                    // The runtime's own unit needs a virtual clock (spec 16,
                    // *The `time` unit*).
                    Some(unit) if unit == crate::turn::TIME_UNIT && live => {
                        return Err(refused(
                            "the time unit needs a virtual clock, and the checkpoint is live"
                                .into(),
                        ));
                    }
                    Some(unit) if unit == crate::turn::TIME_UNIT => Some(unit),
                    Some(unit) if block.units.first().is_some_and(|p| p == unit) => None,
                    Some(unit) if block.units.iter().any(|u| u == unit) => Some(unit),
                    Some(unit) => {
                        return Err(Error::invalid_argument(format!(
                            "replay.{key}.until: the block declares no unit '{unit}' (it \
                             declares {})",
                            block.units.join(", ")
                        )))
                    }
                };
                let named = match unit {
                    Some(unit) => format!("{unit} {n}"),
                    None => format!("stamp {n}"),
                };
                let primary = block.units.first().map(String::as_str);
                let counter = match unit {
                    // Its clock at the checkpoint.
                    Some(crate::turn::TIME_UNIT) => block
                        .iso
                        .get(&structfs_core_store::path!("clock/monotonic_ns"))
                        .and_then(|ns| number(Some(ns))),
                    _ => block
                        .stamp
                        .as_ref()
                        .and_then(|stamp| stamp.counter(unit, primary)),
                };
                let Some(stamp) = counter else {
                    return Err(refused(
                        "the checkpoint holds no stamp of that block (it exports no \
                         turn_stamp)"
                            .into(),
                    ));
                };
                if n < stamp {
                    return Err(refused(format!(
                        "{named} is before the checkpoint's stamp, {stamp}"
                    )));
                }
                crate::transcript::unit_horizon_in(&lines, unit, n).map_err(|e| match e {
                    Error::Conflict { message } => refused(message),
                    other => other,
                })?;
            }
        }
        Ok(())
    }
}

/// A transcript key without its `#n` instance count.
pub(crate) fn base_key(key: &str) -> &str {
    match key.rsplit_once('#') {
        Some((base, n)) if n.bytes().all(|b| b.is_ascii_digit()) && !n.is_empty() => base,
        _ => key,
    }
}

fn number(value: Option<&Value>) -> Option<u64> {
    match value {
        Some(Value::Unsigned(n)) => Some(*n),
        Some(Value::Integer(n)) => u64::try_from(*n).ok(),
        _ => None,
    }
}

impl BlockPlan {
    /// The state a checkpoint's block entry holds; `None` for one captured
    /// `created` (it starts fresh).
    pub(crate) fn from_entry(key: &str, entry: &Value) -> Result<Option<Self>, Error> {
        let Value::Map(map) = entry else {
            return Err(Error::invalid_argument(format!(
                "the checkpoint's block '{key}' is not a map"
            )));
        };
        let status = match map.get("status") {
            Some(Value::String(status)) => status.clone(),
            _ => {
                return Err(Error::invalid_argument(format!(
                    "the checkpoint's block '{key}' has no status"
                )))
            }
        };
        match status.as_str() {
            "created" => return Ok(None),
            "running" | "idle" | "stopped" => {}
            other => {
                return Err(Error::invalid_argument(format!(
                    "the checkpoint's block '{key}' has the status '{other}'"
                )))
            }
        }
        let bad =
            |what: &str| Error::invalid_argument(format!("the checkpoint's block '{key}': {what}"));
        let memory = match map.get("memory") {
            Some(Value::Map(memory)) => memory,
            _ => return Err(bad("no memory")),
        };
        if number(memory.get("page_size")) != Some(PAGE_SIZE as u64) {
            return Err(bad("memory.page_size is not 65536"));
        }
        let size = number(memory.get("size"))
            .and_then(|size| u32::try_from(size).ok())
            .ok_or_else(|| bad("memory.size is not a page count"))?;
        let mut pages = BTreeMap::new();
        if let Some(Value::Map(map)) = memory.get("pages") {
            for (page, link) in map {
                let index = structfs_core_store::PathComponent::id_of(page)
                    .and_then(|page| u32::try_from(page).ok())
                    .filter(|page| *page < size)
                    .ok_or_else(|| bad("a memory page index is out of range"))?;
                let name = Reference::from_value(link)
                    .and_then(|link| crate::archive::item_of(&link.path))
                    .filter(|(kind, _)| *kind == Kind::Page)
                    .map(|(_, name)| name)
                    .ok_or_else(|| bad("a memory page is not a page Reference"))?;
                pages.insert(index, name);
            }
        }
        let globals = match map.get("globals") {
            Some(Value::Map(globals)) => globals.clone(),
            None => BTreeMap::new(),
            Some(_) => return Err(bad("globals is not a map")),
        };
        let providers = match map.get("providers") {
            Some(Value::Map(providers)) => providers
                .iter()
                .map(|(prefix, state)| Ok((prefix.clone(), guest_in(state.clone())?)))
                .collect::<Result<Vec<_>, Error>>()?,
            _ => Vec::new(),
        };
        // The guest-chosen fields, as the guest chose them.
        let iso = match map.get("iso").cloned() {
            Some(Value::Map(mut iso)) => {
                for key in GUEST_ISO_FIELDS {
                    if let Some(value) = iso.remove(key) {
                        iso.insert(key.to_string(), guest_in(value)?);
                    }
                }
                Value::Map(iso)
            }
            _ => Value::Null,
        };
        let wake = match map.get("wake").cloned().filter(|wake| !wake.is_null()) {
            Some(wake) => Some(guest_in(wake)?),
            None => None,
        };
        let effects = match map.get("effects") {
            Some(Value::Array(effects)) => effects
                .iter()
                .filter_map(|effect| match effect {
                    Value::String(effect) => Some(effect.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        Ok(Some(Self {
            status,
            size,
            pages,
            globals: globals.into_iter().collect(),
            iso,
            wake,
            wake_after: match map.get("wake_after") {
                Some(Value::Array(instants)) => Some(
                    instants
                        .iter()
                        .map(|at| match at {
                            Value::Integer(at) => Some(*at),
                            _ => None,
                        })
                        .collect(),
                ),
                _ => None,
            },
            remainder: map
                .get("remainder")
                .and_then(crate::hold::TurnBudget::from_value),
            stamp: map
                .get("stamp")
                .and_then(crate::transcript::Stamp::from_value),
            units: match (map.get("units"), map.get("unit")) {
                (Some(Value::Array(units)), _) => units
                    .iter()
                    .filter_map(|unit| match unit {
                        Value::String(unit) => Some(unit.clone()),
                        _ => None,
                    })
                    .collect(),
                (_, Some(Value::String(unit))) => vec![unit.clone()],
                _ => Vec::new(),
            },
            breakpoints: map.get("breakpoints").cloned(),
            turns: number(map.get("turns")).unwrap_or(0),
            cursor: number(
                map.get("cursor")
                    .and_then(|cursor| cursor.get(&structfs_core_store::path!("operations"))),
            ),
            providers,
            effects,
            instance: None,
        }))
    }
}

impl RestorePlan {
    /// The plan of the checkpoint `value` (its items already selected on
    /// `guard`).
    pub(crate) fn new(
        value: &Value,
        archive: Arc<Archive>,
        guard: Provisional,
        replay: BTreeMap<String, Replay>,
    ) -> Result<Self, Error> {
        let mut blocks = BTreeMap::new();
        let mut artifacts = BTreeMap::new();
        let mut replay_keys = BTreeMap::new();
        let mut units = BTreeMap::new();
        if let Some(Value::Map(entries)) = value.get(&structfs_core_store::path!("blocks")) {
            for (key, entry) in entries {
                let base = base_key(key).to_string();
                let artifact = entry
                    .get(&structfs_core_store::path!("artifact"))
                    .and_then(Reference::from_value)
                    .and_then(|link| crate::archive::item_of(&link.path))
                    .filter(|(kind, _)| *kind == Kind::Blob)
                    .map(|(_, name)| name)
                    .ok_or_else(|| {
                        Error::invalid_argument(format!(
                            "the checkpoint's block '{key}' names no artifact blob"
                        ))
                    })?;
                artifacts.insert(base.clone(), artifact);
                let replay_key = match entry.get(&structfs_core_store::path!("replay_key")) {
                    Some(Value::String(replay_key)) => Some(replay_key.clone()),
                    _ => None,
                };
                replay_keys.insert(base.clone(), replay_key);
                let declared = match entry.get(&structfs_core_store::path!("units")) {
                    Some(Value::Array(names)) => names
                        .iter()
                        .map(|name| match name {
                            Value::String(name) => Some(name.clone()),
                            _ => None,
                        })
                        .collect(),
                    _ => None,
                };
                units.insert(base.clone(), declared);
                if let Some(mut plan) = BlockPlan::from_entry(key, entry)? {
                    plan.instance = number(value.get(&structfs_core_store::path!("instance")));
                    blocks.insert(base, Arc::new(plan));
                }
            }
        }
        Ok(Self {
            artifacts,
            replay_keys,
            units,
            remaining: std::sync::atomic::AtomicUsize::new(blocks.len()),
            blocks,
            archive,
            guard: Mutex::new(Some(guard)),
            replay,
        })
    }

    /// The state of the Block keyed `key`, if it has one.
    pub(crate) fn block(&self, key: &str) -> Option<Arc<BlockPlan>> {
        self.blocks.get(base_key(key)).cloned()
    }

    /// One Block with state has copied its pages in (or failed to): once
    /// every one has, the provisional references go.
    pub(crate) fn restored(&self) {
        let left = self
            .remaining
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        if left <= 1 {
            self.guard.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }
}

/// A restored Block's memory and globals (spec 16, *Restoring*, 2): grow
/// to the captured size (`resource_limit` past the limit), zero every page
/// not in the map — data-segment pages included — copy each page in, and
/// set every mutable global.
pub(crate) fn restore_into<T>(
    store: &mut wasmtime::Store<T>,
    instance: &wasmtime::Instance,
    memory: &wasmtime::Memory,
    plan: &BlockPlan,
    archive: &Archive,
) -> Result<(), Error> {
    let have = memory.size(&*store);
    let want = u64::from(plan.size);
    if want < have {
        return Err(Error::conflict(format!(
            "the checkpoint's memory ({want} pages) is smaller than the module's initial \
             memory ({have} pages)"
        )));
    }
    if want > have {
        memory.grow(&mut *store, want - have).map_err(|e| {
            Error::resource_limit(format!(
                "cannot grow the restored memory to {want} pages: {e}"
            ))
        })?;
    }
    let data = memory.data_mut(&mut *store);
    data.fill(0);
    for (page, name) in &plan.pages {
        let bytes = archive.get(Kind::Page, name).ok_or_else(|| {
            Error::not_found(Path::from_components(vec!["pages".into(), name.clone()]))
        })?;
        let at = *page as usize * PAGE_SIZE;
        data[at..at + PAGE_SIZE].copy_from_slice(&bytes);
    }
    for (name, value) in &plan.globals {
        let global = instance.get_global(&mut *store, name).ok_or_else(|| {
            Error::conflict(format!("the restored module exports no global '{name}'"))
        })?;
        let value = global_of(value).ok_or_else(|| {
            Error::invalid_argument(format!("the checkpoint's global '{name}' is malformed"))
        })?;
        global
            .set(&mut *store, value)
            .map_err(|e| Error::conflict(format!("cannot set the global '{name}': {e}")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Archive S1: a guest's value is held as is unless it holds a
    /// Reference-shaped map (or looks like an envelope), and comes back
    /// exactly.
    #[test]
    fn guest_values_round_trip_and_hold_no_reference() {
        let link = Reference::new("pages/x").to_value();
        let envelope = Value::Map(BTreeMap::from([("encoded".to_string(), Value::from("7"))]));
        for value in [
            Value::from("plain"),
            Value::Map(BTreeMap::from([("path".to_string(), Value::from(3))])),
            link.clone(),
            Value::Array(vec![Value::Null, link]),
            envelope,
        ] {
            let held = guest_out(value.clone()).unwrap();
            assert!(!holds_reference(&held), "{held:?}");
            assert_eq!(guest_in(held).unwrap(), value);
        }
        assert_eq!(
            guest_out(Value::from("plain")).unwrap(),
            Value::from("plain")
        );
        // Semantics R2-4: a value Value JSON cannot encode (here, past its
        // depth bound) fails, rather than being held as an empty text.
        let mut deep = Reference::new("pages/x").to_value();
        for _ in 0..300 {
            deep = Value::Array(vec![deep]);
        }
        assert!(guest_out(deep).is_err());
    }

    /// The smallest checkpoint value a commit accepts.
    fn committable(archive: &Archive) -> Value {
        let definition = archive.put(Kind::Blob, b"{}", None).unwrap();
        Value::Map(BTreeMap::from([
            ("definition".to_string(), Kind::Blob.link(&definition)),
            (
                "determinism".to_string(),
                Value::Map(BTreeMap::from([("mode".to_string(), Value::from("live"))])),
            ),
            ("blocks".to_string(), Value::Map(BTreeMap::new())),
        ]))
    }

    fn memory(pages: &[(u32, u8)], size: u32) -> Vec<u8> {
        let mut data = vec![0u8; size as usize * PAGE_SIZE];
        // Each page its own content: its index, and `byte`.
        for (page, byte) in pages {
            let at = *page as usize * PAGE_SIZE;
            data[at + 7] = *byte;
            data[at..at + 4].copy_from_slice(&page.to_le_bytes());
        }
        data
    }

    fn page_count(value: &Value) -> usize {
        match value.get(&structfs_core_store::path!("pages")) {
            Some(Value::Map(pages)) => pages.len(),
            _ => 0,
        }
    }

    /// Spec 16's performance rule: with the hint, a capture after 16 pages
    /// changed hashes and stores about 16 pages, not the whole memory.
    #[test]
    fn an_incremental_capture_hashes_only_the_pages_reported() {
        let archive = Archive::new();
        let mut tracker = Tracker::default();
        let size = 1024;
        let mut data = memory(&(0..size).map(|p| (p, 1)).collect::<Vec<_>>(), size);
        let first = CaptureJob::new(&archive);
        let (value, counts) = capture_pages(
            &data,
            &mut tracker,
            Some(BTreeSet::new()),
            BTreeSet::new(),
            &first,
        )
        .unwrap();
        assert_eq!(counts.hashed, u64::from(size), "a first capture hashes all");
        assert_eq!(page_count(&value), size as usize);
        let id = archive.reserve(None).unwrap();
        first.commit(id, committable(&archive)).unwrap();
        // Sixteen pages change.
        let changed: BTreeSet<u32> = (100..116).collect();
        for page in &changed {
            data[*page as usize * PAGE_SIZE + 9] = 2;
        }
        let second = CaptureJob::new(&archive);
        let (value, counts) =
            capture_pages(&data, &mut tracker, Some(changed), BTreeSet::new(), &second).unwrap();
        assert_eq!(counts.hashed, 16);
        assert_eq!(counts.stored, 16);
        assert_eq!(page_count(&value), size as usize);
    }

    /// Review N2: a rollback base taken while a capture's commit is still
    /// on its way leaves that capture staged, so the next capture after it
    /// commits is incremental from it, not from scratch.
    #[test]
    fn a_base_leaves_a_pending_capture_staged() {
        let archive = Archive::new();
        let mut tracker = Tracker::default();
        let size = 64;
        let data = memory(&(0..size).map(|p| (p, 1)).collect::<Vec<_>>(), size);
        let first = CaptureJob::new(&archive);
        capture_pages(
            &data,
            &mut tracker,
            Some(BTreeSet::new()),
            BTreeSet::new(),
            &first,
        )
        .unwrap();
        // An observation's base, before the capture has committed.
        let base = RollbackBase::take(
            &data,
            &mut tracker,
            Some(BTreeSet::new()),
            BTreeSet::new(),
            &archive,
        )
        .unwrap();
        drop(base);
        let id = archive.reserve(None).unwrap();
        first.commit(id, committable(&archive)).unwrap();
        let second = CaptureJob::new(&archive);
        let (_, counts) = capture_pages(
            &data,
            &mut tracker,
            Some(BTreeSet::from([3])),
            BTreeSet::new(),
            &second,
        )
        .unwrap();
        assert_eq!(counts.hashed, 1, "the committed capture was forgotten");
    }

    /// Review round 1, finding 2: the kept base never makes a later base
    /// or capture fail on the archive's quota. With room for twelve pages,
    /// an eight-page memory rewritten whole after its first base fits
    /// beside it only as a whole: the next base drops the previous and is
    /// taken again in full (what the failed attempt stored goes with it),
    /// and so does a capture beside a kept base.
    #[test]
    fn a_kept_base_gives_way_to_the_quota() {
        let size = 8;
        let pages = |byte: u8| memory(&(0..size).map(|p| (p, byte)).collect::<Vec<_>>(), size);
        let all = || Some((0..size).collect::<BTreeSet<u32>>());
        let quota = |archive: &Arc<Archive>| {
            archive.set_limits(|limits| limits.quota = 12 * PAGE_SIZE as u64);
        };

        // A base after a base.
        let archive = Archive::new();
        quota(&archive);
        let mut tracker = Tracker::default();
        let base =
            RollbackBase::take(&pages(1), &mut tracker, all(), BTreeSet::new(), &archive).unwrap();
        tracker.base = Some(base);
        tracker.retire_base();
        let base = RollbackBase::take(&pages(2), &mut tracker, all(), BTreeSet::new(), &archive)
            .expect("taken whole once the previous base went");
        assert_eq!(archive.names(Kind::Page).len(), size as usize);
        assert_eq!(tracker.base_pages_hashed, 2 * u64::from(size));
        drop(base);
        assert!(archive.names(Kind::Page).is_empty());

        // A capture beside a kept base.
        let archive = Archive::new();
        quota(&archive);
        let mut tracker = Tracker::default();
        let base =
            RollbackBase::take(&pages(1), &mut tracker, all(), BTreeSet::new(), &archive).unwrap();
        tracker.base = Some(base);
        tracker.retire_base();
        let job = CaptureJob::new(&archive);
        let (value, _) =
            capture_beside_bases(&pages(3), &mut tracker, all(), BTreeSet::new(), &job)
                .expect("the capture fits once the base went");
        assert_eq!(page_count(&value), size as usize);
        assert!(tracker.previous.is_none());
        // Without the retry, it does not fit.
        let archive = Archive::new();
        quota(&archive);
        let mut tracker = Tracker::default();
        let base =
            RollbackBase::take(&pages(1), &mut tracker, all(), BTreeSet::new(), &archive).unwrap();
        tracker.base = Some(base);
        tracker.retire_base();
        let job = CaptureJob::new(&archive);
        assert!(matches!(
            capture_pages(&pages(3), &mut tracker, all(), BTreeSet::new(), &job),
            Err(Error::ResourceLimit { .. })
        ));
    }

    #[test]
    fn verification_catches_an_under_reporting_hint() {
        let archive = Archive::new();
        archive.set_verify(true);
        let mut tracker = Tracker::default();
        let mut data = memory(&[(0, 1), (1, 1)], 4);
        let first = CaptureJob::new(&archive);
        capture_pages(
            &data,
            &mut tracker,
            Some(BTreeSet::new()),
            BTreeSet::new(),
            &first,
        )
        .unwrap();
        let id = archive.reserve(None).unwrap();
        first.commit(id, committable(&archive)).unwrap();
        data[PAGE_SIZE + 3] = 9;
        let second = CaptureJob::new(&archive);
        let error = capture_pages(
            &data,
            &mut tracker,
            Some(BTreeSet::new()),
            BTreeSet::new(),
            &second,
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("under-reported page 1"),
            "{error}"
        );
        // The host's own writes count without the hint's help.
        let third = CaptureJob::new(&archive);
        capture_pages(
            &data,
            &mut tracker,
            Some(BTreeSet::new()),
            BTreeSet::from([1]),
            &third,
        )
        .unwrap();
    }

    #[test]
    fn a_failed_capture_loses_no_dirty_page() {
        let archive = Archive::new();
        archive.set_verify(true);
        let mut tracker = Tracker::default();
        let mut data = memory(&[(0, 1)], 2);
        let first = CaptureJob::new(&archive);
        capture_pages(
            &data,
            &mut tracker,
            Some(BTreeSet::new()),
            BTreeSet::new(),
            &first,
        )
        .unwrap();
        let id = archive.reserve(None).unwrap();
        first.commit(id, committable(&archive)).unwrap();
        data[9] = 3;
        // Reported, but the capture never commits.
        let failed = CaptureJob::new(&archive);
        capture_pages(
            &data,
            &mut tracker,
            Some(BTreeSet::from([0])),
            BTreeSet::new(),
            &failed,
        )
        .unwrap();
        drop(failed);
        // The next hint is empty: the lost bit is kept, so verification passes.
        let next = CaptureJob::new(&archive);
        capture_pages(
            &data,
            &mut tracker,
            Some(BTreeSet::new()),
            BTreeSet::new(),
            &next,
        )
        .unwrap();
    }

    /// Semantics F9: a page the last capture named, deleted since, is
    /// stored again under the name its bytes have now — never named in the
    /// map by a page the store does not hold. F8: a capture whose hint was
    /// lost hashes every page.
    #[test]
    fn a_page_stored_again_is_named_by_its_bytes() {
        let archive = Archive::new();
        let mut tracker = Tracker::default();
        let mut data = memory(&[(0, 1), (1, 1)], 2);
        let first = CaptureJob::new(&archive);
        capture_pages(
            &data,
            &mut tracker,
            Some(BTreeSet::new()),
            BTreeSet::new(),
            &first,
        )
        .unwrap();
        let id = archive.reserve(None).unwrap();
        first.commit(id, committable(&archive)).unwrap();
        // Page 1 changes; the hint (dishonestly) omits it; its stored copy
        // is deleted.
        data[PAGE_SIZE + 9] = 7;
        for name in archive.names(Kind::Page) {
            archive.delete(Kind::Page, &name).unwrap();
        }
        let second = CaptureJob::new(&archive);
        let (value, _) = capture_pages(
            &data,
            &mut tracker,
            Some(BTreeSet::new()),
            BTreeSet::new(),
            &second,
        )
        .unwrap();
        let Some(Value::Map(pages)) = value.get(&structfs_core_store::path!("pages")) else {
            panic!("{value:?}")
        };
        for link in pages.values() {
            let (_, name) =
                crate::archive::item_of(&Reference::from_value(link).unwrap().path).unwrap();
            assert!(
                archive.get(Kind::Page, &name).is_some(),
                "{name} not stored"
            );
        }
        // A lost hint: everything is hashed.
        tracker.forget();
        let third = CaptureJob::new(&archive);
        let (_, counts) = capture_pages(
            &data,
            &mut tracker,
            Some(BTreeSet::new()),
            BTreeSet::new(),
            &third,
        )
        .unwrap();
        assert_eq!(counts.hashed, 2);
    }

    #[test]
    fn globals_round_trip_exactly() {
        for value in [
            wasmtime::Val::I32(-5),
            wasmtime::Val::I64(i64::MIN),
            wasmtime::Val::F32(0x7fc0_0001),
            wasmtime::Val::F64(0x7ff8_0000_0000_0001),
            wasmtime::Val::V128(0x0102_0304_u128.into()),
        ] {
            let tagged = global_value(&value).unwrap();
            let back = global_of(&tagged).unwrap();
            assert_eq!(format!("{value:?}"), format!("{back:?}"));
        }
        assert_eq!(base_key("held/c#2"), "held/c");
        assert_eq!(base_key("held/c"), "held/c");
        assert_eq!(base_key("held/c#x"), "held/c#x");
    }
}
