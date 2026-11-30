//! # structfs-sys
//!
//! OS primitives exposed through StructFS paths.
//!
//! This crate provides standard OS functionality through the StructFS
//! read/write interface, designed for environments where programs interact
//! with the OS exclusively through StructFS operations.
//!
//! ## Path Namespace
//!
//! ```text
//! /sys/
//!     env/          # Environment variables (writes go to an in-process overlay)
//!     time/         # Clocks and sleep
//!     random/       # Random number generation
//!     proc/         # Process information
//!     fs/           # Filesystem operations
//!     docs/         # Documentation for this store
//! ```
//!
//! ## Exposure
//!
//! [`SysStore::new`] serves the real process: an unrooted [`FsStore`]
//! (whoever can write to the store can open, create, and delete any file
//! the process can reach), the real environment, and a writable
//! `proc/self/cwd`. Use [`SysStore::rooted`] (or [`SysStore::confined`])
//! for anyone less trusted; see its docs for exactly what it confines.

mod docs;
mod env;
mod fs;
mod proc;
mod random;
mod time;

pub use docs::DocsStore;
pub use env::EnvStore;
pub use fs::{
    confine_path, ContentEncoding, FsStore, OpenMode, DEFAULT_MAX_HANDLES, DEFAULT_MAX_READ_LEN,
    DEFAULT_MAX_RESULTS,
};
pub use proc::ProcStore;
pub use random::{RandomStore, MAX_RANDOM_BYTES};
pub use time::{TimeStore, MAX_SLEEP};

use std::collections::BTreeMap;

use structfs_core_store::{
    overlay_store::{OverlayStore, StoreBox},
    path, Error, NoCodec, Path, Reader, Record, Value, Writer,
};

/// The sub-stores of [`SysStore`], in listing order.
const SUBSTORES: [&str; 6] = ["env", "time", "random", "proc", "fs", "docs"];

/// The main system store that composes all OS primitive stores.
///
/// Mount this at `/sys` to expose OS functionality through StructFS paths.
/// Reading the root returns a map of each sub-store's root.
pub struct SysStore {
    inner: OverlayStore,
}

impl SysStore {
    /// A system store over the real process: `fs` has whole-filesystem
    /// access (see [`FsStore::new`]), `env` and `proc/self/env` read the
    /// real environment, and `proc/self/cwd` writes change the process
    /// working directory. Prefer [`rooted`](Self::rooted) when the store is
    /// reachable by anyone who should not have that.
    pub fn new() -> Self {
        Self::with_fs(FsStore::new())
    }

    /// A confined system store for less-trusted callers: `fs` is confined
    /// to the directory `root` and the environment is empty.
    ///
    /// Equivalent to `confined(FsStore::rooted(root)?, EnvStore::isolated())`;
    /// use [`confined`](Self::confined) to expose an allowlist of variables
    /// ([`EnvStore::allowlisted`]) or to configure the fs store's limits.
    ///
    /// What a rooted store confines:
    ///
    /// - `fs`: every request path is resolved inside `root`, after symlink
    ///   resolution (see [`FsStore::rooted`]), and paths are reported
    ///   relative to `root` (`/sub/f.txt`), never as host paths.
    /// - `env`: only the given [`EnvStore`]'s variables are visible — here,
    ///   none — plus what is written through it. Writes land in that
    ///   store's overlay; the process environment is never written.
    /// - `proc/self/env`: the same view as `env` (shared, so writes to
    ///   `env` show up there).
    /// - `proc/self/cwd`: always reads `/` — the confinement root, which is
    ///   what relative fs paths resolve against — and writes are
    ///   `PermissionDenied`.
    /// - `proc/self/args` and `proc/self/exe`: the real argv and executable
    ///   path name host locations (often `root` itself), so `args` reads
    ///   `[]` and `exe` is not served (absent from `proc/self`).
    ///
    /// What it does not confine: `proc/self/pid` is the real process id;
    /// `time` reads the real clocks and `time/sleep` blocks the calling
    /// thread for up to [`MAX_SLEEP`]; `random` draws from the OS-seeded
    /// CSPRNG; `docs` is static.
    pub fn rooted(root: impl Into<std::path::PathBuf>) -> Result<Self, Error> {
        Ok(Self::confined(FsStore::rooted(root)?, EnvStore::isolated()))
    }

