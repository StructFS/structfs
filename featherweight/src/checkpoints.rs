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
//!   names, then makes them durable together with one barrier (Linux:
//!   one `syncfs`; macOS: an `fsync` per item and directory, then one
//!   drive-cache flush; elsewhere a full sync per item), and only then
//!   publishes each checkpoint file: written to a temporary name, synced,
//!   hard-linked to its name and its directory synced. A crash can leave
//!   an item torn under its name, which every reader refuses by its hash
//!   and the next export writes again; an item file found damaged (its
//!   bytes not its name's) is replaced through a synced temporary file,
//!   and the temporary files of an export that was killed are removed by
//!   the next.
//! - **Imports hash once.** A restore reads and verifies its items on a
//!   few threads and stores each as verified ([`VerifiedItem`]), so no
//!   page is hashed twice.

use std::io::{Read, Write};
use std::path::{Path as FsPath, PathBuf};

use featherweight_runtime::{AssemblyDef, ManagementStore, VerifiedItem};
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
fn read_item(dir: &FsPath, item: &str) -> Result<Vec<u8>, String> {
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

/// The most threads an import reads and verifies items on.
const IMPORT_THREADS: usize = 8;

/// Copy every item `items` names from `dir` into `mgmt`: read and
/// verified against its name on a few threads (each item hashed once),
/// and stored as verified. The first item that fails, in order, is the
/// error.
fn import_items(mgmt: &ManagementStore, dir: &FsPath, items: &[String]) -> Result<(), String> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .clamp(1, IMPORT_THREADS);
    let chunk = items.len().div_ceil(threads).max(1);
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(chunk)
            .map(|chunk| {
                scope.spawn(move || {
                    for item in chunk {
                        mgmt.put_verified(verified_item(dir, item)?)
                            .map_err(|e| format!("write {item}: {e}"))?;
                    }
                    Ok::<(), String>(())
                })
            })
            .collect();
        workers
            .into_iter()
            .try_for_each(|worker| worker.join().expect("an import thread panicked"))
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
    import_items(mgmt, dir, &items)?;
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

/// Write `bytes` to a fresh temporary file in `dir`, synced: its path.
fn write_temp(dir: &FsPath, name: &str, bytes: &[u8]) -> Result<PathBuf, String> {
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
        file.sync_all()
    })();
    match written {
        Ok(()) => Ok(temp),
        Err(e) => {
            let _ = std::fs::remove_file(&temp);
            Err(format!("{}: {e}", temp.display()))
        }
    }
}

/// Sync `dir`, so the names published in it survive a crash (not every
/// platform can open a directory to sync it).
fn sync_dir(dir: &FsPath) {
    if let Ok(handle) = std::fs::File::open(dir) {
        let _ = handle.sync_all();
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
    publish_new_with(dir, name, bytes, |from, to| std::fs::hard_link(from, to))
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
        matches!(
            error.raw_os_error(),
            Some(libc::EPERM | libc::ENOTSUP | libc::EOPNOTSUPP | libc::EXDEV)
        )
    }
    #[cfg(not(unix))]
    {
        false
    }
}

/// [`publish_new`] through `link`. Where the filesystem makes no hard
/// links, it publishes by checking the name is free and renaming the
/// temporary file to it — no-replace too, since the directory's lock
/// ([`DirLock`]) leaves no other writer.
fn publish_new_with(
    dir: &FsPath,
    name: &str,
    bytes: &[u8],
    mut link: impl FnMut(&FsPath, &FsPath) -> std::io::Result<()>,
) -> Result<Published, String> {
    let temp = write_temp(dir, name, bytes)?;
    let target = dir.join(name);
    let linked = match link(&temp, &target) {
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
            sync_dir(dir);
            Ok(Published::Written)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(Published::Existed),
        Err(e) => Err(format!("{}: {e}", target.display())),
    }
}

/// Replace a damaged item file `dir/name` with its bytes. Any writer of
/// that name writes the same bytes (the name is their hash), so a rename
/// over it replaces nothing another writer meant.
fn replace_item(dir: &FsPath, name: &str, bytes: &[u8]) -> Result<(), String> {
    let temp = write_temp(dir, name, bytes)?;
    let target = dir.join(name);
    if let Err(e) = std::fs::rename(&temp, &target) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("{}: {e}", target.display()));
    }
    sync_dir(dir);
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
}

