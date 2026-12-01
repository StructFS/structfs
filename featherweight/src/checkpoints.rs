//! Checkpoints in a directory (Isotope spec 16, *Checkpoints are values*):
//! what `fw run --checkpoints DIR` exports when its run ends and `fw
//! restore DIR ID` imports in another process.
//!
//! ```text
//! DIR/checkpoints/<c>.json   a checkpoint value (StructFS Value JSON v1)
//! DIR/pages/sha256_<hex>     a memory page's 65536 bytes
//! DIR/blobs/sha256_<hex>     a definition's or an artifact's bytes
//! ```
//!
//! Everything goes through a management store's paths: the directory is
//! just their values on disk.
//!
//! - **Ids are kept.** A run with `--checkpoints DIR` first imports the
//!   checkpoints already in DIR at their own ids ([`import_all`]), so the
//!   ids it mints continue after them, and an export never writes over a
//!   file: a checkpoint file already there holding the same value is left
//!   alone, one holding another is an error.
//! - **Nothing outside DIR is read.** Only the files a checkpoint's
//!   checked items name are read (`pages/sha256_<hex>`,
//!   `blobs/sha256_<hex>`: no other path can be spelled), each a regular
//!   file (never a symlink, a FIFO or a device) within its size bound,
//!   and every item is verified against its name before it is used — the
//!   definition a restore runs included.
//! - **Items are verified; values are checked.** A page or blob whose
//!   bytes do not hash to its name is refused. A checkpoint value carries
//!   no hash of its own: it is checked strictly (its shape, its
//!   References, its size) as any import is, so an edited value that is
//!   still well formed (another global, another page map) restores as
//!   edited.
//! - **Crash-consistent.** Each file is written to a temporary name,
//!   synced and renamed into place, the items before the value naming
//!   them; an item file found damaged (its bytes not its name's) is
//!   written again.

use std::io::{Read, Write};
use std::path::{Path as FsPath, PathBuf};

use featherweight_runtime::{AssemblyDef, ManagementStore};
use structfs_core_store::{
    Codec, DetachedReader, DetachedWriter, Format, Path, Record, Reference, Value,
};
use structfs_serde_store::MultiCodec;

fn store_path(text: &str) -> Result<Path, String> {
    Path::parse(text).map_err(|e| e.to_string())
}

async fn read(mgmt: &mut ManagementStore, at: &str) -> Result<Option<Value>, String> {
    mgmt.read_detached(&store_path(at)?)
        .await
        .map_err(|e| format!("read {at}: {e}"))?
        .map(|record| {
            record
                .into_value(&MultiCodec::standard())
                .map_err(|e| e.to_string())
        })
        .transpose()
}

async fn write(mgmt: &mut ManagementStore, at: &str, value: Value) -> Result<Path, String> {
    mgmt.write_detached(&store_path(at)?, Record::parsed(value))
        .await
        .map_err(|e| format!("write {at}: {e}"))
}

fn encode(value: &Value) -> Result<Vec<u8>, String> {
    MultiCodec::standard()
        .encode(value, &Format::VALUE_JSON)
        .map(|bytes| bytes.to_vec())
        .map_err(|e| e.to_string())
}

fn decode(bytes: Vec<u8>) -> Result<Value, String> {
    MultiCodec::standard()
        .decode(&bytes.into(), &Format::VALUE_JSON)
        .map_err(|e| e.to_string())
}

/// The most bytes an item file of `collection` may hold, and whether it
/// must hold exactly that many.
fn bound(collection: &str) -> (u64, bool) {
    match collection {
        "pages" => (ManagementStore::PAGE_SIZE, true),
        "blobs" => (ManagementStore::MAX_BLOB_BYTES, false),
        _ => (ManagementStore::MAX_VALUE_BYTES, false),
    }
}