    /// A confined system store over the given `fs` and `env`: `env` is
    /// mounted at `env` and also served at `proc/self/env`, and
    /// `proc/self/cwd` reads `/` and is read-only (see
    /// [`rooted`](Self::rooted)).
    ///
    /// `fs` is used as given; pass an [`FsStore::rooted`] store for
    /// filesystem confinement.
    pub fn confined(fs: FsStore, env: EnvStore) -> Self {
        let proc = ProcStore::rooted(env.share());
        Self::from_parts(env, proc, fs)
    }

    /// A system store using `fs` for its `fs` sub-store, and the real
    /// process for `env` and `proc` (see [`new`](Self::new)).
    pub fn with_fs(fs: FsStore) -> Self {
        Self::from_parts(EnvStore::new(), ProcStore::new(), fs)
    }

    fn from_parts(env: EnvStore, proc: ProcStore, fs: FsStore) -> Self {
        let mut overlay = OverlayStore::new();
        let mounts: [(Path, StoreBox); 6] = [
            (path!("env"), Box::new(env)),
            (path!("time"), Box::new(TimeStore::new())),
            (path!("random"), Box::new(RandomStore::new())),
            (path!("proc"), Box::new(proc)),
            (path!("fs"), Box::new(fs)),
            (path!("docs"), Box::new(DocsStore::new())),
        ];
        for (at, store) in mounts {
            // Distinct paths on a fresh overlay: no redirect to conflict with.
            overlay
                .mount_boxed(at, store)
                .expect("sys sub-stores mount at distinct paths");
        }
        Self { inner: overlay }
    }
}

impl Default for SysStore {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader for SysStore {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        if !from.is_empty() {
            return self.inner.read(from);
        }
        let mut children = BTreeMap::new();
        for name in SUBSTORES {
            let child = Path::parse(name)?;
            if let Some(record) = self.inner.read(&child)? {
                children.insert(name.to_string(), record.into_value(&NoCodec)?);
            }
        }
        Ok(Some(Record::parsed(Value::Map(children))))
    }

    fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
        if from.is_empty() {
            let mut names: Vec<String> = SUBSTORES.iter().map(|s| s.to_string()).collect();
            names.sort();
            return Ok(Some(names));
        }
        self.inner.read_children(from)
    }
}

