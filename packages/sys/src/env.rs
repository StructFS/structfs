//! Environment variable store.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use structfs_core_store::{Error, NoCodec, Path, PathComponent, Reader, Record, Value, Writer};

/// Where an [`EnvStore`]'s variables come from before its overlay applies.
#[derive(Debug)]
enum Base {
    /// The live process environment.
    Process,
    /// A fixed set of variables; the process environment is never read.
    Vars(BTreeMap<String, String>),
}

#[derive(Debug)]
struct State {
    base: Base,
    /// `Some(value)` sets a variable; `None` hides it.
    overlay: BTreeMap<String, Option<String>>,
}

/// Whether `name` can name an environment variable: non-empty, with no
/// `=` and no NUL (the platform environment cannot hold anything else).
fn valid_name(name: &str) -> bool {
    !name.is_empty() && !name.contains(['=', '\0'])
}

/// Store for environment variables.
///
/// A store reads a *base* environment with its overlay applied. The base is
/// either the live process environment ([`new`](Self::new)) or a fixed set
/// of variables ([`isolated`](Self::isolated), [`from_vars`](Self::from_vars),
/// [`allowlisted`](Self::allowlisted)) that never consults the process.
///
/// Writes never call `std::env::set_var`/`remove_var` — mutating the
/// process environment while other threads may read it is undefined
/// behaviour on POSIX platforms. Instead, writing a string sets the
/// variable in an in-process overlay and writing `null` hides it. Use
/// [`overrides`](Self::overrides) to apply the overlay when spawning a
/// child process.
///
/// Variable `NAME` is addressed by the single component
/// [`PathComponent::encode`]`(NAME)` — `NAME` itself when it is a plain
/// component, a Namecode `_N_...` spelling otherwise (`_`, `my-var`,
/// `1X`) — the same spelling the root listing's keys are addressed by.
///
/// [`share`](Self::share) returns another handle onto the same view, so a
/// [`ProcStore`](crate::ProcStore) can serve it at `proc/self/env`.
#[derive(Debug)]
pub struct EnvStore {
    state: Arc<Mutex<State>>,
}

impl EnvStore {
    /// A store over the live process environment, with an empty overlay.
    pub fn new() -> Self {
        Self::with_base(Base::Process)
    }

    /// A store with no variables at all: nothing of the process
    /// environment is visible, only what is written through it.
    pub fn isolated() -> Self {
        Self::from_vars(std::iter::empty::<(String, String)>())
    }

