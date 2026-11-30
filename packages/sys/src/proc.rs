//! Process information store.

use std::collections::BTreeMap;

use structfs_core_store::{Error, NoCodec, Path, Reader, Record, Value, Writer};

use crate::EnvStore;

/// The readable `self/*` entries, in listing order.
const SELF_ENTRIES: [&str; 5] = ["pid", "cwd", "args", "exe", "env"];

/// Store for information about the current process.
///
/// [`new`](Self::new) serves the real process: `proc/self/env` is the real
/// process environment (writes through an [`EnvStore`] live in that store's
/// overlay and do not appear here), and writing `proc/self/cwd` changes the
/// process-wide working directory.
///
/// [`rooted`](Self::rooted) serves a confined view: `proc/self/env` is the
/// given [`EnvStore`]'s view, `proc/self/cwd` always reads `/` (the
/// confinement root, which is what a rooted [`FsStore`](crate::FsStore)
/// resolves relative paths against) and is read-only, `proc/self/args` is
/// `[]`, and `proc/self/exe` is not served — the real argv and executable
/// path would name host locations (often the confinement root itself).
pub struct ProcStore {
    /// The environment served at `self/env`; `None` for the real one.
    env: Option<EnvStore>,
    /// Whether `self/cwd` is confined (reads `/`, rejects writes).
    rooted: bool,
}

impl ProcStore {
    /// A store over the real process (see the type docs).
    pub fn new() -> Self {
        Self {
            env: None,
            rooted: false,
        }
    }

    /// A confined store: `self/env` serves `env`'s view (pass
    /// [`EnvStore::share`] to serve the same view as an `env` mount), and
    /// `self/cwd` reads `/` and is read-only, `self/args` is `[]`, and
    /// `self/exe` is absent (neither listed nor readable). `pid` still
    /// describes the real process.
    pub fn rooted(env: EnvStore) -> Self {
        Self {
            env: Some(env),
            rooted: true,
        }
    }

    fn entry(&self, name: &str) -> Result<Option<Value>, Error> {
        Ok(Some(match name {
            "pid" => Value::Integer(i64::from(std::process::id())),
            "cwd" if self.rooted => Value::String("/".into()),
            "cwd" => Value::String(std::env::current_dir()?.to_string_lossy().into_owned()),
            // The real argv and executable path name host locations.
            "args" if self.rooted => Value::Array(Vec::new()),
            "exe" if self.rooted => return Ok(None),
            "args" => Value::Array(
                std::env::args_os()
                    .map(|a| Value::String(a.to_string_lossy().into_owned()))
                    .collect(),
            ),
            "exe" => Value::String(std::env::current_exe()?.to_string_lossy().into_owned()),
            "env" => Value::Map(match &self.env {
                Some(env) => env
                    .vars()
                    .into_iter()
                    .map(|(k, v)| (k, Value::String(v)))
                    .collect(),
                None => std::env::vars_os()
                    .map(|(k, v)| {
                        (
                            k.to_string_lossy().into_owned(),
                            Value::String(v.to_string_lossy().into_owned()),
                        )
                    })
                    .collect(),
            }),
            _ => return Ok(None),
        }))
    }

    fn self_map(&self) -> Result<Value, Error> {
        let mut map = BTreeMap::new();
        for name in SELF_ENTRIES {
            if let Some(value) = self.entry(name)? {
                map.insert(name.to_string(), value);
            }
        }
        Ok(Value::Map(map))
    }

    /// Build the smallest node that covers `path`, then navigate the rest,
    /// so every listed key reads back (`self/args/0`, `self/env/HOME`; an
    /// environment variable whose name is not a path component is reached
    /// by its [`PathComponent::encode`](structfs_core_store::PathComponent::encode)
    /// spelling).
    fn read_value(&self, path: &Path) -> Result<Option<Value>, Error> {
        match path.len() {
            0 => Ok(Some(Value::Map(BTreeMap::from([(
                "self".to_string(),
                self.self_map()?,
            )])))),
            1 if &path[0] == "self" => Ok(Some(self.self_map()?)),
            _ if &path[0] == "self" => Ok(self
                .entry(&path[1])?
                .and_then(|entry| entry.get(&path.slice(2, path.len())).cloned())),
            _ => Ok(None),
        }
    }
}

impl Default for ProcStore {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader for ProcStore {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        Ok(self.read_value(from)?.map(Record::parsed))
    }
}