impl Writer for SysStore {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        self.inner.write(to, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(store: &mut SysStore, at: &Path) -> Option<Value> {
        store
            .read(at)
            .unwrap()
            .map(|r| r.into_value(&NoCodec).unwrap())
    }

    #[test]
    fn reads_route_to_substores() {
        let mut store = SysStore::new();
        // Cargo sets CARGO_PKG_NAME for test processes.
        assert_eq!(
            read(&mut store, &path!("env/CARGO_PKG_NAME")),
            Some(Value::String("structfs-sys".into()))
        );
        assert!(
            matches!(read(&mut store, &path!("time/now")), Some(Value::String(s)) if s.contains('T'))
        );
        assert!(
            matches!(read(&mut store, &path!("random/uuid")), Some(Value::String(s)) if s.len() == 36)
        );
        assert_eq!(
            read(&mut store, &path!("proc/self/pid")),
            Some(Value::Integer(std::process::id() as i64))
        );
        assert!(
            matches!(read(&mut store, &path!("docs")), Some(Value::Map(m)) if m.get("title") == Some(&Value::String("System Primitives".into())))
        );
    }

    #[test]
    fn root_lists_substores() {
        let mut store = SysStore::default();
        let Some(Value::Map(root)) = read(&mut store, &path!("")) else {
            panic!("expected a map of sub-stores")
        };
        let mut keys: Vec<_> = root.keys().cloned().collect();
        let mut expected: Vec<_> = SUBSTORES.iter().map(|s| s.to_string()).collect();
        keys.sort();
        expected.sort();
        assert_eq!(keys, expected);
        assert_eq!(store.read_children(&path!("")).unwrap(), Some(expected));
        assert!(store
            .read_children(&path!("time"))
            .unwrap()
            .unwrap()
            .contains(&"now".to_string()));
    }

    #[test]
    #[expect(
        clippy::default_constructed_unit_structs,
        reason = "the Default impls are what is under test"
    )]
    fn defaults_construct_working_stores() {
        fn root_of(mut store: impl Reader) -> Option<Record> {
            store.read(&path!("")).unwrap()
        }
        let roots = [
            ("proc", root_of(ProcStore::default())),
            ("random", root_of(RandomStore::default())),
            ("time", root_of(TimeStore::default())),
            ("docs", root_of(DocsStore::default())),
            ("fs", root_of(FsStore::default())),
        ];
        for (name, root) in roots {
            assert!(root.is_some(), "{name} root should be readable");
        }
    }

    #[test]
    fn env_writes_do_not_touch_the_process_environment() {
        let mut store = SysStore::new();
        let var = path!("STRUCTFS_SYS_OVERLAY_TEST");
        let at = path!("env").join(&var);
        store
            .write(&at, Record::parsed(Value::String("written".into())))
            .unwrap();
        assert_eq!(read(&mut store, &at), Some(Value::String("written".into())));
        assert!(std::env::var("STRUCTFS_SYS_OVERLAY_TEST").is_err());
        store.write(&at, Record::parsed(Value::Null)).unwrap();
        assert_eq!(read(&mut store, &at), None);
    }

    #[test]
    fn rooted_sys_hides_the_environment_and_confines_cwd() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut store = SysStore::rooted(dir.path()).unwrap();
        assert_eq!(
            read(&mut store, &path!("env")),
            Some(Value::Map(BTreeMap::new()))
        );
        assert_eq!(read(&mut store, &path!("env/CARGO_PKG_NAME")), None);
        assert_eq!(
            read(&mut store, &path!("proc/self/env")),
            Some(Value::Map(BTreeMap::new()))
        );
        // env and proc/self/env are one view.
        store
            .write(
                &path!("env/ADDED"),
                Record::parsed(Value::String("x".into())),
            )
            .unwrap();
        assert_eq!(
            read(&mut store, &path!("proc/self/env/ADDED")),
            Some(Value::String("x".into()))
        );
        assert!(std::env::var("ADDED").is_err());

        assert_eq!(
            read(&mut store, &path!("proc/self/cwd")),
            Some(Value::String("/".into()))
        );
        assert!(matches!(
            store.write(
                &path!("proc/self/cwd"),
                Record::parsed(Value::String(dir.path().to_string_lossy().into_owned()))
            ),
            Err(Error::PermissionDenied { .. })
        ));
    }

    #[test]
    fn confined_sys_serves_an_allowlist() {
        let dir = tempfile::TempDir::new().unwrap();
        let fs = FsStore::rooted(dir.path()).unwrap().with_max_results(4);
        let mut store = SysStore::confined(fs, EnvStore::allowlisted(["CARGO_PKG_NAME"]));
        let expected = Some(Value::Map(BTreeMap::from([(
            "CARGO_PKG_NAME".to_string(),
            Value::String("structfs-sys".into()),
        )])));
        assert_eq!(read(&mut store, &path!("env")), expected);
        assert_eq!(read(&mut store, &path!("proc/self/env")), expected);
        assert_eq!(read(&mut store, &path!("env/PATH")), None);
        for root in [path!("env"), path!("proc")] {
            structfs_core_store::conformance::check_read_consistency(&mut store, &root, 4);
        }
    }

    #[test]
    fn rooted_sys_confines_fs() {
        let dir = tempfile::TempDir::new().unwrap();
        let mut store = SysStore::rooted(dir.path()).unwrap();
        let open = |path: &str| {
            Record::parsed(Value::Map(BTreeMap::from([
                ("path".to_string(), Value::String(path.into())),
                ("mode".to_string(), Value::String("write".into())),
            ])))
        };
        store.write(&path!("fs/open"), open("inside.txt")).unwrap();
        assert!(dir.path().join("inside.txt").exists());
        assert!(matches!(
            store.write(&path!("fs/open"), open("../outside.txt")),
            Err(Error::PermissionDenied { .. })
        ));
    }
}
