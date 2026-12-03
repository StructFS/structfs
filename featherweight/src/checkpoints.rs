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
//! - **Ids are kept.** A run with `--checkpoints DIR` mints its ids past
//!   the highest id DIR holds ([`continue_ids`]), reading none of DIR's
//!   checkpoints; a restore imports only the checkpoint it names, and its
//!   items. Ids past `i64::MAX`, and names that spell no id, are not the
//!   directory's checkpoints. An export never writes over a file: each is
//!   published under a name nothing has (a hard link, which fails if the
//!   name exists; where the filesystem makes no hard links, a check that
//!   the name is free and a rename), and a checkpoint file already there
//!   holding the same value is left alone, one holding another is an
//!   error naming it.
//! - **One writer per directory.** A run writing to DIR holds an
//!   exclusive advisory lock on `DIR/.lock` ([`DirLock`]) from before it
//!   starts; a second `fw` writing there refuses at once.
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
//! - **Crash-consistent.** A checkpoint file is never durable before
//!   every item it names. An export writes its items straight to their
//!   names, then makes them durable together with one barrier, and only
//!   then publishes each checkpoint file: written to a temporary name,
//!   fully synced, hard-linked to its name and its directory synced. The
//!   barrier (`sync`):
//!   - Linux and Android: one `syncfs(2)` of DIR's filesystem (a full
//!     sync of every item and directory where it fails);
//!   - Apple platforms: an `fsync(2)` per item and directory; the single
//!     drive-cache flush is the first checkpoint file's own full sync
//!     (`F_FULLFSYNC`), always issued before its link;
//!   - elsewhere: a full sync per item and of the directories.
//!
//!   A crash, or a killed export, can leave an item torn under its name,
//!   which every reader refuses by its hash. An export reads and hashes
//!   only the items its own checkpoints name (in parallel): one there
//!   that verifies is kept, one that does not is replaced through a
//!   synced temporary file. It reads no other checkpoint's items, so its
//!   cost is what it exports, not what DIR holds; a torn file nothing it
//!   exports names stays, a harmless orphan (an import of whatever names
//!   it refuses it, and an export that names it replaces it). The
//!   temporary files of an export that was killed are removed by the
//!   next.
//!
//!   Where `syncfs` is weaker than an `fsync` per file, a crash can lose
//!   a checkpoint just published: it is refused on restore (an item fails
//!   its hash or is missing), never restored wrong. That is the case for
//!   DIR on FUSE before Linux 5.14, or under a FUSE server without
//!   `FUSE_SYNCFS` (`syncfs` returns without flushing the server); on
//!   kernels before 5.8, where `syncfs` reports no writeback error (an
//!   item's `EIO` goes unseen); and where `DIR/pages` or `DIR/blobs` is a
//!   mount point of another filesystem, which the barrier on DIR does not
//!   cover (on Apple platforms, likewise another device than the
//!   checkpoint file's).
//! - **Imports hash once.** A restore reads and verifies its items on a
//!   few threads and stores each as verified ([`VerifiedItem`]), so no
//!   page is hashed twice.

use std::io::{Read, Write};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use featherweight_runtime::{AssemblyDef, ManagementStore, VerifiedItem};

mod sync;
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
/// without blocking, then checked), never more than the bound. Read into
/// the shared buffer an archive keeps, so storing it copies nothing.
fn read_file(file: &FsPath, max: u64, exact: bool) -> Result<Arc<[u8]>, String> {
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
    // One allocation of the size found (a `TrustedLen` iterator), filled
    // in place; the file must end there.
    let mut bytes: Arc<[u8]> = std::iter::repeat_n(0, meta.len() as usize).collect();
    let buffer = Arc::get_mut(&mut bytes).expect("a buffer of its own");
    let changed = || format!("{} changed while it was read", shown());
    opened.read_exact(buffer).map_err(|e| match e.kind() {
        std::io::ErrorKind::UnexpectedEof => changed(),
        _ => format!("{}: {e}", shown()),
    })?;
    let mut more = [0u8; 1];
    let past = opened
        .read(&mut more)
        .map_err(|e| format!("{}: {e}", shown()))?;
    if past != 0 {
        return Err(changed());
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

/// An item from `dir`, verified against its name (hashed once).
fn verified_item(dir: &FsPath, item: &str) -> Result<VerifiedItem, String> {
    let file = item_file(dir, item)?;
    let (collection, _) = item.split_once('/').unwrap_or_default();
    let (max, exact) = bound(collection);
    let bytes = read_file(&file, max, exact)?;
    VerifiedItem::new(item, bytes)
        .map_err(|e| format!("{} does not hold {item}: {e}", file.display()))
}

/// An item's bytes from `dir`, verified against its name.
fn read_item(dir: &FsPath, item: &str) -> Result<Arc<[u8]>, String> {
    verified_item(dir, item).map(VerifiedItem::into_bytes)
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
        // Any other name (a stray file, an id past the bound) is not a
        // checkpoint of the directory's, and is left alone.
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(structfs_core_store::PathComponent::id_of)
            .filter(|id| *id <= MAX_ID)
        else {
            continue;
        };
        ids.push(id);
    }
    ids.sort_unstable();
    Ok(ids)
}

/// The largest checkpoint id a directory holds: an id past it (up to
/// `u64::MAX`) would leave a store no ids to mint after it.
pub const MAX_ID: u64 = i64::MAX as u64;

/// Checkpoint `id`'s value in `dir`, checked as an import checks it, and
/// the items it names (store paths).
pub fn value(dir: &FsPath, id: u64) -> Result<(Value, Vec<String>), String> {
    if id > MAX_ID {
        return Err(format!("checkpoint ids are at most {MAX_ID}, not {id}"));
    }
    let at = collection(dir, "checkpoints")?
        .ok_or_else(|| format!("{} holds no checkpoints", dir.display()))?;
    let file = at.join(format!("{id}.json"));
    let value = decode(read_file(&file, ManagementStore::MAX_VALUE_BYTES, false)?.to_vec())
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
    let text = String::from_utf8(bytes.to_vec()).map_err(|e| e.to_string())?;
    AssemblyDef::from_str(&text).map_err(|e| e.to_string())
}

/// The most threads an import reads and verifies items on.
const IMPORT_THREADS: usize = 8;

/// Run `each` over `items` on up to [`IMPORT_THREADS`] threads, a
/// contiguous chunk each. Once one fails, the others stop before their
/// next item; the error is the first, in item order, of those found.
fn in_parallel<T: Sync>(
    items: &[T],
    each: impl Fn(&T) -> Result<(), String> + Sync,
) -> Result<(), String> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, IMPORT_THREADS);
    let chunk = items.len().div_ceil(threads).max(1);
    let stop = AtomicBool::new(false);
    let (each, stop) = (&each, &stop);
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(chunk)
            .map(|chunk| {
                scope.spawn(move || {
                    for item in chunk {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        if let Err(e) = each(item) {
                            stop.store(true, Ordering::Relaxed);
                            return Err(e);
                        }
                    }
                    Ok(())
                })
            })
            .collect();
        workers
            .into_iter()
            .try_for_each(|worker| worker.join().expect("a worker thread panicked"))
    })
}

