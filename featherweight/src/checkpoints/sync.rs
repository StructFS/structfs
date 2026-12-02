//! How an export makes its files durable, per platform: the syscalls
//! ([`Sys`], [`Os`]) and the policy issuing them ([`item`], [`barrier`],
//! [`dir`]). It uses only `std` and `libc`, so it can be checked for any
//! target on its own.
//!
//! - Linux and Android: an item gets no sync of its own; the barrier is
//!   one `syncfs(2)` of DIR's filesystem, falling back to a full sync of
//!   every item and directory where it fails.
//! - Apple platforms: an item is `fsync(2)`ed (its bytes handed to the
//!   drive without flushing the drive's cache); the barrier `fsync`s the
//!   directories. The drive-cache flush that makes all of it durable is
//!   the first checkpoint file's own full sync (`F_FULLFSYNC`), which
//!   every publish issues before its link: `F_FULLFSYNC` persists every
//!   write `fsync`ed on the device before it.
//! - Elsewhere: an item gets a full sync; the barrier syncs the
//!   directories it can open.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};

/// The syscalls the policy issues, each with the path it is for: the
/// operating system's ([`Os`]), or a test's record of them.
pub(crate) trait Sys {
    /// `fsync(2)`: on Apple platforms it hands `file`'s bytes to the drive
    /// without flushing the drive's cache.
    #[cfg(target_vendor = "apple")]
    fn fsync(&mut self, file: &File, path: &Path) -> io::Result<()>;
    /// A full sync, std's `sync_all`: `F_FULLFSYNC` on Apple platforms,
    /// `fsync(2)` on other Unixes, `FlushFileBuffers` on Windows.
    fn full_sync(&mut self, file: &File, path: &Path) -> io::Result<()>;
    /// `syncfs(2)` of the filesystem holding `file`.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn syncfs(&mut self, file: &File, path: &Path) -> io::Result<()>;
}

/// The operating system's syscalls.
#[derive(Default)]
pub(crate) struct Os;

impl Sys for Os {
    #[cfg(target_vendor = "apple")]
    fn fsync(&mut self, file: &File, _: &Path) -> io::Result<()> {
        use std::os::unix::io::AsRawFd;
        // SAFETY: fsync(2) on a descriptor `file` owns.
        if unsafe { libc::fsync(file.as_raw_fd()) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    fn full_sync(&mut self, file: &File, _: &Path) -> io::Result<()> {
        file.sync_all()
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn syncfs(&mut self, file: &File, _: &Path) -> io::Result<()> {
        use std::os::unix::io::AsRawFd;
        // SAFETY: syncfs(2) on a descriptor `file` owns.
        if unsafe { libc::syncfs(file.as_raw_fd()) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

/// Whether [`item`] syncs anything (where it does not, a kept item need
/// not be opened).
pub(crate) const ITEM_SYNCS: bool = !cfg!(any(target_os = "linux", target_os = "android"));

/// `path` opened to be synced: read-only (`fsync(2)` takes that), or
/// writable on Windows, whose flush needs it.
pub(crate) fn open(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(cfg!(windows))
        .open(path)
}

/// An item file's own sync, as it is written or kept (`file` is it open).
pub(crate) fn item(sys: &mut dyn Sys, file: &File, path: &Path) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let _ = (sys, file, path);
        Ok(())
    }
    #[cfg(target_vendor = "apple")]
    {
        sys.fsync(file, path)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        sys.full_sync(file, path)
    }
}

/// Make every item in `items` (written or kept, each given its [`item`]
/// sync) durable, with their names in `dirs` (DIR first, then its item
/// collections). Once per export, before any checkpoint file is
/// published.
pub(crate) fn barrier(sys: &mut dyn Sys, items: &[PathBuf], dirs: &[PathBuf]) -> io::Result<()> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let Some(root) = dirs.first() else {
            return Ok(());
        };
        if sys.syncfs(&File::open(root)?, root).is_ok() {
            return Ok(());
        }
        for path in items.iter().chain(dirs) {
            sys.full_sync(&open(path)?, path)?;
        }
        Ok(())
    }
    #[cfg(target_vendor = "apple")]
    {
        let _ = items;
        // The barrier: the directories' entries handed to the drive. The
        // drive's cache is flushed by the first checkpoint file's own
        // full sync (F_FULLFSYNC), which comes before its link.
        for at in dirs {
            sys.fsync(&File::open(at)?, at)?;
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
    {
        let _ = items;
        for at in dirs {
            self::dir(sys, at);
        }
        Ok(())
    }
}

/// Sync directory `at`, so the names published in it survive a crash
/// (not every platform can open a directory to sync it).
pub(crate) fn dir(sys: &mut dyn Sys, at: &Path) {
    if let Ok(handle) = File::open(at) {
        let _ = sys.full_sync(&handle, at);
    }
}