impl Writer for ProcStore {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        let is_cwd = to.len() == 2 && &to[0] == "self" && &to[1] == "cwd";
        if !is_cwd {
            return Err(Error::permission_denied(format!(
                "proc/{to} is not writable; only proc/self/cwd accepts writes"
            )));
        }
        if self.rooted {
            return Err(Error::permission_denied(
                "proc/self/cwd is read-only in a rooted store",
            ));
        }
        match data.into_value(&NoCodec)? {
            Value::String(dir) => std::env::set_current_dir(dir)?,
            _ => return Err(Error::invalid_argument("cwd must be a string path")),
        }
        Ok(to.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::{path, PathComponent};

    fn read_from(store: &mut ProcStore, at: &Path) -> Option<Value> {
        store
            .read(at)
            .unwrap()
            .map(|r| r.into_value(&NoCodec).unwrap())
    }

    fn read(at: &Path) -> Option<Value> {
        read_from(&mut ProcStore::new(), at)
    }

    #[test]
    fn self_entries() {
        assert_eq!(
            read(&path!("self/pid")),
            Some(Value::Integer(std::process::id() as i64))
        );
        assert!(matches!(read(&path!("self/args")), Some(Value::Array(a)) if !a.is_empty()));
        assert!(matches!(read(&path!("self/cwd")), Some(Value::String(s)) if !s.is_empty()));
        assert!(matches!(read(&path!("self/exe")), Some(Value::String(s)) if !s.is_empty()));
        assert!(matches!(read(&path!("self/env")), Some(Value::Map(m)) if !m.is_empty()));
        assert_eq!(read(&path!("self/nonexistent")), None);
        assert_eq!(read(&path!("self/pid/extra")), None);
        assert_eq!(read(&path!("nonexistent")), None);
    }

    #[test]
    fn every_listed_entry_reads_back() {
        structfs_core_store::conformance::check_read_consistency(
            &mut ProcStore::new(),
            &path!(""),
            4,
        );
        let Some(Value::Array(args)) = read(&path!("self/args")) else {
            panic!("expected args")
        };
        assert_eq!(read(&path!("self/args/0")), args.first().cloned());
        if let Ok(home) = std::env::var("HOME") {
            assert_eq!(read(&path!("self/env/HOME")), Some(Value::String(home)));
        }
    }

    #[test]
    fn rooted_env_is_the_given_view_and_reads_back() {
        let env = EnvStore::from_vars([("_", "a"), ("my-var", "b"), ("1X", "c"), ("EMPTY", "")]);
        let mut store = ProcStore::rooted(env.share());
        structfs_core_store::conformance::check_read_consistency(&mut store, &path!(""), 4);
        let Some(Value::Map(vars)) = read_from(&mut store, &path!("self/env")) else {
            panic!("expected env map")
        };
        assert_eq!(vars.len(), 4);
        assert!(!vars.contains_key("CARGO_PKG_NAME"));
        let dashed = path!("self/env").child(PathComponent::encode("my-var"));
        assert_eq!(
            read_from(&mut store, &dashed),
            Some(Value::String("b".into()))
        );
        // Writes through the shared env handle show up here.
        env.share()
            .write(&path!("ADDED"), Record::parsed(Value::String("x".into())))
            .unwrap();
        assert_eq!(
            read_from(&mut store, &path!("self/env/ADDED")),
            Some(Value::String("x".into()))
        );
    }

    #[test]
    fn rooted_cwd_reads_root_and_is_read_only() {
        let mut store = ProcStore::rooted(EnvStore::isolated());
        assert_eq!(
            read_from(&mut store, &path!("self/cwd")),
            Some(Value::String("/".into()))
        );
        let before = std::env::current_dir().unwrap();
        assert!(matches!(
            store.write(
                &path!("self/cwd"),
                Record::parsed(Value::String("/".into()))
            ),
            Err(Error::PermissionDenied { .. })
        ));
        assert_eq!(std::env::current_dir().unwrap(), before);
    }

    #[test]
    fn rooted_hides_args_and_exe() {
        let mut store = ProcStore::rooted(EnvStore::isolated());
        assert_eq!(
            read_from(&mut store, &path!("self/args")),
            Some(Value::Array(Vec::new()))
        );
        assert_eq!(read_from(&mut store, &path!("self/args/0")), None);
        assert_eq!(read_from(&mut store, &path!("self/exe")), None);
        let Some(Value::Map(own)) = read_from(&mut store, &path!("self")) else {
            panic!("expected map")
        };
        let names: Vec<&str> = own.keys().map(String::as_str).collect();
        assert_eq!(names, ["args", "cwd", "env", "pid"]);
        structfs_core_store::conformance::check_read_consistency(&mut store, &path!(""), 4);
    }

    #[test]
    fn root_and_self_are_maps_of_values() {
        let Some(Value::Map(own)) = read(&path!("self")) else {
            panic!("expected map")
        };
        assert_eq!(own.len(), SELF_ENTRIES.len());
        assert_eq!(
            own.get("pid"),
            Some(&Value::Integer(std::process::id() as i64))
        );
        let Some(Value::Map(root)) = read(&path!("")) else {
            panic!("expected map")
        };
        assert!(matches!(root.get("self"), Some(Value::Map(m)) if m.contains_key("cwd")));
    }

    #[test]
    fn invalid_writes() {
        let mut store = ProcStore::default();
        for at in [path!("invalid"), path!("self/pid")] {
            assert!(matches!(
                store.write(&at, Record::parsed(Value::Integer(1))),
                Err(Error::PermissionDenied { .. })
            ));
        }
        assert!(matches!(
            store.write(&path!("self/cwd"), Record::parsed(Value::Integer(1))),
            Err(Error::InvalidArgument { .. })
        ));
        assert!(matches!(
            store.write(
                &path!("self/cwd"),
                Record::parsed(Value::String("/nonexistent/path/12345".into()))
            ),
            Err(Error::Io(_))
        ));
    }
}