/// Run `work` on the async runtime's blocking threads when there is one,
/// so it holds no worker (a `current_thread` runtime's only one
/// included); inline otherwise.
async fn blocking<R: Send + 'static>(work: impl FnOnce() -> R + Send + 'static) -> R {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => runtime
            .spawn_blocking(work)
            .await
            .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic())),
        Err(_) => work(),
    }
}

/// Copy every item `items` names from `dir` into `mgmt`: read and
/// verified against its name on a few threads (each item hashed once),
/// and stored as verified. The first item that fails, in order, is the
/// error, and the threads stop once one fails.
fn import_items(mgmt: &ManagementStore, dir: &FsPath, items: &[String]) -> Result<(), String> {
    in_parallel(items, |item| {
        mgmt.put_verified(verified_item(dir, item)?)
            .map(|_| ())
            .map_err(|e| format!("write {item}: {e}"))
    })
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
    let (store, from) = (mgmt.clone(), dir.to_path_buf());
    blocking(move || import_items(&store, &from, &items)).await?;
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

/// Make `mgmt` mint its checkpoint ids past every id `dir` holds, without
/// reading any of them: a run's own ids continue after the directory's,
/// whatever it holds. The highest id there, if any.
pub fn continue_ids(mgmt: &ManagementStore, dir: &FsPath) -> Result<Option<u64>, String> {
    let highest = ids(dir)?.into_iter().max();
    if let Some(highest) = highest {
        mgmt.skip_checkpoint_id(highest)
            .map_err(|e| e.to_string())?;
    }
    Ok(highest)
}

/// One writer per directory: an exclusive advisory lock on `DIR/.lock`
/// (created, with DIR, when absent), held while it lives. `fw` takes it
/// before a run that writes checkpoints to DIR starts, so a second `fw`
/// writing there refuses at once instead of minting the same ids; while
/// it is held, every temporary file in DIR is a dead writer's.
pub struct DirLock {
    _file: std::fs::File,
}

impl DirLock {
    /// Take `dir`'s lock without waiting: `Err` naming DIR when another
    /// process holds it (or it cannot be taken).
    pub fn take(dir: &FsPath) -> Result<DirLock, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let at = dir.join(".lock");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&at)
            .map_err(|e| format!("{}: {e}", at.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // SAFETY: flock(2) on a descriptor this function owns.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                let e = std::io::Error::last_os_error();
                return Err(match e.raw_os_error() {
                    Some(libc::EWOULDBLOCK) => format!(
                        "another fw is writing checkpoints to {} (it holds {}); one writer \
                         per directory",
                        dir.display(),
                        at.display()
                    ),
                    _ => format!("{}: {e}", at.display()),
                });
            }
        }
        Ok(DirLock { _file: file })
    }
}

/// The temporary files' prefix: `.tmp-<pid>-<n>-<name>`.
const TEMP_PREFIX: &str = ".tmp-";

/// Write `bytes` to a fresh temporary file in `dir`, fully synced: its
/// path.
fn write_temp(
    dir: &FsPath,
    name: &str,
    bytes: &[u8],
    sys: &mut dyn sync::Sys,
) -> Result<PathBuf, String> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp = dir.join(format!(
        "{TEMP_PREFIX}{}-{}-{name}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let written = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        sys.full_sync(&file, &temp)
    })();
    match written {
        Ok(()) => Ok(temp),
        Err(e) => {
            let _ = std::fs::remove_file(&temp);
            Err(format!("{}: {e}", temp.display()))
        }
    }
}

/// How a no-replace publish ended.
enum Published {
    Written,
    /// Something already had the name: it is untouched.
    Existed,
}

/// Publish `bytes` as `dir/name`, never replacing what is there: written
/// to a temporary file, synced, then hard-linked to its name (which fails
/// if the name exists, atomically), and the temporary name removed.
#[cfg(test)]
fn publish_new(dir: &FsPath, name: &str, bytes: &[u8]) -> Result<Published, String> {
    publish_new_with(dir, name, bytes, &mut Disk::<sync::Os>::default())
}