/// The platform's [`Steps`]:
/// - Linux: items are written with no flush; the barrier is one
///   `syncfs(2)` of DIR's filesystem (falling back to an fsync of every
///   item and directory where it fails).
/// - macOS: each item is `fsync(2)`ed as it is written (handing its bytes
///   to the drive, without std's per-file F_FULLFSYNC); the barrier
///   fsyncs the directories, then flushes the drive's cache once
///   (F_FULLFSYNC).
/// - Elsewhere: each item is fully synced as it is written, and the
///   barrier syncs the directories.
#[derive(Default)]
struct Disk {
    /// The items written or kept, for Linux's fallback.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    items: Vec<PathBuf>,
}

/// `fsync(2)`: on macOS this hands `file`'s written bytes to the drive
/// without flushing the drive's cache (std's `sync_all` is F_FULLFSYNC
/// there, which does both).
#[cfg(target_os = "macos")]
fn fsync(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: fsync(2) on a descriptor `file` owns.
    if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Sync an item file written earlier, or this export's, per platform.
fn sync_item(file: &std::fs::File) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let _ = file;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        fsync(file)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        file.sync_all()
    }
}

impl Steps for Disk {
    fn write_item(&mut self, file: &FsPath, bytes: &[u8]) -> std::io::Result<()> {
        let mut opened = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(file)?;
        if let Err(e) = opened.write_all(bytes).and_then(|()| sync_item(&opened)) {
            drop(opened);
            let _ = std::fs::remove_file(file);
            return Err(e);
        }
        self.items.push(file.to_path_buf());
        Ok(())
    }

    fn keep_item(&mut self, file: &FsPath) -> std::io::Result<()> {
        #[cfg(not(target_os = "linux"))]
        {
            let mut options = std::fs::OpenOptions::new();
            // fsync(2) takes a read-only descriptor; Windows' flush wants
            // a writable one.
            options.read(true).write(cfg!(not(unix)));
            sync_item(&options.open(file)?)?;
        }
        self.items.push(file.to_path_buf());
        Ok(())
    }

    fn barrier(&mut self, dirs: &[PathBuf]) -> std::io::Result<()> {
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::io::AsRawFd;
            let Some(root) = dirs.first() else {
                return Ok(());
            };
            let handle = std::fs::File::open(root)?;
            // SAFETY: syncfs(2) on a descriptor `handle` owns.
            if unsafe { libc::syncfs(handle.as_raw_fd()) } == 0 {
                return Ok(());
            }
            for file in self.items.iter().chain(dirs) {
                std::fs::File::open(file)?.sync_all()?;
            }
            Ok(())
        }
        #[cfg(target_os = "macos")]
        {
            for at in dirs {
                fsync(&std::fs::File::open(at)?)?;
            }
            match dirs.first() {
                // F_FULLFSYNC: the drive's cache, flushed once.
                Some(root) => std::fs::File::open(root)?.sync_all(),
                None => Ok(()),
            }
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        {
            for at in dirs {
                sync_dir(at);
            }
            Ok(())
        }
    }