    /// A store whose base is exactly `vars`; the process environment is
    /// never read. Pairs whose name could not be an environment variable
    /// (empty, or containing `=` or NUL) are dropped.
    pub fn from_vars<K, V>(vars: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<String>,
        V: Into<String>,
    {
        let vars = vars
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .filter(|(k, _)| valid_name(k))
            .collect();
        Self::with_base(Base::Vars(vars))
    }

    /// A store whose base is a snapshot, taken now, of the process
    /// variables named in `names`. Names that are unset, or whose value is
    /// not valid UTF-8, are left out.
    pub fn allowlisted<S: AsRef<str>>(names: impl IntoIterator<Item = S>) -> Self {
        Self::from_vars(names.into_iter().filter_map(|name| {
            let name = name.as_ref();
            let value = valid_name(name).then(|| std::env::var(name).ok())??;
            Some((name.to_string(), value))
        }))
    }

    fn with_base(base: Base) -> Self {
        Self {
            state: Arc::new(Mutex::new(State {
                base,
                overlay: BTreeMap::new(),
            })),
        }
    }

    /// Another handle onto this store's view: writes through either are
    /// seen by both.
    pub fn share(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }

    /// Whether the base is the live process environment (false for
    /// [`isolated`](Self::isolated), [`from_vars`](Self::from_vars) and
    /// [`allowlisted`](Self::allowlisted) stores).
    pub fn reads_process_environment(&self) -> bool {
        matches!(self.lock().base, Base::Process)
    }

    /// The variables written through this store: `Some` values were set,
    /// `None` entries were unset.
    pub fn overrides(&self) -> BTreeMap<String, Option<String>> {
        self.lock().overlay.clone()
    }

    /// Every visible variable: the base with the overlay applied. Process
    /// variables whose name or value is not valid UTF-8 are left out.
    pub fn vars(&self) -> BTreeMap<String, String> {
        let state = self.lock();
        let mut vars: BTreeMap<String, String> = match &state.base {
            Base::Process => std::env::vars_os()
                .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
                .collect(),
            Base::Vars(vars) => vars.clone(),
        };
        for (name, value) in &state.overlay {
            match value {
                Some(value) => vars.insert(name.clone(), value.clone()),
                None => vars.remove(name),
            };
        }
        vars
    }

    /// One visible variable by its real name.
    pub fn var(&self, name: &str) -> Result<Option<String>, Error> {
        let state = self.lock();
        if let Some(value) = state.overlay.get(name) {
            return Ok(value.clone());
        }
        match &state.base {
            Base::Vars(vars) => Ok(vars.get(name).cloned()),
            Base::Process if !valid_name(name) => Ok(None),
            Base::Process => match std::env::var(name) {
                Ok(value) => Ok(Some(value)),
                Err(std::env::VarError::NotPresent) => Ok(None),
                Err(std::env::VarError::NotUnicode(_)) => Err(Error::store(
                    "env",
                    "read",
                    format!("environment variable {name} is not valid UTF-8"),
                )),
            },
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // The state is a pair of maps updated by single inserts, so a
        // panic elsewhere cannot leave it inconsistent.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn read_value(&self, path: &Path) -> Result<Option<Value>, Error> {
        match path.len() {
            0 => Ok(Some(Value::Map(
                self.vars()
                    .into_iter()
                    .map(|(k, v)| (k, Value::String(v)))
                    .collect(),
            ))),
            // A component that spells no key addresses nothing.
            1 => match PathComponent::key_of(&path[0]) {
                Some(name) => Ok(self.var(&name)?.map(Value::String)),
                None => Ok(None),
            },
            _ => Ok(None),
        }
    }
}

impl Default for EnvStore {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader for EnvStore {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        Ok(self.read_value(from)?.map(Record::parsed))
    }
}

impl Writer for EnvStore {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        if to.len() != 1 {
            return Err(Error::invalid_argument(
                "write a string or null to env/NAME",
            ));
        }
        let name = PathComponent::key_of(&to[0])
            .filter(|name| valid_name(name))
            .ok_or_else(|| {
                Error::invalid_argument(format!("env/{to} does not name an environment variable"))
            })?
            .into_owned();
        let value = match data.into_value(&NoCodec)? {
            Value::String(s) if s.contains('\0') => {
                return Err(Error::invalid_argument(
                    "environment variable values may not contain NUL",
                ))
            }
            Value::String(s) => Some(s),
            Value::Null => None,
            _ => {
                return Err(Error::invalid_argument(
                    "environment variable must be a string or null",
                ))
            }
        };
        self.lock().overlay.insert(name, value);
        Ok(to.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::path;

    fn read(store: &mut EnvStore, at: &Path) -> Option<Value> {
        store
            .read(at)
            .unwrap()
            .map(|r| r.into_value(&NoCodec).unwrap())
    }

    fn at(name: &str) -> Path {
        path!("").child(PathComponent::encode(name))
    }

    fn string(s: &str) -> Value {
        Value::String(s.into())
    }

    /// Names that are not plain path components, or are only by luck.
    const AWKWARD: [(&str, &str); 5] = [
        ("_", "underscore"),
        ("my-var", "dashed"),
        ("1X", "leading digit"),
        ("EMPTY", ""),
        ("_N_lookalike", "namecode prefix"),
    ];

    #[test]
    fn reads_process_environment() {
        let mut store = EnvStore::new();
        assert!(store.reads_process_environment());
        assert_eq!(
            read(&mut store, &path!("CARGO_PKG_NAME")),
            Some(string("structfs-sys"))
        );
        assert!(
            matches!(read(&mut store, &path!("")), Some(Value::Map(m)) if m.contains_key("CARGO_PKG_NAME"))
        );
        assert_eq!(read(&mut store, &path!("STRUCTFS_DEFINITELY_UNSET")), None);
        assert_eq!(read(&mut store, &path!("CARGO_PKG_NAME/nested")), None);
    }

    #[test]
    fn writes_go_to_the_overlay() {
        let mut store = EnvStore::new();
        store
            .write(&path!("STRUCTFS_ENV_OVERLAY"), Record::parsed(string("x")))
            .unwrap();
        assert_eq!(
            read(&mut store, &path!("STRUCTFS_ENV_OVERLAY")),
            Some(string("x"))
        );
        assert!(std::env::var("STRUCTFS_ENV_OVERLAY").is_err());
        assert!(
            matches!(read(&mut store, &path!("")), Some(Value::Map(m)) if m.contains_key("STRUCTFS_ENV_OVERLAY"))
        );

        // Unsetting hides a real variable without touching the process.
        store
            .write(&path!("CARGO_PKG_NAME"), Record::parsed(Value::Null))
            .unwrap();
        assert_eq!(read(&mut store, &path!("CARGO_PKG_NAME")), None);
        assert!(
            matches!(read(&mut store, &path!("")), Some(Value::Map(m)) if !m.contains_key("CARGO_PKG_NAME"))
        );
        assert!(std::env::var("CARGO_PKG_NAME").is_ok());
        assert_eq!(store.overrides().get("CARGO_PKG_NAME"), Some(&None));
    }

    #[test]
    fn isolated_stores_see_nothing_of_the_process() {
        let mut store = EnvStore::isolated();
        assert!(!store.reads_process_environment());
        assert_eq!(
            read(&mut store, &path!("")),
            Some(Value::Map(BTreeMap::new()))
        );
        assert_eq!(read(&mut store, &path!("CARGO_PKG_NAME")), None);
        assert_eq!(read(&mut store, &path!("PATH")), None);

        let mut allowed = EnvStore::allowlisted(["CARGO_PKG_NAME", "STRUCTFS_UNSET_VAR", ""]);
        assert_eq!(
            read(&mut allowed, &path!("")),
            Some(Value::Map(BTreeMap::from([(
                "CARGO_PKG_NAME".to_string(),
                string("structfs-sys")
            )])))
        );
        assert_eq!(read(&mut allowed, &path!("PATH")), None);
    }

    #[test]
    fn awkward_names_have_one_address() {
        let mut store = EnvStore::from_vars(AWKWARD);
        for (name, value) in AWKWARD {
            assert_eq!(read(&mut store, &at(name)), Some(string(value)), "{name}");
        }
        // `_N_lookalike` is itself Namecode-shaped, so it is reached only
        // through its own (encoded) address, never verbatim.
        assert_ne!(at("_N_lookalike"), path!("_N_lookalike"));
        // A component that spells no key addresses nothing.
        assert_eq!(read(&mut store, &path!("_N_plain")), None);

        store
            .write(&at("a.b"), Record::parsed(string("dot")))
            .unwrap();
        assert_eq!(store.var("a.b").unwrap(), Some("dot".into()));
        store.write(&at("_"), Record::parsed(Value::Null)).unwrap();
        assert_eq!(read(&mut store, &at("_")), None);
        assert_eq!(store.overrides().get("_"), Some(&None));
    }

    #[test]
    fn every_listed_variable_reads_back() {
        let mut store = EnvStore::from_vars(AWKWARD);
        store
            .write(&at("written-later"), Record::parsed(string("x")))
            .unwrap();
        structfs_core_store::conformance::check_read_consistency(&mut store, &path!(""), 2);
        assert_eq!(
            store.read_children(&path!("")).unwrap().unwrap().len(),
            AWKWARD.len() + 1
        );
    }

    #[test]
    fn shared_handles_see_each_others_writes() {
        let mut store = EnvStore::isolated();
        let mut other = store.share();
        store
            .write(&path!("A"), Record::parsed(string("1")))
            .unwrap();
        assert_eq!(read(&mut other, &path!("A")), Some(string("1")));
        other
            .write(&path!("A"), Record::parsed(Value::Null))
            .unwrap();
        assert_eq!(read(&mut store, &path!("A")), None);
    }

    #[test]
    fn invalid_writes_are_invalid_argument() {
        let mut store = EnvStore::new();
        for (at, value) in [
            (path!(""), string("x")),
            (path!("FOO/BAR"), string("x")),
            (path!("FOO"), Value::Integer(42)),
            (path!("FOO"), string("nul\0inside")),
            // Spells no key at all.
            (path!("_N_plain"), string("x")),
            // Spells a key no environment can hold.
            (at(""), string("x")),
            (at("A=B"), string("x")),
        ] {
            assert!(
                matches!(
                    store.write(&at, Record::parsed(value)),
                    Err(Error::InvalidArgument { .. })
                ),
                "{at}"
            );
        }
        assert!(store.overrides().is_empty());
    }

    #[test]
    fn from_vars_drops_impossible_names() {
        let store = EnvStore::from_vars([("", "x"), ("A=B", "y"), ("OK", "z")]);
        assert_eq!(
            store.vars(),
            BTreeMap::from([("OK".to_string(), "z".to_string())])
        );
        // Names no environment can hold read as absent from the process too.
        assert_eq!(EnvStore::new().var("A=B").unwrap(), None);
    }
}