/// Whether `error` says the filesystem makes no hard links (FAT, exFAT,
/// some network mounts), whichever errno the platform answers with.
fn links_unsupported(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    if matches!(
        error.kind(),
        ErrorKind::Unsupported | ErrorKind::PermissionDenied | ErrorKind::CrossesDevices
    ) {
        return true;
    }
    #[cfg(unix)]
    {
        // Not one pattern: ENOTSUP and EOPNOTSUPP are the same value on
        // Linux, which makes one of them an unreachable pattern there.
        error.raw_os_error().is_some_and(|code| {
            [libc::EPERM, libc::ENOTSUP, libc::EOPNOTSUPP, libc::EXDEV].contains(&code)
        })
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// Publish `bytes` as `dir/name` through `steps`: written to a temporary
/// file and fully synced (always before the link: on Apple platforms this
/// sync is the drive-cache flush the export's barrier relies on), then
/// linked to its name, no-replace. Where the filesystem makes no hard
/// links, it publishes by checking the name is free and renaming the
/// temporary file to it — no-replace too, since the directory's lock
/// ([`DirLock`]) leaves no other writer.
fn publish_new_with(
    dir: &FsPath,
    name: &str,
    bytes: &[u8],
    steps: &mut impl Steps,
) -> Result<Published, String> {
    let temp = write_temp(dir, name, bytes, steps.sys())?;
    let target = dir.join(name);
    let linked = match steps.link(&temp, &target) {
        Err(e) if links_unsupported(&e) => match std::fs::symlink_metadata(&target) {
            Ok(_) => Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists)),
            Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => {
                std::fs::rename(&temp, &target)
            }
            Err(other) => Err(other),
        },
        other => other,
    };
    let _ = std::fs::remove_file(&temp);
    match linked {
        Ok(()) => {
            sync::dir(steps.sys(), dir);
            Ok(Published::Written)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Published::Existed),
        Err(e) => Err(format!("{}: {e}", target.display())),
    }
}

/// Replace a damaged item file `dir/name` with its bytes. Any writer of
/// that name writes the same bytes (the name is their hash), so a rename
/// over it replaces nothing another writer meant.
fn replace_item(
    dir: &FsPath,
    name: &str,
    bytes: &[u8],
    sys: &mut dyn sync::Sys,
) -> Result<(), String> {
    let temp = write_temp(dir, name, bytes, sys)?;
    let target = dir.join(name);
    if let Err(e) = std::fs::rename(&temp, &target) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("{}: {e}", target.display()));
    }
    sync::dir(sys, dir);
    Ok(())
}