    fn link(&mut self, from: &FsPath, to: &FsPath) -> std::io::Result<()> {
        std::fs::hard_link(from, to)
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
    export_with(mgmt, dir, held, &mut Disk::default()).await
}

/// [`export`] through `steps`.
async fn export_with(
    mgmt: &mut ManagementStore,
    dir: &FsPath,
    held: &DirLock,
    steps: &mut impl Steps,
) -> Result<Exported, String> {
    let mut exported = Exported::default();
    let Some(Value::Map(listing)) = read(mgmt, "checkpoints").await? else {
        return Ok(exported);
    };
    for collection_name in ["checkpoints", "pages", "blobs"] {
        if let Some(at) = collection(dir, collection_name)? {
            sweep_temps(&at, held);
        }
    }
    // First every item of every checkpoint, then the barrier, then the
    // checkpoint files.
    let mut publish = Vec::new();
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
        for item in items {
            if !seen.insert(item.clone()) {
                continue;
            }
            let (name, file) = item.split_once('/').expect("an item path");
            let at = ensure_collection(dir, name)?;
            let target = at.join(file);
            let shown = |e: std::io::Error| format!("{}: {e}", target.display());
            if read_item(dir, &item).is_ok() {
                steps.keep_item(&target).map_err(shown)?;
                continue;
            }
            let Some(Value::Bytes(bytes)) = read(mgmt, &item).await? else {
                return Err(format!("{item} is missing from the store"));
            };
            match steps.write_item(&target, &bytes) {
                Ok(()) => {}
                // There, and damaged (it did not verify): written again.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    replace_item(&at, file, &bytes)?;
                }
                Err(e) => return Err(shown(e)),
            }
        }
        publish.push((id, number, value));
    }
    if publish.is_empty() {
        return Ok(exported);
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
        let published = publish_new_with(&at, &format!("{id}.json"), &encode(&value)?, |a, b| {
            steps.link(a, b)
        })?;
        match published {
            Published::Written => exported.written.push(number),
            Published::Existed => {
                let there = read_file(&file, ManagementStore::MAX_VALUE_BYTES, false)
                    .and_then(decode)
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
        let unsupported =
            |_: &FsPath, _: &FsPath| Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
        assert!(matches!(
            publish_new_with(dir.path(), "3.json", b"first", unsupported).unwrap(),
            Published::Written
        ));
        assert!(matches!(
            publish_new_with(dir.path(), "3.json", b"second", unsupported).unwrap(),
            Published::Existed
        ));
        assert_eq!(std::fs::read(dir.path().join("3.json")).unwrap(), b"first");
        #[cfg(unix)]
        {
            let eperm =
                |_: &FsPath, _: &FsPath| Err(std::io::Error::from_raw_os_error(libc::EPERM));
            assert!(matches!(
                publish_new_with(dir.path(), "4.json", b"x", eperm).unwrap(),
                Published::Written
            ));
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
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

    /// [`Disk`], each step recorded (an item or checkpoint file by its
    /// path in DIR).
    #[derive(Default)]
    struct Recorder {
        disk: Disk,
        log: Vec<String>,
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
            self.log.push(format!("write {}", in_dir(file)));
            self.disk.write_item(file, bytes)
        }
        fn keep_item(&mut self, file: &FsPath) -> std::io::Result<()> {
            self.log.push(format!("keep {}", in_dir(file)));
            self.disk.keep_item(file)
        }
        fn barrier(&mut self, dirs: &[PathBuf]) -> std::io::Result<()> {
            self.log.push("barrier".to_string());
            self.disk.barrier(dirs)
        }
        fn link(&mut self, from: &FsPath, to: &FsPath) -> std::io::Result<()> {
            self.log.push(format!("link {}", in_dir(to)));
            self.disk.link(from, to)
        }
    }

    /// Where `step` is in `log`.
    fn at(log: &[String], step: &str) -> usize {
        log.iter()
            .position(|s| s == step)
            .unwrap_or_else(|| panic!("no {step} in {log:?}"))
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
            let mut steps = Recorder::default();
            let (_runtime, mut from) = if round != 1 {
                (None, mgmt.clone())
            } else {
                let (runtime, again) = restored(work.path(), &dir).await.unwrap();
                (Some(runtime), again)
            };
            let exported = export_with(&mut from, &dir, &held, &mut steps)
                .await
                .unwrap();
            let log = steps.log;
            assert_eq!(exported.written, if round == 0 { vec![0] } else { vec![] });
            assert_eq!(log.iter().filter(|s| *s == "barrier").count(), 1, "{log:?}");
            let barrier = at(&log, "barrier");
            for item in &items {
                assert!(at(&log, &format!("{verb} {item}")) < barrier, "{log:?}");
            }
            assert_eq!(barrier, items.len(), "{log:?}");
            assert!(at(&log, "link checkpoints/0.json") > barrier, "{log:?}");
        }
    }

    /// A crash mid-export can leave an item torn under its real name: an
    /// import refuses it by its hash, and the next export writes it again
    /// (through a synced temporary file), after which it imports.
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
        std::fs::write(dir.join(page), &whole[..1000]).unwrap();

        let refused = import_fresh(work.path(), &dir).await.unwrap_err();
        assert!(refused.contains(page.as_str()), "{refused}");

        let mut steps = Recorder::default();
        export_with(&mut again, &dir, &held, &mut steps)
            .await
            .unwrap();
        assert_eq!(std::fs::read(dir.join(page)).unwrap(), whole);
        assert!(
            !steps.log.contains(&format!("keep {page}")),
            "{:?}",
            steps.log
        );
        assert_eq!(import_fresh(work.path(), &dir).await.unwrap(), 0);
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