/// Read `file`, a regular file of at most `max` bytes (exactly `max` when
/// `exact`): never through a symlink, never a FIFO or device (opened
/// without blocking, then checked), never more than the bound.
fn read_file(file: &FsPath, max: u64, exact: bool) -> Result<Vec<u8>, String> {
    let shown = || file.display().to_string();
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(file)
        .map_err(|e| format!("{}: {e}", shown()))?
        .file_type()
        .is_symlink()
    {
        return Err(format!("{} is a symlink", shown()));
    }
    let mut opened = options
        .open(file)
        .map_err(|e| format!("{}: {e}", shown()))?;
    let meta = opened.metadata().map_err(|e| format!("{}: {e}", shown()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", shown()));
    }
    if meta.len() > max || (exact && meta.len() != max) {
        return Err(format!(
            "{} holds {} bytes; {} {max}",
            shown(),
            meta.len(),
            if exact {
                "a page is exactly"
            } else {
                "the bound is"
            }
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    Read::by_ref(&mut opened)
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{}: {e}", shown()))?;
    if bytes.len() as u64 > max || (exact && bytes.len() as u64 != max) {
        return Err(format!("{} changed while it was read", shown()));
    }
    Ok(bytes)
}

/// `dir/<collection>`: a directory of its own, never a symlink (out of
/// DIR); `None` when absent.
fn collection(dir: &FsPath, name: &str) -> Result<Option<PathBuf>, String> {
    let at = dir.join(name);
    match std::fs::symlink_metadata(&at) {
        Ok(meta) if meta.is_dir() => Ok(Some(at)),
        Ok(_) => Err(format!("{} is not a directory", at.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", at.display())),
    }
}

/// `dir/<collection>/<name>`, its collection checked.
fn item_file(dir: &FsPath, item: &str) -> Result<PathBuf, String> {
    let (name, file) = item
        .split_once('/')
        .ok_or_else(|| format!("{item} is no item path"))?;
    let at = collection(dir, name)?.ok_or_else(|| format!("{} has no {name}", dir.display()))?;
    Ok(at.join(file))
}

/// An item's bytes from `dir`, verified against its name.
fn read_item(dir: &FsPath, item: &str) -> Result<Vec<u8>, String> {
    let file = item_file(dir, item)?;
    let (collection, _) = item.split_once('/').unwrap_or_default();
    let (max, exact) = bound(collection);
    let bytes = read_file(&file, max, exact)?;
    if ManagementStore::item_path(collection, &bytes).as_deref() != Some(item) {
        return Err(format!("{} does not hold {item}", file.display()));
    }
    Ok(bytes)
}

/// The ids of the checkpoints in `dir`, in order: its `checkpoints/<c>.json`
/// files whose `<c>` is a canonical decimal.
pub fn ids(dir: &FsPath) -> Result<Vec<u64>, String> {
    let Some(at) = collection(dir, "checkpoints")? else {
        return Ok(Vec::new());
    };
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(&at).map_err(|e| format!("{}: {e}", at.display()))? {
        let entry = entry.map_err(|e| format!("{}: {e}", at.display()))?;
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(structfs_core_store::PathComponent::id_of)
        else {
            continue;
        };
        ids.push(id);
    }
    ids.sort_unstable();
    Ok(ids)
}

/// Checkpoint `id`'s value in `dir`, checked as an import checks it, and
/// the items it names (store paths).
pub fn value(dir: &FsPath, id: u64) -> Result<(Value, Vec<String>), String> {
    let at = collection(dir, "checkpoints")?
        .ok_or_else(|| format!("{} holds no checkpoints", dir.display()))?;
    let file = at.join(format!("{id}.json"));
    let value = decode(read_file(&file, ManagementStore::MAX_VALUE_BYTES, false)?)
        .map_err(|e| format!("{}: {e}", file.display()))?;
    let items = ManagementStore::checkpoint_items(&value)
        .map_err(|e| format!("{}: {e}", file.display()))?;
    Ok((value, items))
}

/// The assembly definition checkpoint `id` in `dir` restores: its
/// definition blob, verified against its name before it is parsed.
pub fn definition(dir: &FsPath, id: u64) -> Result<AssemblyDef, String> {
    let (value, _) = value(dir, id)?;
    let link = value
        .get(&structfs_core_store::path!("definition"))
        .and_then(Reference::from_value)
        .ok_or("the checkpoint names no definition")?;
    let bytes = read_item(dir, &link.path)?;
    let text = String::from_utf8(bytes).map_err(|e| e.to_string())?;
    AssemblyDef::from_str(&text).map_err(|e| e.to_string())
}

/// Copy every item `items` names from `dir` into `mgmt`, each written to
/// its own name (so the store checks it too).
async fn import_items(
    mgmt: &mut ManagementStore,
    dir: &FsPath,
    items: &[String],
) -> Result<(), String> {
    for item in items {
        let bytes = read_item(dir, item)?;
        write(mgmt, item, Value::Bytes(bytes)).await?;
    }
    Ok(())
}

/// Import checkpoint `id` from `dir` into `mgmt` with every page and blob
/// it names: at its own id when `keep_id` (`conflict` if taken), else at
/// the store's next. Its id there.
pub async fn import(
    mgmt: &mut ManagementStore,
    dir: &FsPath,
    id: u64,
    keep_id: bool,
) -> Result<u64, String> {
    let (value, items) = value(dir, id)?;
    import_items(mgmt, dir, &items).await?;
    if keep_id {
        mgmt.import_checkpoint(id, value)
            .map_err(|e| format!("checkpoint {id}: {e}"))?;
        return Ok(id);
    }
    let minted = write(mgmt, "checkpoints", value).await?;
    let parts: Vec<&str> = minted.iter().collect();
    match parts.as_slice() {
        ["checkpoints", id] => id.parse().map_err(|_| format!("checkpoint id {id}")),
        _ => Err(format!("an import answered {minted}")),
    }
}

/// Import every checkpoint in `dir` at its own id, in order: the ids a
/// run then mints continue after them. One that cannot be imported (an
/// item damaged or missing, a value malformed) keeps its id all the same
/// — never minted again, its file never overwritten — and is answered
/// with why, so a run can still write into the directory (and, naming a
/// damaged item again, repair it).
pub async fn import_all(
    mgmt: &mut ManagementStore,
    dir: &FsPath,
) -> Result<Vec<(u64, Result<(), String>)>, String> {
    let mut imported = Vec::new();
    for id in ids(dir)? {
        let result = import(mgmt, dir, id, true).await.map(|_| ());
        if result.is_err() {
            mgmt.skip_checkpoint_id(id);
        }
        imported.push((id, result));
    }
    Ok(imported)
}

/// Write `bytes` to `dir/name` crash-consistently: a temporary file in
/// `dir`, synced, renamed into place, and the directory synced.
fn write_atomic(dir: &FsPath, name: &str, bytes: &[u8]) -> Result<(), String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let shown = |at: &FsPath, e: std::io::Error| format!("{}: {e}", at.display());
    let temp = dir.join(format!(
        ".tmp-{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(shown(&temp, e));
    }
    let target = dir.join(name);
    if let Err(e) = std::fs::rename(&temp, &target) {
        let _ = std::fs::remove_file(&temp);
        return Err(shown(&target, e));
    }
    // The rename itself survives a crash once the directory is synced
    // (not every platform can open a directory to sync it).
    if let Ok(handle) = std::fs::File::open(dir) {
        let _ = handle.sync_all();
    }
    Ok(())
}

/// `dir/<name>`, created when absent (a real directory, never a symlink).
fn ensure_collection(dir: &FsPath, name: &str) -> Result<PathBuf, String> {
    if let Some(at) = collection(dir, name)? {
        return Ok(at);
    }
    let at = dir.join(name);
    std::fs::create_dir_all(&at).map_err(|e| format!("{}: {e}", at.display()))?;
    Ok(at)
}

/// Write every checkpoint `mgmt` holds, with the pages and blobs it
/// names, to `dir`; the ids written. An item already there whose bytes
/// are its name's is left alone (a damaged one is written again); a
/// checkpoint file already there holding the same value is left alone,
/// and one holding another is an error — nothing is ever overwritten.
pub async fn export(mgmt: &mut ManagementStore, dir: &FsPath) -> Result<Vec<u64>, String> {
    let Some(Value::Map(listing)) = read(mgmt, "checkpoints").await? else {
        return Ok(Vec::new());
    };
    let mut written = Vec::new();
    for id in listing.keys() {
        let Some(value) = read(mgmt, &format!("checkpoints/{id}")).await? else {
            continue;
        };
        // A pending or failed entry is no checkpoint.
        if value.get(&structfs_core_store::path!("blocks")).is_none() {
            continue;
        }
        let items = ManagementStore::checkpoint_items(&value)
            .map_err(|e| format!("checkpoint {id}: {e}"))?;
        for item in items {
            if read_item(dir, &item).is_ok() {
                continue;
            }
            let Some(Value::Bytes(bytes)) = read(mgmt, &item).await? else {
                return Err(format!("{item} is missing from the store"));
            };
            let (name, file) = item.split_once('/').expect("an item path");
            write_atomic(&ensure_collection(dir, name)?, file, &bytes)?;
        }
        let at = ensure_collection(dir, "checkpoints")?;
        let file = at.join(format!("{id}.json"));
        match std::fs::symlink_metadata(&file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                write_atomic(&at, &format!("{id}.json"), &encode(&value)?)?;
                written.push(id.parse().map_err(|_| format!("checkpoint id {id}"))?);
            }
            _ => {
                let there = read_file(&file, ManagementStore::MAX_VALUE_BYTES, false)
                    .and_then(decode)
                    .map_err(|e| {
                        format!(
                            "{} is there and unreadable, so it is kept: {e}",
                            file.display()
                        )
                    })?;
                if there != value {
                    return Err(format!(
                        "{} holds another checkpoint than this run's {id}: nothing is \
                         overwritten (write to another directory)",
                        file.display()
                    ));
                }
            }
        }
    }
    Ok(written)
}