/// Remove the temporary files a killed export left in `dir`: only names
/// of this module's own pattern, `.tmp-<pid>-<n>-<name>` with `<name>` an
/// item name or `<c>.json`. Called holding the directory's lock
/// ([`DirLock`]), before this export writes any, so every such file is a
/// dead writer's.
fn sweep_temps(dir: &FsPath, _held: &DirLock) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(rest) = name
            .to_str()
            .and_then(|name| name.strip_prefix(TEMP_PREFIX))
        else {
            continue;
        };
        let mut parts = rest.splitn(3, '-');
        let (Some(pid), Some(n), Some(file)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let ours = n.bytes().all(|b| b.is_ascii_digit())
            && !n.is_empty()
            && (ManagementStore::item_name(file)
                || file
                    .strip_suffix(".json")
                    .and_then(structfs_core_store::PathComponent::id_of)
                    .is_some());
        if ours && !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Which of `items` (the store paths this export names) DIR already
/// holds intact: each one there read and hashed against its name, on a
/// few threads (`hashing`, when given, is told each item as it is
/// hashed). Only these are read — never another checkpoint's items, so
/// an export costs what it exports, not what DIR holds. A torn one is
/// not among them: it is replaced as it is written. Torn files no
/// checkpoint of this export names are left alone, harmless: whatever
/// names one refuses it on import, and an export that names it
/// replaces it.
fn verified_there(
    dir: &FsPath,
    items: &[String],
    hashing: Option<&(dyn Fn(&str) + Sync)>,
) -> std::collections::BTreeSet<String> {
    let verified = std::sync::Mutex::new(std::collections::BTreeSet::new());
    let _ = in_parallel(items, |item| {
        let Ok(file) = item_file(dir, item) else {
            return Ok(());
        };
        let (collection_name, _) = item.split_once('/').unwrap_or_default();
        let (max, exact) = bound(collection_name);
        let Ok(bytes) = read_file(&file, max, exact) else {
            return Ok(());
        };
        if let Some(hashing) = hashing {
            hashing(item);
        }
        if VerifiedItem::new(item, bytes).is_ok() {
            verified
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(item.clone());
        }
        Ok(())
    });
    verified.into_inner().unwrap_or_else(|e| e.into_inner())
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

/// What an export did.
#[derive(Debug, Default)]
pub struct Exported {
    /// The checkpoint ids written.
    pub written: Vec<u64>,
    /// The failed entries found, with their errors: released from the
    /// store once reported.
    pub failed: Vec<(u64, String)>,
}

/// The filesystem steps whose order an export's crash consistency rests
/// on: [`Disk`] takes them; a test records their order. The invariant: a
/// checkpoint file is never durable before every item it names is.
trait Steps {
    /// Write a new item file at its own name (`create_new`, so
    /// `AlreadyExists` when the name is taken), handing its bytes towards
    /// the device as the platform's barrier needs.
    fn write_item(&mut self, file: &FsPath, bytes: &[u8]) -> std::io::Result<()>;
    /// An item file already there, verified, that a checkpoint this export
    /// publishes names: a killed export may have left it unsynced, so the
    /// barrier covers it too.
    fn keep_item(&mut self, file: &FsPath) -> std::io::Result<()>;
    /// Make every item written or kept so far durable, with their names in
    /// `dirs` (DIR and its item collections). Once per export, before any
    /// checkpoint file is published.
    fn barrier(&mut self, dirs: &[PathBuf]) -> std::io::Result<()>;
    /// Publish a synced checkpoint file: a hard link, no-replace.
    fn link(&mut self, from: &FsPath, to: &FsPath) -> std::io::Result<()>;
    /// The syscalls the sync steps issue.
    fn sys(&mut self) -> &mut dyn sync::Sys;
    /// Told each item file as it is hashed (a test counts them).
    fn hashing(&self) -> Option<&(dyn Fn(&str) + Sync)> {
        None
    }
}

/// The platform's [`Steps`], through `S`'s syscalls (the operating
/// system's by default): each item gets its own sync as it is written or
/// kept ([`sync::item`]), and the barrier is [`sync::barrier`].
#[derive(Default)]
struct Disk<S = sync::Os> {
    sys: S,
    /// The items written or kept, for a barrier that syncs each.
    items: Vec<PathBuf>,
}

impl<S: sync::Sys> Steps for Disk<S> {
    fn write_item(&mut self, file: &FsPath, bytes: &[u8]) -> std::io::Result<()> {
        let mut opened = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(file)?;
        let synced = opened
            .write_all(bytes)
            .and_then(|()| sync::item(&mut self.sys, &opened, file));
        if let Err(e) = synced {
            drop(opened);
            let _ = std::fs::remove_file(file);
            return Err(e);
        }
        self.items.push(file.to_path_buf());
        Ok(())
    }

    fn keep_item(&mut self, file: &FsPath) -> std::io::Result<()> {
        if sync::ITEM_SYNCS {
            sync::item(&mut self.sys, &sync::open(file)?, file)?;
        }
        self.items.push(file.to_path_buf());
        Ok(())
    }

    fn barrier(&mut self, dirs: &[PathBuf]) -> std::io::Result<()> {
        sync::barrier(&mut self.sys, &self.items, dirs)
    }

    fn link(&mut self, from: &FsPath, to: &FsPath) -> std::io::Result<()> {
        std::fs::hard_link(from, to)
    }

    fn sys(&mut self) -> &mut dyn sync::Sys {
        &mut self.sys
    }
}

/// Write every checkpoint `mgmt` holds, with the pages and blobs it
/// names, to `dir`, and release the failed entries it finds. An item
/// already there whose bytes are its name's is left alone (a damaged one
/// is written again); a checkpoint file is published only where no file
/// has its name — one already there holding the same value is left alone,
/// and one holding another is an error naming it — so nothing is ever
/// overwritten. It runs holding `dir`'s lock (`held`), the only writer,
/// so the temporary files a killed export left are removed first.
///
/// Items are written straight to their names, and made durable together
/// by one barrier before the first checkpoint file is published (each
/// checkpoint file is synced and published as before): a crash leaves at
/// worst an item torn under its name, which every reader refuses by its
/// hash and the next export writes again, or items no checkpoint names.
pub async fn export(
    mgmt: &mut ManagementStore,
    dir: &FsPath,
    held: &DirLock,
) -> Result<Exported, String> {
    export_with(mgmt, dir, held, &mut Disk::<sync::Os>::default()).await
}

/// [`export`] of checkpoint `id` alone, as soon as it is taken (`fw
/// --control`): what an export does for every checkpoint, done for this
/// one, reading and hashing only its items. A later [`export`] finds its
/// file there, holding the same value, and leaves it alone.
pub async fn export_checkpoint(
    mgmt: &mut ManagementStore,
    dir: &FsPath,
    held: &DirLock,
    id: u64,
) -> Result<Exported, String> {
    export_only_with(mgmt, dir, held, Some(id), &mut Disk::<sync::Os>::default()).await
}

/// [`export`] through `steps`.
async fn export_with(
    mgmt: &mut ManagementStore,
    dir: &FsPath,
    held: &DirLock,
    steps: &mut impl Steps,
) -> Result<Exported, String> {
    export_only_with(mgmt, dir, held, None, steps).await
}

/// [`export_with`] of checkpoint `only`, or of every one.
async fn export_only_with(
    mgmt: &mut ManagementStore,
    dir: &FsPath,
    held: &DirLock,
    only: Option<u64>,
    steps: &mut impl Steps,
) -> Result<Exported, String> {
    let mut exported = Exported::default();
    let Some(Value::Map(mut listing)) = read(mgmt, "checkpoints").await? else {
        return Ok(exported);
    };
    if let Some(only) = only {
        listing.retain(|id, _| id.parse() == Ok(only));
    }
    for collection_name in ["checkpoints", "pages", "blobs"] {
        if let Some(at) = collection(dir, collection_name)? {
            sweep_temps(&at, held);
        }
    }
    // First the checkpoints and the items they name; then every such
    // item, written or (there and verified) kept; then the barrier; then
    // the checkpoint files.
    let mut publish = Vec::new();
    let mut named = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for id in listing.keys() {
        let Some(value) = read(mgmt, &format!("checkpoints/{id}")).await? else {
            continue;
        };
        let number: u64 = id.parse().map_err(|_| format!("checkpoint id {id}"))?;
        // A failed entry is reported and released; a pending one is no
        // checkpoint.
        if let Some(error) = value.get(&structfs_core_store::path!("failed")) {
            let error = match error {
                Value::String(error) => error.clone(),
                other => format!("{other:?}"),
            };
            write(mgmt, &format!("checkpoints/{id}"), Value::Null).await?;
            exported.failed.push((number, error));
            continue;
        }
        if value.get(&structfs_core_store::path!("blocks")).is_none() {
            continue;
        }
        let items = ManagementStore::checkpoint_items(&value)
            .map_err(|e| format!("checkpoint {id}: {e}"))?;
        named.extend(items.into_iter().filter(|item| seen.insert(item.clone())));
        publish.push((id, number, value));
    }
    if publish.is_empty() {
        return Ok(exported);
    }
    // Only the items named here are read and hashed (in parallel).
    let there = verified_there(dir, &named, steps.hashing());
    for item in named {
        let (name, file) = item.split_once('/').expect("an item path");
        let at = ensure_collection(dir, name)?;
        let target = at.join(file);
        let shown = |e: std::io::Error| format!("{}: {e}", target.display());
        if there.contains(&item) {
            steps.keep_item(&target).map_err(shown)?;
            continue;
        }
        let Some(Value::Bytes(bytes)) = read(mgmt, &item).await? else {
            return Err(format!("{item} is missing from the store"));
        };
        match steps.write_item(&target, &bytes) {
            Ok(()) => {}
            // There, and torn or damaged (it did not verify): replaced.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                replace_item(&at, file, &bytes, steps.sys())?;
            }
            Err(e) => return Err(shown(e)),
        }
    }
    let mut dirs = vec![dir.to_path_buf()];
    for name in ["pages", "blobs"] {
        dirs.extend(collection(dir, name)?);
    }
    steps
        .barrier(&dirs)
        .map_err(|e| format!("{}: {e}", dir.display()))?;
    let at = ensure_collection(dir, "checkpoints")?;
    for (id, number, value) in publish {
        let file = at.join(format!("{id}.json"));
        let published = publish_new_with(&at, &format!("{id}.json"), &encode(&value)?, steps)?;
        match published {
            Published::Written => exported.written.push(number),
            Published::Existed => {
                let there = read_file(&file, ManagementStore::MAX_VALUE_BYTES, false)
                    .and_then(|bytes| decode(bytes.to_vec()))
                    .map_err(|e| {
                        format!(
                            "{} is there and unreadable, so it is kept: {e}",
                            file.display()
                        )
                    })?;
                // Equal as Value v1 values: a captured value's Unsigned
                // reads back from the file as Integer.
                if !there.semantic_eq(&value) {
                    return Err(format!(
                        "{} holds another checkpoint than this run's {id}: nothing is \
                         overwritten (write to another directory)",
                        file.display()
                    ));
                }
            }
        }
    }
    Ok(exported)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Archive R2-S3: publishing never replaces a name that exists — two
    /// exports racing for one id leave the first's file as it was — and
    /// leaves no temporary file behind.
    #[test]
    fn a_publish_never_replaces_a_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            publish_new(dir.path(), "3.json", b"first").unwrap(),
            Published::Written
        ));
        assert!(matches!(
            publish_new(dir.path(), "3.json", b"second").unwrap(),
            Published::Existed
        ));
        assert_eq!(std::fs::read(dir.path().join("3.json")).unwrap(), b"first");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, ["3.json"]);
    }

    /// Archive R3-N2: where the filesystem makes no hard links, a publish
    /// checks the name is free and renames — still never replacing.
    #[test]
    fn a_publish_without_hard_links_never_replaces_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut unsupported = NoLinks {
            disk: Disk::default(),
            error: || std::io::Error::from(std::io::ErrorKind::Unsupported),
        };
        assert!(matches!(
            publish_new_with(dir.path(), "3.json", b"first", &mut unsupported).unwrap(),
            Published::Written
        ));
        assert!(matches!(
            publish_new_with(dir.path(), "3.json", b"second", &mut unsupported).unwrap(),
            Published::Existed
        ));
        assert_eq!(std::fs::read(dir.path().join("3.json")).unwrap(), b"first");
        #[cfg(unix)]
        {
            let mut eperm = NoLinks {
                disk: Disk::default(),
                error: || std::io::Error::from_raw_os_error(libc::EPERM),
            };
            assert!(matches!(
                publish_new_with(dir.path(), "4.json", b"x", &mut eperm).unwrap(),
                Published::Written
            ));
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    /// [`Disk`] on a filesystem whose hard links fail with `error`.
    struct NoLinks {
        disk: Disk,
        error: fn() -> std::io::Error,
    }

    impl Steps for NoLinks {
        fn write_item(&mut self, file: &FsPath, bytes: &[u8]) -> std::io::Result<()> {
            self.disk.write_item(file, bytes)
        }
        fn keep_item(&mut self, file: &FsPath) -> std::io::Result<()> {
            self.disk.keep_item(file)
        }
        fn barrier(&mut self, dirs: &[PathBuf]) -> std::io::Result<()> {
            self.disk.barrier(dirs)
        }
        fn link(&mut self, _: &FsPath, _: &FsPath) -> std::io::Result<()> {
            Err((self.error)())
        }
        fn sys(&mut self) -> &mut dyn sync::Sys {
            self.disk.sys()
        }
    }

    /// Archive R3-S2: one writer per directory — a second lock on it is
    /// refused at once, naming it, until the first is dropped.
    #[cfg(unix)]
    #[test]
    fn a_directory_has_one_writer() {
        let dir = tempfile::tempdir().unwrap();
        let first = DirLock::take(dir.path()).unwrap();
        let refused = DirLock::take(dir.path()).err().unwrap();
        assert!(refused.contains("another fw"), "{refused}");
        drop(first);
        DirLock::take(dir.path()).unwrap();
    }

    /// A turn-driven guest wired its own management store: its first turn
    /// checkpoints its instance, its second finishes.
    const SAVER: &str = r#"(module
      (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
      (memory (export "memory") 2)
      (global $n (export "n") (mut i32) (i32.const 0))
      (data (i32.const 1024) "{\22turn\22:{\22unit\22:\22steps\22}}")
      (data (i32.const 1100) "services/manage/instances/self/checkpoints")
      (data (i32.const 1200) "{}")
      (func (export "block_alloc") (param i32) (result i32) (i32.const 65536))
      (func (export "manifest") (param $ret i32) (result i32)
        (i32.store (local.get $ret) (i32.const 1024))
        (i32.store (i32.add (local.get $ret) (i32.const 4)) (i32.const 25))
        (i32.const 0))
      (func (export "turn") (param i64) (result i32)
        (if (i32.eqz (global.get $n)) (then
          (drop (call $write (i32.const 1100) (i32.const 42) (i32.const 1200) (i32.const 2)
            (i32.const 24)))
          (global.set $n (i32.const 1))
          (return (i32.const 0))))
        (i32.const 2)))"#;

    /// A fresh runtime (which spawning through the store needs alive) and
    /// its management store, artifacts read from `dir`.
    fn store(dir: &FsPath) -> (featherweight_runtime::Runtime, ManagementStore) {
        let runtime = featherweight_runtime::Runtime::new(
            featherweight_runtime::RuntimeConfig::new(tokio::runtime::Handle::current()),
        );
        let mgmt = runtime.management_store(dir);
        (runtime, mgmt)
    }

    /// Import checkpoint 0 of `dir` into a fresh management store.
    async fn import_fresh(work: &FsPath, dir: &FsPath) -> Result<u64, String> {
        restored(work, dir).await.map(|_| 0)
    }

    /// A fresh management store holding checkpoint 0 of `dir`, imported at
    /// its own id (as `fw restore` into the directory it reads does), and
    /// its runtime.
    async fn restored(
        work: &FsPath,
        dir: &FsPath,
    ) -> Result<(featherweight_runtime::Runtime, ManagementStore), String> {
        let (runtime, mut fresh) = store(work);
        assert_eq!(import(&mut fresh, dir, 0, true).await?, 0);
        Ok((runtime, fresh))
    }

    /// A management store holding checkpoint 0 of a [`SAVER`] run (and the
    /// runtime it ran in), and the items it names.
    async fn saved(
        work: &FsPath,
    ) -> (featherweight_runtime::Runtime, ManagementStore, Vec<String>) {
        std::fs::write(work.join("c.wasm"), wat::parse_str(SAVER).unwrap()).unwrap();
        let def = AssemblyDef::from_str(
            r#"{"assembly":"saver","blocks":{"c":"c.wasm"},"public":"c",
                "imports":{"manage":"the management store"},
                "wiring":["c:/services/manage -> $manage"]}"#,
        )
        .unwrap();
        let (runtime, mgmt) = store(work);
        let host = mgmt.host_store();
        let mut mgmt = mgmt.with_imports([("manage".to_string(), host)].into());
        write(&mut mgmt, "instances", def.to_value()).await.unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            if let Some(value) = read(&mut mgmt, "checkpoints/0").await.unwrap() {
                if value.get(&structfs_core_store::path!("blocks")).is_some() {
                    let items = ManagementStore::checkpoint_items(&value).unwrap();
                    return (runtime, mgmt, items);
                }
            }
            assert!(std::time::Instant::now() < deadline, "no checkpoint taken");
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// One log of steps and syscalls, in the order they were taken.
    type Log = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    /// The operating system's syscalls, each recorded (`fsync`, `full`,
    /// `syncfs`, and the file's last two path components).
    struct RecordedSys {
        log: Log,
    }

    impl RecordedSys {
        fn note(&self, what: &str, path: &FsPath) {
            self.log
                .lock()
                .unwrap()
                .push(format!("{what} {}", in_dir(path)));
        }
    }

    impl sync::Sys for RecordedSys {
        #[cfg(target_vendor = "apple")]
        fn fsync(&mut self, file: &std::fs::File, path: &FsPath) -> std::io::Result<()> {
            self.note("fsync", path);
            sync::Os.fsync(file, path)
        }
        fn full_sync(&mut self, file: &std::fs::File, path: &FsPath) -> std::io::Result<()> {
            self.note("full", path);
            sync::Os.full_sync(file, path)
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        fn syncfs(&mut self, file: &std::fs::File, path: &FsPath) -> std::io::Result<()> {
            self.note("syncfs", path);
            sync::Os.syncfs(file, path)
        }
    }

    /// [`Disk`], each step recorded (an item or checkpoint file by its
    /// path in DIR, the barrier with the names of the directories it is
    /// handed) in one log with the syscalls it issues.
    struct Recorder {
        disk: Disk<RecordedSys>,
        log: Log,
        /// Notes `hash <item>` for each item file hashed.
        hash: Box<dyn Fn(&str) + Sync>,
    }

    impl Recorder {
        fn new() -> Self {
            let log = Log::default();
            let hashes = log.clone();
            Self {
                disk: Disk {
                    sys: RecordedSys { log: log.clone() },
                    items: Vec::new(),
                },
                log,
                hash: Box::new(move |item| hashes.lock().unwrap().push(format!("hash {item}"))),
            }
        }

        fn note(&self, step: String) {
            self.log.lock().unwrap().push(step);
        }

        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
    }

    fn in_dir(file: &FsPath) -> String {
        let mut parts: Vec<_> = file
            .iter()
            .rev()
            .take(2)
            .map(|part| part.to_string_lossy().into_owned())
            .collect();
        parts.reverse();
        parts.join("/")
    }

    impl Steps for Recorder {
        fn write_item(&mut self, file: &FsPath, bytes: &[u8]) -> std::io::Result<()> {
            self.note(format!("write {}", in_dir(file)));
            self.disk.write_item(file, bytes)
        }
        fn keep_item(&mut self, file: &FsPath) -> std::io::Result<()> {
            self.note(format!("keep {}", in_dir(file)));
            self.disk.keep_item(file)
        }
        fn barrier(&mut self, dirs: &[PathBuf]) -> std::io::Result<()> {
            let names: Vec<_> = dirs
                .iter()
                .map(|dir| dir.file_name().unwrap().to_string_lossy().into_owned())
                .collect();
            self.note(format!("barrier {}", names.join(",")));
            self.disk.barrier(dirs)
        }
        fn link(&mut self, from: &FsPath, to: &FsPath) -> std::io::Result<()> {
            self.note(format!("link {}", in_dir(to)));
            self.disk.link(from, to)
        }
        fn sys(&mut self) -> &mut dyn sync::Sys {
            self.disk.sys()
        }
        fn hashing(&self) -> Option<&(dyn Fn(&str) + Sync)> {
            Some(&*self.hash)
        }
    }

    /// Where `step` is in `log`.
    fn at(log: &[String], step: &str) -> usize {
        log.iter()
            .position(|s| s == step)
            .unwrap_or_else(|| panic!("no {step} in {log:?}"))
    }

    /// The syscall an item gets of its own as it is written or kept, on
    /// this platform (none where the barrier is a `syncfs`).
    fn item_sync() -> Option<&'static str> {
        if cfg!(any(target_os = "linux", target_os = "android")) {
            None
        } else if cfg!(target_vendor = "apple") {
            Some("fsync")
        } else {
            Some("full")
        }
    }

    /// The syscalls the barrier issues on this platform, for DIR (`dir`)
    /// and its `pages` and `blobs`.
    fn barrier_syncs(dir: &FsPath) -> Vec<String> {
        let dirs = [dir.to_path_buf(), dir.join("pages"), dir.join("blobs")];
        if cfg!(any(target_os = "linux", target_os = "android")) {
            vec![format!("syncfs {}", in_dir(dir))]
        } else {
            let how = if cfg!(target_vendor = "apple") {
                "fsync"
            } else {
                "full"
            };
            dirs.iter()
                .map(|at| format!("{how} {}", in_dir(at)))
                .collect()
        }
    }

    /// Check one export's `log` (which `verb`ed every one of `items`) for
    /// the order crash consistency rests on:
    /// - each item is written or kept, and given its own sync, before the
    ///   one barrier, which is handed DIR, `pages` and `blobs`;
    /// - the barrier's syncs follow it;
    /// - the checkpoint file is fully synced under its temporary name (on
    ///   Apple platforms, the drive-cache flush) after them, and only then
    ///   linked to its name.
    fn check_order(log: &[String], items: &[String], verb: &str, dir: &FsPath) {
        let barriers = log.iter().filter(|s| s.starts_with("barrier")).count();
        assert_eq!(barriers, 1, "{log:?}");
        let barrier = at(log, "barrier saved,pages,blobs");
        for item in items {
            let step = at(log, &format!("{verb} {item}"));
            assert!(step < barrier, "{log:?}");
            if let Some(how) = item_sync() {
                let synced = at(log, &format!("{how} {item}"));
                assert!(step < synced && synced < barrier, "{item}: {log:?}");
            }
        }
        let link = at(log, "link checkpoints/0.json");
        let mut last = barrier;
        for sync in barrier_syncs(dir) {
            let synced = at(log, &sync);
            assert!(last < synced, "{sync}: {log:?}");
            last = synced;
        }
        let flushed = log
            .iter()
            .position(|s| s.starts_with("full checkpoints/.tmp-") && s.ends_with("-0.json"))
            .unwrap_or_else(|| panic!("no full sync of the checkpoint file: {log:?}"));
        assert!(last < flushed && flushed < link, "{log:?}");
    }

    /// The export's order, which its crash consistency rests on: every
    /// item a checkpoint names is written (or, already there and
    /// verified, kept) before the one barrier, and the barrier comes
    /// before the checkpoint file is linked to its name. A second export
    /// (a restore's, into the directory it read) and a third (the
    /// capturing store's again, whose values hold `Unsigned` where the
    /// file reads back `Integer`) keep every item, find the checkpoint
    /// file the same value, and order the same way.
    #[tokio::test(flavor = "multi_thread")]
    async fn items_are_durable_before_the_checkpoint_naming_them() {
        let work = tempfile::tempdir().unwrap();
        let (_runtime, mgmt, items) = saved(work.path()).await;
        assert!(!items.is_empty());
        let dir = work.path().join("saved");
        let held = DirLock::take(&dir).unwrap();
        for (round, verb) in [(0, "write"), (1, "keep"), (2, "keep")] {
            let mut steps = Recorder::new();
            let (_runtime, mut from) = if round != 1 {
                (None, mgmt.clone())
            } else {
                let (runtime, again) = restored(work.path(), &dir).await.unwrap();
                (Some(runtime), again)
            };
            let exported = export_with(&mut from, &dir, &held, &mut steps)
                .await
                .unwrap();
            assert_eq!(exported.written, if round == 0 { vec![0] } else { vec![] });
            check_order(&steps.log(), &items, verb, &dir);
        }
    }

    /// A crash mid-export can leave an item torn under its real name —
    /// short, or full length with a stale block — an import refuses it
    /// (by its size, or only by its hash), and the next export writes it
    /// again (through a synced temporary file), after which it imports.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_torn_item_is_refused_then_written_again() {
        let work = tempfile::tempdir().unwrap();
        let (_runtime, mut mgmt, items) = saved(work.path()).await;
        let dir = work.path().join("saved");
        let held = DirLock::take(&dir).unwrap();
        export(&mut mgmt, &dir, &held).await.unwrap();
        // A restore's store, which exports into the directory it read.
        let (_again, mut again) = restored(work.path(), &dir).await.unwrap();
        let page = items.iter().find(|i| i.starts_with("pages/")).unwrap();
        let whole = std::fs::read(dir.join(page)).unwrap();
        // Short (the size was not committed), and full length with its
        // last 4 KiB stale (the size was, a data block was not): only the
        // hash catches the second.
        let mut stale = whole.clone();
        let end = stale.len();
        stale[end - 4096..].fill(0xa5);
        assert_ne!(stale, whole);
        for torn in [whole[..1000].to_vec(), stale] {
            std::fs::write(dir.join(page), &torn).unwrap();
            let refused = import_fresh(work.path(), &dir).await.unwrap_err();
            assert!(refused.contains(page.as_str()), "{refused}");

            let mut steps = Recorder::new();
            export_with(&mut again, &dir, &held, &mut steps)
                .await
                .unwrap();
            assert_eq!(std::fs::read(dir.join(page)).unwrap(), whole);
            let log = steps.log();
            assert!(!log.contains(&format!("keep {page}")), "{log:?}");
            assert_eq!(import_fresh(work.path(), &dir).await.unwrap(), 0);
        }
    }

    /// An import refuses an item whose bytes are not its name's — a
    /// flipped byte in each page and blob in turn — whichever of its
    /// threads reads it, and imports the directory once it is whole.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_import_refuses_an_item_not_its_name() {
        let work = tempfile::tempdir().unwrap();
        let (_runtime, mut mgmt, items) = saved(work.path()).await;
        let dir = work.path().join("saved");
        let held = DirLock::take(&dir).unwrap();
        export(&mut mgmt, &dir, &held).await.unwrap();
        for item in &items {
            let file = dir.join(item);
            let whole = std::fs::read(&file).unwrap();
            let mut flipped = whole.clone();
            flipped[0] ^= 1;
            std::fs::write(&file, &flipped).unwrap();
            let refused = import_fresh(work.path(), &dir).await.unwrap_err();
            assert!(refused.contains("does not hold"), "{item}: {refused}");
            std::fs::write(&file, &whole).unwrap();
        }
        import_fresh(work.path(), &dir).await.unwrap();
    }

    /// An export reads and hashes only the items its checkpoints name:
    /// into a DIR holding another checkpoint's items (and torn files no
    /// checkpoint of it names), it hashes none of them and leaves them as
    /// they are — torn orphans included, which whatever names them
    /// refuses. Into a DIR holding its own items, it hashes exactly those.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_export_hashes_only_the_items_it_names() {
        let work = tempfile::tempdir().unwrap();
        let (_runtime, mgmt, items) = saved(work.path()).await;
        let dir = work.path().join("saved");
        let held = DirLock::take(&dir).unwrap();
        let pages = dir.join("pages");
        std::fs::create_dir_all(&pages).unwrap();
        let page = |byte: u8| {
            let mut page = vec![0u8; ManagementStore::PAGE_SIZE as usize];
            page[7] = byte;
            page
        };
        let name = |bytes: &[u8]| {
            ManagementStore::item_path("pages", bytes)
                .unwrap()
                .strip_prefix("pages/")
                .unwrap()
                .to_string()
        };
        // Another checkpoint's intact pages, and two torn orphans.
        let (other, short, stale) = (page(1), page(2), page(3));
        let others = [
            (name(&other), other.clone()),
            (name(&page(4)), page(4)),
            (name(&short), short[..1000].to_vec()),
            (name(&stale), page(5)),
        ];
        for (file, bytes) in &others {
            std::fs::write(pages.join(file), bytes).unwrap();
        }
        let hashed = |log: &[String]| {
            let mut hashed: Vec<String> = log
                .iter()
                .filter_map(|s| s.strip_prefix("hash ").map(str::to_string))
                .collect();
            hashed.sort();
            hashed
        };

        // None of this export's items is there yet: nothing is hashed.
        let mut steps = Recorder::new();
        export_with(&mut mgmt.clone(), &dir, &held, &mut steps)
            .await
            .unwrap();
        assert_eq!(hashed(&steps.log()), Vec::<String>::new());
        for (file, bytes) in &others {
            assert_eq!(&std::fs::read(pages.join(file)).unwrap(), bytes, "{file}");
        }

        // Its own items there: exactly those are hashed (and kept).
        let mut steps = Recorder::new();
        export_with(&mut mgmt.clone(), &dir, &held, &mut steps)
            .await
            .unwrap();
        let mut expected = items.clone();
        expected.sort();
        assert_eq!(hashed(&steps.log()), expected);
        for (file, bytes) in &others {
            assert_eq!(&std::fs::read(pages.join(file)).unwrap(), bytes, "{file}");
        }
    }

    /// Once one item fails, the other threads stop before their next one
    /// instead of reading and hashing the rest of their chunks.
    #[test]
    fn parallel_work_stops_at_the_first_failure() {
        let done = std::sync::atomic::AtomicUsize::new(0);
        let items: Vec<usize> = (0..800).collect();
        let failed = in_parallel(&items, |item| {
            if *item == 0 {
                return Err("item 0".to_string());
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
            done.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        });
        assert_eq!(failed.unwrap_err(), "item 0");
        let done = done.into_inner();
        assert!(done < 100, "{done} items after the failure");
    }

    /// An import's reading and hashing runs off the async runtime's
    /// workers: on a `current_thread` runtime, another task still runs
    /// while it works (here, the task it waits for).
    #[tokio::test(flavor = "current_thread")]
    async fn blocking_work_leaves_the_runtime_free() {
        let (tx, rx) = std::sync::mpsc::channel();
        tokio::spawn(async move { tx.send(()).unwrap() });
        let waited = blocking(move || rx.recv_timeout(std::time::Duration::from_secs(5))).await;
        assert!(waited.is_ok(), "the other task never ran");
    }

    /// Archive R2-N2, R3-N3: an export (holding the directory's lock, so
    /// it is the only writer) removes every temporary file of its own
    /// pattern a killed export left, whoever left it, and nothing else.
    #[test]
    fn stale_temporary_files_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        let held = DirLock::take(dir.path()).unwrap();
        let item = format!("sha256_{}", "0".repeat(64));
        let stale = [
            format!(".tmp-{}-0-3.json", std::process::id()),
            ".tmp-1-0-3.json".to_string(),
            format!(".tmp-77-12-{item}"),
        ];
        let kept = [
            ".tmp-77-0-notes.txt".to_string(),
            ".tmp-77-x-3.json".to_string(),
            ".tmp-x-0-3.json".to_string(),
            ".tmp-other".to_string(),
            "3.json".to_string(),
        ];
        for name in stale.iter().chain(&kept) {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        sweep_temps(dir.path(), &held);
        for name in &stale {
            assert!(!dir.path().join(name).exists(), "{name} kept");
        }
        for name in &kept {
            assert!(dir.path().join(name).exists(), "{name} removed");
        }
    }
}
