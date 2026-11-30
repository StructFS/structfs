//! Store context for the REPL.
//!
//! This module provides the store context that manages mounts and registers.

use collection_literals::btree;
use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError, RwLock};

use structfs_core_store::{
    mount_store::{MountStore, StoreFactory},
    path, Error as CoreError, NoCodec, Path, PathComponent, Reader, Record, Reference, Value,
    Writer,
};

use crate::help_store::{HelpStore, HelpStoreHandle, HelpStoreState};
use crate::mounts::{
    ConfinedReplStoreFactory, CoreReplStoreFactory, DefaultMountKind, MountConfig, DEFAULT_MOUNTS,
};

#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum ContextError {
    #[error("Store error: {0}")]
    Store(#[from] CoreError),

    #[error("Invalid path: {0}")]
    InvalidPath(String),
}

/// The register-store path that serves its documentation; no register may
/// take this name.
const REGISTER_DOCS: &str = "docs";

fn reserved_register(name: &str) -> Result<(), CoreError> {
    if name == REGISTER_DOCS {
        return Err(CoreError::invalid_argument(
            "'docs' is reserved for the register store's documentation",
        ));
    }
    Ok(())
}

/// Session-local named values, mounted at `/ctx/registers`.
///
/// Reading the root maps each register name to a Reference to it
/// (`{"alpha": {"path": "alpha", "type": {"name": "register"}}}`);
/// `name/sub/path` reads into a register's value and `docs/...` into the
/// docs. A name that is not a path component is addressed by its
/// `PathComponent::encode` spelling; `docs` is reserved and refused
/// (`InvalidArgument`). Writing `name` replaces a register;
/// writing `name/sub/path` sets that child inside the register's value
/// (creating the register as a map, and intermediate maps, as needed).
/// Writing `Null` deletes, per the store convention: `name` drops the
/// register, `name/sub/path` removes that node from its value (with
/// [`Value::remove`]'s rules for arrays).
pub struct RegisterStore {
    registers: BTreeMap<String, Value>,
}

impl RegisterStore {
    pub fn new() -> Self {
        Self {
            registers: BTreeMap::new(),
        }
    }

    #[cfg(test)]
    fn get(&self, name: &str) -> Option<&Value> {
        self.registers.get(name)
    }

    #[cfg(test)]
    fn set(&mut self, name: &str, value: Value) -> Result<(), CoreError> {
        let at = path!("").child(PathComponent::encode(name));
        self.write(&at, Record::parsed(value)).map(|_| ())
    }

    #[cfg(test)]
    fn list(&self) -> Vec<&String> {
        self.registers.keys().collect()
    }

    /// Documentation for the register store.
    fn docs() -> Value {
        Value::Map(btree! {
            "title".into() => Value::String("Registers".into()),
            "description".into() => Value::String("Named storage for command outputs".into()),
            "syntax".into() => Value::Map(btree! {
                "capture".into() => Value::String("@name <command> - Store command output in register".into()),
                "read".into() => Value::String("read @name - Read register value".into()),
                "dereference".into() => Value::String("*@name - Use register value as path".into()),
                "write".into() => Value::String("write @name <value> - Set register directly".into()),
                "delete".into() => Value::String("write @name null - Delete a register (@name/sub null deletes inside it)".into()),
            }),
            "examples".into() => Value::Array(vec![
                Value::String("@result read /ctx/sys/time/now".into()),
                Value::String("read @result".into()),
                Value::String("@path read /ctx/sys/env/HOME".into()),
                Value::String("read *@path".into()),
            ]),
            "keywords".into() => Value::Array(vec![
                Value::String("registers".into()),
                Value::String("variables".into()),
                Value::String("capture".into()),
                Value::String("storage".into()),
            ]),
        })
    }
}

impl Default for RegisterStore {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader for RegisterStore {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, CoreError> {
        if from.is_empty() {
            // Every register, linked: name -> {"path": encode(name)}.
            let links = self
                .registers
                .keys()
                .map(|name| {
                    let path = PathComponent::encode(name).into_string();
                    (
                        name.clone(),
                        Reference::with_type(path, "register").to_value(),
                    )
                })
                .collect();
            return Ok(Some(Record::parsed(Value::Map(links))));
        }

        let rest = from.slice(1, from.len());
        let value = if &from[0] == REGISTER_DOCS {
            Self::docs().get(&rest).cloned()
        } else {
            PathComponent::key_of(&from[0])
                .and_then(|name| self.registers.get(name.as_ref()))
                .and_then(|register| register.get(&rest).cloned())
        };
        Ok(value.map(Record::parsed))
    }
}

impl Writer for RegisterStore {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, CoreError> {
        if to.is_empty() {
            return Err(CoreError::invalid_argument(
                "Cannot write to register root. Use @name to specify a register.",
            ));
        }

        let value = data.into_value(&NoCodec)?;
        let register_name = PathComponent::key_of(&to[0])
            .ok_or_else(|| {
                CoreError::invalid_argument(format!(
                    "'{}' is not the PathComponent::encode spelling of any name",
                    &to[0]
                ))
            })?
            .into_owned();
        reserved_register(&register_name)?;
        let sub_path = to.slice(1, to.len());

        match (sub_path.is_empty(), value) {
            // Null deletes (the store convention): the register itself...
            (true, Value::Null) => {
                self.registers.remove(&register_name);
            }
            // ...or the node inside it, as `Value::remove` does (deleting
            // what is absent is a no-op).
            (false, Value::Null) => {
                if let Some(register) = self.registers.get_mut(&register_name) {
                    register.remove(&sub_path)?;
                }
            }
            (true, value) => {
                self.registers.insert(register_name, value);
            }
            (false, value) => {
                let register = self
                    .registers
                    .entry(register_name)
                    .or_insert_with(Value::map);
                register.set(&sub_path, value)?;
            }
        }
        Ok(to.clone())
    }
}

/// The REPL's view of the store tree: mounts, registers, and the current
/// path.
///
/// The context is generic over a `StoreFactory` implementation, allowing
/// different factories to be used for testing or alternative configurations.
/// By default, it uses `CoreReplStoreFactory` which creates all standard stores.
///
/// Registers live in the store mounted at `/ctx/registers/`; `@name` is
/// sugar for `/ctx/registers/name`.
pub struct StoreContext<F: StoreFactory = CoreReplStoreFactory> {
    store: MountStore<F>,
    current_path: Path,
    /// Handle to HelpStore state for dynamic updates on mount/unmount
    help_state: Option<HelpStoreHandle>,
    /// Problems met while setting up, for the caller to report.
    warnings: Vec<String>,
    /// For registers captured from a read: where the value came from,
    /// keyed by the register's store component. A Reference is relative to
    /// the root of the store that minted it, so dereferencing one rebases
    /// it on that store's mount point. Any other write to the register
    /// forgets the entry.
    register_sources: BTreeMap<String, RegisterSource>,
    /// Help summaries that replace a [`DEFAULT_MOUNTS`] entry's static one
    /// (the confined context's rooted `/ctx/sys`).
    mount_summaries: BTreeMap<&'static str, String>,
}

/// Where a register's value was read from, resolved when it was captured
/// (later mounts and unmounts do not change what a captured Reference
/// means).
#[derive(Debug, Clone)]
struct RegisterSource {
    /// The path read (for a read inside a register, the path the value
    /// would have had: its register's source joined with the rest).
    path: Path,
    /// What a Reference in the value is relative to: the mount point of
    /// the store that minted it, or the root for a link the mount overlay
    /// minted in a listing (an entry with a mount or redirect at or
    /// beneath it).
    base: Path,
    /// The mount points and redirect sources strictly beneath `path` when
    /// the value was read: the entries the overlay then listed as its own
    /// links. Later reads inside the register decide by these, not by the
    /// mounts of the moment.
    routes: Vec<Path>,
}

impl StoreContext<CoreReplStoreFactory> {
    /// Create a new context with the default factory and the
    /// [`DEFAULT_MOUNTS`].
    ///
    /// A default mount that fails to come up is skipped and recorded as a
    /// warning; see [`take_warnings`](Self::take_warnings).
    pub fn new() -> Self {
        Self::with_factory_and_mounts(CoreReplStoreFactory, true)
    }
}

const REGISTERS: [&str; 2] = ["ctx", "registers"];

fn registers_root() -> Path {
    path!("ctx/registers")
}

/// The register a store path is in (its component under `ctx/registers`).
fn register_key(path: &Path) -> Option<String> {
    let root = registers_root();
    (path.len() > root.len() && path.has_prefix(&root)).then(|| path[root.len()].to_string())
}

/// Check if a path string refers to a register (starts with @)
pub fn is_register_path(path_str: &str) -> bool {
    path_str.starts_with('@')
}

/// Parse a register path into (register_name, sub_path)
fn parse_register_path(path_str: &str) -> Option<(String, Path)> {
    if !path_str.starts_with('@') {
        return None;
    }

    let without_at = &path_str[1..];
    match without_at.split_once('/') {
        Some((name, sub_path)) => Some((name.to_string(), Path::parse(sub_path).ok()?)),
        None => Some((without_at.to_string(), path!(""))),
    }
}

/// The store path a register reference (`@`, `@name`, `@name/sub`) names.
///
/// `name` is the register's name, addressed by its
/// [`PathComponent::encode`] spelling (so `@my-reg` works); `sub` is a
/// path into its value.
pub fn register_store_path(path_str: &str) -> Result<Path, ContextError> {
    let (name, sub_path) = parse_register_path(path_str)
        .ok_or_else(|| ContextError::InvalidPath("Invalid register path".to_string()))?;
    if name.is_empty() {
        return Ok(registers_root());
    }
    Ok(registers_root()
        .child(PathComponent::encode(&name))
        .join(&sub_path))
}

impl StoreContext<ConfinedReplStoreFactory> {
    /// A context whose every mount is confined by `factory` (see
    /// [`ConfinedReplStoreFactory`]), with the [`DEFAULT_MOUNTS`] it
    /// permits: `/ctx/sys` is rooted, and the default HTTP brokers are left
    /// out unless the factory allows the network. `help` describes the
    /// mounts it made, `/ctx/sys` as confined to the root.
    pub fn confined(factory: ConfinedReplStoreFactory) -> Self {
        let mut ctx = Self::with_factory(factory);
        let sys = format!(
            "System primitives (env, time, random, proc, fs); filesystem confined to {}",
            ctx.store.factory().root().display()
        );
        ctx.mount_summaries.insert("ctx/sys", sys);
        let permitted: Vec<MountConfig> = DEFAULT_MOUNTS
            .iter()
            .filter_map(|mount| match mount.kind {
                DefaultMountKind::Config(config) => Some(config()),
                DefaultMountKind::Help => None,
            })
            .filter(|config| ctx.store.factory().permits(config))
            .collect();
        ctx.with_default_mounts(|config| permitted.contains(config))
    }
}

impl<F: StoreFactory<Config = MountConfig>> StoreContext<F> {
    /// Create a context with a custom factory and optionally the
    /// [`DEFAULT_MOUNTS`].
    ///
    /// If `mount_defaults` is false, the context starts with no mounts. A
    /// default mount that fails is skipped and recorded as a warning.
    pub fn with_factory_and_mounts(factory: F, mount_defaults: bool) -> Self {
        let ctx = Self::with_factory(factory);
        if !mount_defaults {
            return ctx;
        }
        ctx.with_default_mounts(|_| true)
    }

    /// Mount the [`DEFAULT_MOUNTS`] whose config `wanted` accepts (the help
    /// store always), then index their docs.
    fn with_default_mounts(mut self, wanted: impl Fn(&MountConfig) -> bool) -> Self {
        let ctx = &mut self;
        for mount in DEFAULT_MOUNTS {
            let result = match mount.kind {
                DefaultMountKind::Config(config) if !wanted(&config()) => continue,
                DefaultMountKind::Config(config) => ctx.store.mount(mount.name, config()),
                DefaultMountKind::Help => {
                    let state = Arc::new(RwLock::new(HelpStoreState::new()));
                    ctx.help_state = Some(Arc::clone(&state));
                    ctx.store
                        .mount_store(mount.name, Box::new(HelpStore::with_shared_state(state)))
                }
            };
            if let Err(e) = result {
                ctx.warnings
                    .push(format!("failed to mount /{}: {}", mount.name, e));
            }
        }
        // The help store is mounted last, so index everything before it.
        for mount in DEFAULT_MOUNTS {
            ctx.index_mount(mount.name);
        }
        self
    }
}

impl<F: StoreFactory> StoreContext<F> {
    /// Create a context with a custom factory and no mounts.
    ///
    /// This is useful for testing when you want full control over what stores
    /// are mounted.
    pub fn with_factory(factory: F) -> Self {
        Self {
            store: MountStore::new(factory),
            current_path: path!(""),
            help_state: None,
            warnings: Vec::new(),
            register_sources: BTreeMap::new(),
            mount_summaries: BTreeMap::new(),
        }
    }

    /// The [`DEFAULT_MOUNTS`] this context has mounted, each with the
    /// summary `help` shows for it.
    pub(crate) fn default_mount_summaries(&self) -> Vec<(&'static str, String)> {
        let mounted = self.store.list_mounts();
        DEFAULT_MOUNTS
            .iter()
            .filter(|mount| mounted.iter().any(|(name, _)| name == mount.name))
            .map(|mount| {
                let summary = self
                    .mount_summaries
                    .get(mount.name)
                    .cloned()
                    .unwrap_or_else(|| mount.summary.to_string());
                (mount.name, summary)
            })
            .collect()
    }

    /// Take the warnings recorded since the last call (for example, default
    /// mounts that failed to come up).
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    /// Number of mounts, including ones made by writing `ctx/mounts/<name>`.
    pub fn mount_count(&self) -> usize {
        self.store.list_mounts().len()
    }

    /// The shared help state, if the help store is mounted. The state is
    /// plain data updated one topic at a time, so a writer that panicked
    /// mid-update cannot leave anything worth refusing over.
    fn help_guard(&self) -> Option<std::sync::RwLockWriteGuard<'_, HelpStoreState>> {
        self.help_state
            .as_ref()
            .map(|state| state.write().unwrap_or_else(PoisonError::into_inner))
    }

    /// Index one newly mounted store's docs as a help topic.
    ///
    /// Only the new mount's `docs` is read — the index is a cache, and other
    /// mounts are never re-read. A store that serves no docs is no topic.
    fn index_mount(&mut self, name: &str) {
        if self.help_state.is_none() {
            return;
        }
        let Ok(mount_path) = Path::parse(name) else {
            return;
        };
        // The redirect at the topic's listed address,
        // `ctx/help/{encode(name)}`; reserved names have none.
        let Some((from, to, mode)) = self.store.help_redirect(name) else {
            return;
        };
        let Some(manifest) = self
            .store
            .read(&to)
            .ok()
            .flatten()
            .and_then(|record| record.into_value(&NoCodec).ok())
        else {
            return;
        };
        // Topic name: /ctx/help/ctx/sys -> "ctx/sys"
        let topic = mount_path.to_string();
        if let Some(mut guard) = self.help_guard() {
            // The mount store gives reserved names no redirect, so these
            // cannot be refused here.
            let indexed = guard.index_docs(&topic, Some(manifest)).and_then(|()| {
                guard.register_redirect(&topic, &format!("/{from}"), &format!("/{to}"), mode)
            });
            debug_assert!(indexed.is_ok(), "{indexed:?}");
        }
    }

    /// Drop an unmounted store's help topic.
    fn unindex_mount(&mut self, name: &str) {
        let Ok(mount_path) = Path::parse(name) else {
            return;
        };
        if let Some(mut guard) = self.help_guard() {
            guard.unindex_docs(&mount_path.to_string());
        }
    }

    /// Mount a store at a path.
    ///
    /// After mounting, the new store's docs (if any) join the help index.
    pub fn mount(&mut self, path: &str, config: F::Config) -> Result<(), ContextError> {
        self.store.mount(path, config)?;
        self.index_mount(path);
        Ok(())
    }

    /// Mount an already-built store at a path (it lists with a `null`
    /// config, like the built-in help store). After mounting, its docs (if
    /// any) join the help index.
    pub fn mount_store(
        &mut self,
        path: &str,
        store: structfs_core_store::overlay_store::StoreBox,
    ) -> Result<(), ContextError> {
        self.store.mount_store(path, store)?;
        self.index_mount(path);
        Ok(())
    }

    /// Unmount a store at a path, removing its help topic.
    pub fn unmount(&mut self, path: &str) -> Result<(), ContextError> {
        self.store.unmount(path)?;
        self.unindex_mount(path);
        Ok(())
    }

    /// Read from a register path (`@`, `@name`, `@name/sub/path`).
    ///
    /// Reads from the mounted RegisterStore at `/ctx/registers/`.
    pub fn read_register(&mut self, path_str: &str) -> Result<Option<Value>, ContextError> {
        let register_path = register_store_path(path_str)?;
        self.read(&register_path)
    }

    /// Write to a register path. `@name` replaces the register;
    /// `@name/sub/path` sets a child inside its value.
    ///
    /// Writes to the mounted RegisterStore at `/ctx/registers/`.
    pub fn write_register(&mut self, path_str: &str, value: Value) -> Result<Path, ContextError> {
        let register_path = register_store_path(path_str)?;
        if register_path.len() == REGISTERS.len() {
            return Err(ContextError::InvalidPath(
                "Cannot write to register root. Use @name to specify a register.".to_string(),
            ));
        }
        self.write(&register_path, value)
    }

    /// Store a value directly in a register by name.
    ///
    /// Convenience method that writes to `/ctx/registers/{name}`.
    pub fn set_register(&mut self, name: &str, value: Value) -> Result<(), ContextError> {
        self.write_register(&format!("@{name}"), value).map(|_| ())
    }

    /// Get a value from a register by name.
    ///
    /// Convenience method that reads from `/ctx/registers/{name}`.
    pub fn get_register(&mut self, name: &str) -> Result<Option<Value>, ContextError> {
        self.read_register(&format!("@{name}"))
    }

    /// Store `value`, read from `source`, in a register, remembering where
    /// it came from so a Reference in it dereferences correctly
    /// ([`dereference`](Self::dereference)).
    pub fn set_register_from(
        &mut self,
        name: &str,
        value: Value,
        source: &Path,
    ) -> Result<(), ContextError> {
        let register = register_store_path(&format!("@{name}"))?;
        self.write_from(&register, value, source).map(|_| ())
    }

    /// [`write`](Self::write) `value`, read from `source`, to `path`. When
    /// `path` is a whole register, it remembers where the value came from
    /// (`source` inside another register carries that register's origin),
    /// as [`set_register_from`](Self::set_register_from) does.
    pub fn write_from(
        &mut self,
        path: &Path,
        value: Value,
        source: &Path,
    ) -> Result<Path, ContextError> {
        let origin = self.source_of(source);
        let written = self.write(path, value)?;
        let whole_register = path.len() == registers_root().len() + 1;
        if let (true, Some(key), Some(origin)) = (whole_register, register_key(path), origin) {
            self.register_sources.insert(key, origin);
        }
        Ok(written)
    }

    /// Where a value read at `read` came from, resolved now: the path
    /// itself, based on its store's mount point, with the routes beneath it
    /// as they are now; or, inside a register, that register's source
    /// joined with the rest, keeping the register's base — unless the rest
    /// lands on an entry that had a route at or beneath it when the
    /// register was captured, which the overlay listed as a root-relative
    /// link. `None` inside a register with no recorded source.
    fn source_of(&self, read: &Path) -> Option<RegisterSource> {
        let Some(key) = register_key(read) else {
            return Some(RegisterSource {
                path: read.clone(),
                base: self.minting_root(read),
                routes: self
                    .routes()
                    .filter(|route| route.has_prefix(read) && route != read)
                    .collect(),
            });
        };
        let origin = self.register_sources.get(&key)?;
        let rest = read.slice(registers_root().len() + 1, read.len());
        let path = origin.path.join(&rest);
        let beneath: Vec<Path> = origin
            .routes
            .iter()
            .filter(|route| route.has_prefix(&path))
            .cloned()
            .collect();
        let base = if !rest.is_empty() && !beneath.is_empty() {
            path!("")
        } else {
            origin.base.clone()
        };
        let routes = beneath.into_iter().filter(|route| route != &path).collect();
        Some(RegisterSource { path, base, routes })
    }

    /// Every path the mount overlay routes: mount points and redirect
    /// sources.
    fn routes(&self) -> impl Iterator<Item = Path> {
        let mounts = self.store.list_mounts();
        let redirects = self.store.list_redirects();
        mounts
            .into_iter()
            .filter_map(|(name, _)| Path::parse(&name).ok())
            .chain(redirects.into_iter().map(|(from, _, _)| from))
    }

    /// The path a register's value names, as `*@name` uses it: a string is
    /// the path itself; a Reference (`{path, type?}`) is its path rebased
    /// on the mount point of the store it was read from, as resolved when
    /// the register was captured (the root when it was not captured from a
    /// read). `None` for anything else.
    pub fn dereference(&self, name: &str, value: &Value) -> Option<String> {
        if let Value::String(s) = value {
            return Some(s.clone());
        }
        let reference = Reference::from_value(value)?;
        let target = Path::parse(&reference.path).ok()?;
        let base = register_store_path(&format!("@{name}"))
            .ok()
            .as_ref()
            .and_then(register_key)
            .and_then(|key| self.register_sources.get(&key))
            .map(|origin| origin.base.clone())
            .unwrap_or_else(|| path!(""));
        Some(format!("/{}", base.join(&target)))
    }

    /// The mount point of the store that serves `path`: the longest
    /// mounted prefix, after following a docs redirect (`ctx/help/x` reads
    /// the docs of the store at `x`); the root when no mount covers it
    /// (the overlay's own listings are root-relative).
    fn minting_root(&self, path: &Path) -> Path {
        let mut path = path.clone();
        for (from, to, _) in self.store.list_redirects() {
            if path.has_prefix(&from) {
                path = to.join(&path.slice(from.len(), path.len()));
                break;
            }
        }
        self.store
            .list_mounts()
            .into_iter()
            .filter_map(|(name, _)| Path::parse(&name).ok())
            .filter(|mount| path.has_prefix(mount))
            .max_by_key(Path::len)
            .unwrap_or_else(|| path!(""))
    }

    /// List all register names.
    ///
    /// Reads from `/ctx/registers/`, a map keyed by register name.
    pub fn list_registers(&mut self) -> Vec<String> {
        match self.store.read(&registers_root()) {
            Ok(Some(record)) => match record.into_value(&NoCodec) {
                Ok(Value::Map(map)) => map.into_keys().collect(),
                _ => vec![],
            },
            _ => vec![],
        }
    }

    /// Get the current path
    pub fn current_path(&self) -> &Path {
        &self.current_path
    }

    /// Set the current path
    pub fn set_current_path(&mut self, path: Path) {
        self.current_path = path;
    }

    /// Resolve a path relative to the current path.
    ///
    /// A leading `/` makes the path absolute; otherwise it starts at the
    /// current path. Resolution is component-wise: empty and `.`
    /// components are skipped, `..` drops the last component (never past
    /// the root), and every other component must be a valid path
    /// component.
    pub fn resolve_path(&self, path_str: &str) -> Result<Path, ContextError> {
        let (mut components, relative): (Vec<String>, &str) = match path_str.strip_prefix('/') {
            Some(stripped) => (Vec::new(), stripped),
            None => (
                self.current_path.iter().map(str::to_string).collect(),
                path_str,
            ),
        };
        for component in relative.split('/') {
            match component {
                "" | "." => {}
                ".." => {
                    components.pop();
                }
                other => components.push(other.to_string()),
            }
        }
        Path::try_from_components(components)
            .map_err(|e| ContextError::InvalidPath(format!("{}", e)))
    }

    /// Read Value from a path
    pub fn read(&mut self, path: &Path) -> Result<Option<Value>, ContextError> {
        let record = self.store.read(path)?;
        match record {
            Some(r) => Ok(Some(r.into_value(&NoCodec)?)),
            None => Ok(None),
        }
    }

    /// Write Value to a path.
    ///
    /// Writes to `ctx/mounts/<name>` mount or unmount a store, so they also
    /// add or drop its help topic.
    pub fn write(&mut self, path: &Path, value: Value) -> Result<Path, ContextError> {
        let unmounting = value.is_null();
        // Resolve the mount name as the mount store will (a spelled name
        // decodes), before the write changes which names exist.
        let mount_name = self.store.mount_name_of(path)?;
        let written = self.store.write(path, Record::parsed(value))?;
        // A register rewritten any other way no longer holds what was read.
        if path == &registers_root() {
            self.register_sources.clear();
        } else if let Some(key) = register_key(path) {
            self.register_sources.remove(&key);
        }
        if let Some(name) = mount_name {
            if unmounting {
                self.unindex_mount(&name);
            } else {
                self.index_mount(&name);
            }
        }
        Ok(written)
    }

    /// The child names at a path.
    ///
    /// Paths between mounts (`/`, `/ctx`) are not routed to any store; there
    /// the children are the next components of the mount names.
    pub fn read_children(&mut self, path: &Path) -> Result<Option<Vec<String>>, ContextError> {
        match self.store.read_children(path) {
            Err(CoreError::NoRoute { .. }) => {
                let mut names: Vec<String> = self
                    .store
                    .list_mounts()
                    .into_iter()
                    .filter_map(|(name, _)| Path::parse(&name).ok())
                    .chain(std::iter::once(path!("ctx/mounts")))
                    .filter(|mount| mount.len() > path.len() && mount.has_prefix(path))
                    .map(|mount| mount[path.len()].to_string())
                    .collect();
                names.sort();
                names.dedup();
                if names.is_empty() {
                    // Nothing mounted below either: report the routing error.
                    Ok(self.store.read_children(path)?)
                } else {
                    Ok(Some(names))
                }
            }
            other => Ok(other?),
        }
    }
}

impl Default for StoreContext<CoreReplStoreFactory> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::path;

    // RegisterStore tests
    #[test]
    fn register_store_new() {
        let store = RegisterStore::new();
        assert!(store.list().is_empty());
    }

    #[test]
    fn register_store_default() {
        let store: RegisterStore = Default::default();
        assert!(store.list().is_empty());
    }

    #[test]
    fn register_store_get_set() {
        let mut store = RegisterStore::new();
        store.set("foo", Value::String("bar".to_string())).unwrap();
        assert_eq!(store.get("foo"), Some(&Value::String("bar".to_string())));
        assert_eq!(store.get("nonexistent"), None);
        // `docs` is the store's documentation, never a register.
        assert!(matches!(
            store.set("docs", Value::Null),
            Err(CoreError::InvalidArgument { .. })
        ));
        assert!(matches!(
            store.write(&path!("docs"), Record::parsed(Value::Null)),
            Err(CoreError::InvalidArgument { .. })
        ));
        assert!(matches!(
            store.write(&path!("docs/deep"), Record::parsed(Value::Null)),
            Err(CoreError::InvalidArgument { .. })
        ));
    }

    #[test]
    fn register_store_list() {
        let mut store = RegisterStore::new();
        store.set("a", Value::Integer(1)).unwrap();
        store.set("b", Value::Integer(2)).unwrap();
        let list = store.list();
        assert_eq!(list.len(), 2);
        assert!(list.contains(&&"a".to_string()));
        assert!(list.contains(&&"b".to_string()));
    }

    #[test]
    fn register_store_read_root() {
        let mut store = RegisterStore::new();
        store.set("x", Value::Integer(42)).unwrap();
        store.set("y", Value::Integer(99)).unwrap();
        let result = store.read(&path!("")).unwrap().unwrap();
        let value = result.into_value(&NoCodec).unwrap();
        let Value::Map(map) = value else {
            panic!("Expected map")
        };
        assert_eq!(map.len(), 2);
        assert_eq!(
            map.get("x"),
            Some(&Reference::with_type("x", "register").to_value())
        );
    }

    #[test]
    fn register_store_read_register() {
        let mut store = RegisterStore::new();
        store
            .set("test", Value::String("hello".to_string()))
            .unwrap();
        let result = store.read(&path!("test")).unwrap().unwrap();
        let value = result.into_value(&NoCodec).unwrap();
        assert_eq!(value, Value::String("hello".to_string()));
    }

    #[test]
    fn register_store_read_nonexistent() {
        let mut store = RegisterStore::new();
        let result = store.read(&path!("nonexistent")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn register_store_read_nested_map() {
        let mut store = RegisterStore::new();
        let mut map = BTreeMap::new();
        map.insert("inner".to_string(), Value::String("value".to_string()));
        store.set("outer", Value::Map(map)).unwrap();

        let result = store.read(&path!("outer/inner")).unwrap().unwrap();
        let value = result.into_value(&NoCodec).unwrap();
        assert_eq!(value, Value::String("value".to_string()));
    }

    #[test]
    fn register_store_read_nested_array() {
        let mut store = RegisterStore::new();
        store
            .set(
                "arr",
                Value::Array(vec![
                    Value::Integer(10),
                    Value::Integer(20),
                    Value::Integer(30),
                ]),
            )
            .unwrap();

        let result = store.read(&path!("arr/1")).unwrap().unwrap();
        let value = result.into_value(&NoCodec).unwrap();
        assert_eq!(value, Value::Integer(20));
    }

    #[test]
    fn register_store_read_nested_invalid_path() {
        let mut store = RegisterStore::new();
        store.set("scalar", Value::Integer(42)).unwrap();
        let result = store.read(&path!("scalar/invalid")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn register_store_read_nested_array_invalid_index() {
        let mut store = RegisterStore::new();
        store
            .set("arr", Value::Array(vec![Value::Integer(1)]))
            .unwrap();
        let result = store.read(&path!("arr/notanumber")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn register_store_read_nested_array_out_of_bounds() {
        let mut store = RegisterStore::new();
        store
            .set("arr", Value::Array(vec![Value::Integer(1)]))
            .unwrap();
        let result = store.read(&path!("arr/100")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn register_store_write_register() {
        let mut store = RegisterStore::new();
        let result = store
            .write(&path!("newreg"), Record::parsed(Value::Integer(123)))
            .unwrap();
        assert_eq!(result.to_string(), "newreg");
        assert_eq!(store.get("newreg"), Some(&Value::Integer(123)));
    }

    #[test]
    fn register_store_write_root_error() {
        let mut store = RegisterStore::new();
        let result = store.write(&path!(""), Record::parsed(Value::Null));
        assert!(result.is_err());
    }

    #[test]
    fn register_store_has_docs() {
        let mut store = RegisterStore::new();
        let result = store.read(&path!("docs")).unwrap().unwrap();
        let value = result.into_value(&NoCodec).unwrap();

        match value {
            Value::Map(map) => {
                assert_eq!(map.get("title"), Some(&Value::String("Registers".into())));
                assert!(map.contains_key("syntax"));
                assert!(map.contains_key("examples"));
                assert!(map.contains_key("keywords"));
            }
            _ => panic!("Expected map"),
        }
    }

    // StoreContext tests
    #[test]
    fn test_register_write_read() {
        let mut ctx = StoreContext::new();
        ctx.set_register("foo", Value::String("bar".to_string()))
            .unwrap();
        let value = ctx.get_register("foo").unwrap().unwrap();
        assert_eq!(value, Value::String("bar".to_string()));
    }

    #[test]
    fn test_register_list() {
        let mut ctx = StoreContext::new();
        ctx.set_register("a", Value::Integer(1)).unwrap();
        ctx.set_register("b", Value::Integer(2)).unwrap();
        let list = ctx.list_registers();
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn set_register_reports_failures() {
        // Without a register store mounted the write has nowhere to go.
        let mut ctx = StoreContext::with_factory(CoreReplStoreFactory);
        assert!(ctx.set_register("a", Value::Integer(1)).is_err());
        assert!(ctx.get_register("a").is_err());
        let mut ctx = StoreContext::new();
        assert!(ctx.set_register("", Value::Integer(1)).is_err());
    }

    #[test]
    fn nested_register_write_sets_a_child() {
        let mut ctx = StoreContext::new();
        ctx.write_register(
            "@foo",
            Value::Map(btree! {"keep".into() => Value::Integer(1)}),
        )
        .unwrap();
        ctx.write_register("@foo/bar", Value::Integer(2)).unwrap();
        assert_eq!(
            ctx.get_register("foo").unwrap(),
            Some(Value::Map(btree! {
                "keep".into() => Value::Integer(1),
                "bar".into() => Value::Integer(2),
            }))
        );
        // A missing register is created as a map.
        ctx.write_register("@fresh/a/b", Value::Bool(true)).unwrap();
        assert_eq!(
            ctx.read_register("@fresh/a/b").unwrap(),
            Some(Value::Bool(true))
        );
        // Setting a child of a scalar is an error, and leaves it intact.
        ctx.write_register("@n", Value::Integer(7)).unwrap();
        let err = ctx.write_register("@n/x", Value::Integer(1)).unwrap_err();
        assert!(
            matches!(err, ContextError::Store(CoreError::Conflict { .. })),
            "{err:?}"
        );
        assert_eq!(ctx.get_register("n").unwrap(), Some(Value::Integer(7)));
    }

    #[test]
    fn null_deletes_registers_and_nodes_inside_them() {
        let mut ctx = StoreContext::new();
        ctx.write_register(
            "@doc",
            Value::Map(btree! {
                "keep".into() => Value::Integer(1),
                "drop".into() => Value::Map(btree! {"deep".into() => Value::Integer(2)}),
                "list".into() => Value::Array(vec![Value::from("a"), Value::from("b")]),
            }),
        )
        .unwrap();

        // A sub-path deletes that node only.
        ctx.write_register("@doc/drop", Value::Null).unwrap();
        // The last array element goes, as `Value::remove` does it.
        ctx.write_register("@doc/list/1", Value::Null).unwrap();
        let mut expected = Value::Map(btree! {
            "keep".into() => Value::Integer(1),
            "drop".into() => Value::Map(btree! {"deep".into() => Value::Integer(2)}),
            "list".into() => Value::Array(vec![Value::from("a"), Value::from("b")]),
        });
        expected.remove(&path!("drop")).unwrap();
        expected.remove(&path!("list/1")).unwrap();
        assert_eq!(ctx.get_register("doc").unwrap(), Some(expected));
        // Any other array element follows `Value::remove` too: refused or
        // removed exactly as it would be.
        ctx.write_register(
            "@arr",
            Value::Array(vec![Value::from(1i64), Value::from(2i64)]),
        )
        .unwrap();
        let mut probe = Value::Array(vec![Value::from(1i64), Value::from(2i64)]);
        let core = probe.remove(&path!("0"));
        let repl = ctx.write_register("@arr/0", Value::Null);
        assert_eq!(core.is_err(), repl.is_err(), "{core:?} vs {repl:?}");
        assert_eq!(ctx.get_register("arr").unwrap(), Some(probe));
        ctx.write_register("@arr", Value::Null).unwrap();
        // Deleting what is absent is a no-op, in a register or not.
        ctx.write_register("@doc/nothing", Value::Null).unwrap();
        ctx.write_register("@ghost/x", Value::Null).unwrap();
        assert!(!ctx.list_registers().contains(&"ghost".to_string()));

        // `@name` null and the store path both drop the register.
        ctx.write_register("@doc", Value::Null).unwrap();
        assert_eq!(ctx.get_register("doc").unwrap(), None);
        ctx.set_register("other", Value::Integer(3)).unwrap();
        ctx.write(&path!("ctx/registers/other"), Value::Null)
            .unwrap();
        assert!(ctx.list_registers().is_empty());

        // Through the command line too.
        crate::commands::execute("write @x 1", &mut ctx);
        crate::commands::execute("write @x null", &mut ctx);
        assert_eq!(ctx.get_register("x").unwrap(), None);

        // The store follows the conventions conformance certifies.
        let mut store = RegisterStore::new();
        store.set("r", Value::map()).unwrap();
        store
            .write(&path!("r/a/b"), Record::parsed(Value::Integer(1)))
            .unwrap();
        store
            .write(&path!("r/a"), Record::parsed(Value::Null))
            .unwrap();
        assert_eq!(store.get("r"), Some(&Value::map()));
        store
            .write(&path!("r"), Record::parsed(Value::Null))
            .unwrap();
        assert!(store.read(&path!("r")).unwrap().is_none());
    }

    #[test]
    fn register_names_are_addressed_by_their_spelling() {
        let mut ctx = StoreContext::new();
        ctx.write_register("@my-reg", Value::Integer(1)).unwrap();
        assert_eq!(ctx.list_registers(), ["my-reg"]);
        assert_eq!(
            ctx.read_register("@my-reg").unwrap(),
            Some(Value::Integer(1))
        );
        let spelled = path!("ctx/registers").child(PathComponent::encode("my-reg"));
        assert_eq!(ctx.read(&spelled).unwrap(), Some(Value::Integer(1)));
    }

    #[test]
    fn default_context_has_no_warnings_and_counts_its_mounts() {
        let mut ctx = StoreContext::new();
        assert!(ctx.take_warnings().is_empty());
        assert_eq!(ctx.mount_count(), DEFAULT_MOUNTS.len());
        ctx.mount("extra", MountConfig::Memory).unwrap();
        assert_eq!(ctx.mount_count(), DEFAULT_MOUNTS.len() + 1);
        ctx.write(
            &path!("ctx/mounts/other"),
            MountConfig::Memory.to_value().unwrap(),
        )
        .unwrap();
        assert_eq!(ctx.mount_count(), DEFAULT_MOUNTS.len() + 2);
        ctx.unmount("extra").unwrap();
        assert_eq!(ctx.mount_count(), DEFAULT_MOUNTS.len() + 1);
    }

    #[test]
    fn failed_default_mount_is_a_warning_not_a_print() {
        struct NoSys;
        impl StoreFactory for NoSys {
            type Config = MountConfig;
            fn create(
                &self,
                config: &MountConfig,
            ) -> Result<structfs_core_store::overlay_store::StoreBox, CoreError> {
                if *config == MountConfig::Sys {
                    return Err(CoreError::invalid_argument("no sys here"));
                }
                CoreReplStoreFactory.create(config)
            }
            fn config_from_value(&self, value: Value) -> Result<MountConfig, CoreError> {
                MountConfig::from_value(value)
            }
            fn config_to_value(&self, config: &MountConfig) -> Result<Value, CoreError> {
                config.to_value()
            }
        }
        let mut ctx = StoreContext::with_factory_and_mounts(NoSys, true);
        let warnings = ctx.take_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("/ctx/sys") && warnings[0].contains("no sys here"));
        assert!(ctx.take_warnings().is_empty());
        assert_eq!(ctx.mount_count(), DEFAULT_MOUNTS.len() - 1);
    }

    #[test]
    fn mount_changes_read_only_the_changed_mounts_docs() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// A store whose `docs` reads are counted.
        struct Documented(Arc<AtomicUsize>);
        impl Reader for Documented {
            fn read(&mut self, from: &Path) -> Result<Option<Record>, CoreError> {
                if from.len() == 1 && &from[0] == "docs" {
                    self.0.fetch_add(1, Ordering::SeqCst);
                    return Ok(Some(Record::parsed(Value::Map(btree! {
                        "title".into() => Value::from("Counted"),
                    }))));
                }
                Ok(None)
            }
        }
        impl Writer for Documented {
            fn write(&mut self, to: &Path, _: Record) -> Result<Path, CoreError> {
                Ok(to.clone())
            }
        }
        /// Memory mounts become counted stores sharing one counter.
        struct Counting(Arc<AtomicUsize>);
        impl StoreFactory for Counting {
            type Config = MountConfig;
            fn create(
                &self,
                config: &MountConfig,
            ) -> Result<structfs_core_store::overlay_store::StoreBox, CoreError> {
                match config {
                    MountConfig::Memory => Ok(Box::new(Documented(Arc::clone(&self.0)))),
                    other => CoreReplStoreFactory.create(other),
                }
            }
            fn config_from_value(&self, value: Value) -> Result<MountConfig, CoreError> {
                MountConfig::from_value(value)
            }
            fn config_to_value(&self, config: &MountConfig) -> Result<Value, CoreError> {
                config.to_value()
            }
        }

        let reads = Arc::new(AtomicUsize::new(0));
        let mut ctx = StoreContext::with_factory_and_mounts(Counting(Arc::clone(&reads)), true);
        ctx.mount("a", MountConfig::Memory).unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 1);
        // Mounting and unmounting others never re-reads `a`.
        ctx.mount("b", MountConfig::Memory).unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 2);
        ctx.write(&path!("ctx/mounts/c"), MountConfig::Sys.to_value().unwrap())
            .unwrap();
        ctx.unmount("b").unwrap();
        ctx.write(&path!("ctx/mounts/c"), Value::Null).unwrap();
        assert_eq!(reads.load(Ordering::SeqCst), 2);

        let topics = help_topics(&mut ctx);
        assert!(topics.contains(&"a".to_string()));
        assert!(!topics.contains(&"b".to_string()));
        assert!(!topics.contains(&"c".to_string()));
        assert!(topics.contains(&"ctx/sys".to_string()));
    }

    /// The topic names `read /ctx/help` lists (the keys of its map).
    fn help_topics<F: StoreFactory>(ctx: &mut StoreContext<F>) -> Vec<String> {
        match ctx.read(&path!("ctx/help")).unwrap().unwrap() {
            Value::Map(map) => map.into_keys().collect(),
            other => panic!("Expected a topic map, got {other:?}"),
        }
    }

    #[test]
    fn mounting_by_write_updates_help_topics() {
        let mut ctx = StoreContext::new();
        ctx.write(&path!("ctx/mounts/ctx/sys"), Value::Null)
            .unwrap();
        assert!(!help_topics(&mut ctx).contains(&"ctx/sys".to_string()));
        ctx.write(
            &path!("ctx/mounts/ctx/sys"),
            MountConfig::Sys.to_value().unwrap(),
        )
        .unwrap();
        let topics = help_topics(&mut ctx);
        assert!(topics.contains(&"ctx/sys".to_string()), "{topics:?}");
    }

    #[test]
    fn mounting_and_unmounting_through_a_spelling_tracks_the_help_topic() {
        use structfs_core_store::conformance::{check_read_consistency_with, ReadConsistency};

        let mut ctx = StoreContext::new();
        let spelled = path!("ctx/mounts").child(PathComponent::encode("data/x"));
        let walk_help = |ctx: &mut StoreContext| {
            for root in ["ctx/help", "ctx/help/meta"] {
                // Topic links at `ctx/help` are minted by the mount overlay
                // (base ""); `meta`'s are the help store's own.
                let (depth, base) = if root == "ctx/help" {
                    (1, path!(""))
                } else {
                    (4, path!("ctx/help"))
                };
                let options = ReadConsistency::new(depth).with_link_base(base);
                check_read_consistency_with(&mut ctx.store, &Path::parse(root).unwrap(), &options);
            }
        };
        let meta_topics = |ctx: &mut StoreContext| match ctx.read(&path!("ctx/help/meta")).unwrap()
        {
            Some(Value::Map(map)) => map.into_keys().collect::<Vec<_>>(),
            other => panic!("expected meta map, got {other:?}"),
        };

        ctx.write(&spelled, MountConfig::Sys.to_value().unwrap())
            .unwrap();
        assert!(help_topics(&mut ctx).contains(&"data/x".to_string()));
        assert!(meta_topics(&mut ctx).contains(&"data/x".to_string()));
        walk_help(&mut ctx);

        ctx.write(&spelled, Value::Null).unwrap();
        assert!(!help_topics(&mut ctx).contains(&"data/x".to_string()));
        assert!(!meta_topics(&mut ctx).contains(&"data/x".to_string()));
        walk_help(&mut ctx);

        // The multi-segment form cannot reach past an existing mount's
        // config: with `data` mounted, `ctx/mounts/data/x` is data's field.
        ctx.mount("data", MountConfig::Memory).unwrap();
        assert!(matches!(
            ctx.write(
                &path!("ctx/mounts/data/x"),
                MountConfig::Sys.to_value().unwrap()
            ),
            Err(ContextError::Store(CoreError::InvalidArgument { .. }))
        ));
    }

    #[test]
    fn read_children_lists_between_mounts() {
        let mut ctx = StoreContext::new();
        assert_eq!(
            ctx.read_children(&path!("")).unwrap(),
            Some(vec!["ctx".to_string()])
        );
        let ctx_children = ctx.read_children(&path!("ctx")).unwrap().unwrap();
        for name in [
            "help",
            "http",
            "http_sync",
            "mounts",
            "registers",
            "repl",
            "sys",
        ] {
            assert!(ctx_children.contains(&name.to_string()), "{ctx_children:?}");
        }
        // Inside a mount, the store answers.
        ctx.mount("data", MountConfig::Memory).unwrap();
        ctx.write(&path!("data/a/x"), Value::Integer(1)).unwrap();
        ctx.write(&path!("data/b"), Value::Integer(2)).unwrap();
        assert_eq!(
            ctx.read_children(&path!("data")).unwrap(),
            Some(vec!["a".to_string(), "b".to_string()])
        );
        assert_eq!(ctx.read_children(&path!("data/zzz")).unwrap(), None);
        // Nowhere near a mount is still a routing error.
        assert!(matches!(
            ctx.read_children(&path!("nowhere")),
            Err(ContextError::Store(CoreError::NoRoute { .. }))
        ));
    }

    #[test]
    fn test_register_via_path() {
        // Test that registers are accessible via /ctx/registers/ path
        let mut ctx = StoreContext::new();
        ctx.write(&path!("ctx/registers/test"), Value::Integer(42))
            .unwrap();
        let value = ctx.read(&path!("ctx/registers/test")).unwrap().unwrap();
        assert_eq!(value, Value::Integer(42));
    }

    #[test]
    fn test_register_list_via_path() {
        let mut ctx = StoreContext::new();
        ctx.write(&path!("ctx/registers/x"), Value::Integer(1))
            .unwrap();
        ctx.write(&path!("ctx/registers/y"), Value::Integer(2))
            .unwrap();
        let value = ctx.read(&path!("ctx/registers")).unwrap().unwrap();
        let Value::Map(map) = value else {
            panic!("Expected map")
        };
        assert_eq!(map.keys().collect::<Vec<_>>(), ["x", "y"]);
        assert_eq!(ctx.list_registers(), ["x", "y"]);
    }

    #[test]
    fn register_store_reads_back_every_listed_key() {
        use structfs_core_store::conformance::check_read_consistency;

        let mut store = RegisterStore::new();
        store
            .set(
                "alpha",
                Value::Map(btree! {
                    "list".into() => Value::Array(vec![Value::from("a"), Value::from(1i64)]),
                    "odd-key".into() => Value::from("encoded"),
                }),
            )
            .unwrap();
        store.set("beta", Value::Integer(2)).unwrap();
        // Numeric and non-component names are listed and addressed like any
        // other: by their encoded spelling, never by position.
        store.set("0", Value::from("zero")).unwrap();
        store.set("my reg", Value::from("spaced")).unwrap();
        check_read_consistency(&mut store, &path!(""), 6);
        check_read_consistency(&mut store, &path!("docs"), 6);

        let read = |store: &mut RegisterStore, at: &Path| {
            store
                .read(at)
                .unwrap()
                .and_then(|r| r.into_value(&NoCodec).ok())
        };
        assert_eq!(read(&mut store, &path!("0")), Some(Value::from("zero")));
        assert_eq!(read(&mut store, &path!("1")), None);
        let spaced = path!("").child(PathComponent::encode("my reg"));
        assert_eq!(read(&mut store, &spaced), Some(Value::from("spaced")));
        let mut names = store.read_children(&path!("")).unwrap().unwrap();
        names.sort();
        let mut expected = vec![
            "0".to_string(),
            "alpha".into(),
            "beta".into(),
            PathComponent::encode("my reg").into_string(),
        ];
        expected.sort();
        assert_eq!(names, expected);
        store
            .write(&spaced, Record::parsed(Value::from("again")))
            .unwrap();
        assert_eq!(store.get("my reg"), Some(&Value::from("again")));
        assert_eq!(
            read(&mut store, &path!("docs/title")),
            Some(Value::from("Registers"))
        );
        assert_eq!(
            read(&mut store, &path!("alpha/list/0")),
            Some(Value::from("a"))
        );
    }

    #[test]
    fn test_resolve_absolute_path() {
        let ctx = StoreContext::new();
        let path = ctx.resolve_path("/foo/bar").unwrap();
        assert_eq!(path.to_string(), "foo/bar");
    }

    #[test]
    fn test_resolve_relative_path() {
        let mut ctx = StoreContext::new();
        ctx.set_current_path(path!("foo"));
        let path = ctx.resolve_path("bar").unwrap();
        assert_eq!(path.to_string(), "foo/bar");
    }

    #[test]
    fn test_resolve_empty_path() {
        let mut ctx = StoreContext::new();
        ctx.set_current_path(path!("foo"));
        let path = ctx.resolve_path("").unwrap();
        assert_eq!(path.to_string(), "foo");
    }

    #[test]
    fn test_resolve_dot_path() {
        let mut ctx = StoreContext::new();
        ctx.set_current_path(path!("foo"));
        let path = ctx.resolve_path(".").unwrap();
        assert_eq!(path.to_string(), "foo");
    }

    #[test]
    fn test_resolve_root_path() {
        let mut ctx = StoreContext::new();
        ctx.set_current_path(path!("foo/bar"));
        let path = ctx.resolve_path("/").unwrap();
        assert_eq!(path.to_string(), "");
    }

    #[test]
    fn test_resolve_parent_path() {
        let mut ctx = StoreContext::new();
        ctx.set_current_path(path!("foo/bar"));
        let path = ctx.resolve_path("..").unwrap();
        assert_eq!(path.to_string(), "foo");
    }

    #[test]
    fn test_resolve_parent_relative_path() {
        let mut ctx = StoreContext::new();
        ctx.set_current_path(path!("foo/bar/baz"));
        let path = ctx.resolve_path("../qux").unwrap();
        assert_eq!(path.to_string(), "foo/bar/qux");
    }

    #[test]
    fn test_resolve_multiple_parent_path() {
        let mut ctx = StoreContext::new();
        ctx.set_current_path(path!("a/b/c/d"));
        let path = ctx.resolve_path("../../x").unwrap();
        assert_eq!(path.to_string(), "a/b/x");
    }

    #[test]
    fn resolve_path_handles_dot_components_anywhere() {
        let mut ctx = StoreContext::new();
        ctx.set_current_path(path!("a/b/c"));
        let resolve = |s: &str| ctx.resolve_path(s).unwrap().to_string();
        assert_eq!(resolve("../.."), "a");
        assert_eq!(resolve("../../"), "a");
        assert_eq!(resolve("../../../../.."), "");
        assert_eq!(resolve("d/.."), "a/b/c");
        assert_eq!(resolve("x/../y"), "a/b/c/y");
        assert_eq!(resolve("./x"), "a/b/c/x");
        assert_eq!(resolve("/x/./y/../z"), "x/z");
        assert!(matches!(
            ctx.resolve_path("../.hidden"),
            Err(ContextError::InvalidPath(_))
        ));
    }

    #[test]
    fn test_current_path() {
        let mut ctx = StoreContext::new();
        assert_eq!(ctx.current_path().to_string(), "");
        ctx.set_current_path(path!("foo/bar"));
        assert_eq!(ctx.current_path().to_string(), "foo/bar");
    }

    #[test]
    fn test_is_register_path() {
        assert!(is_register_path("@foo"));
        assert!(is_register_path("@foo/bar"));
        assert!(!is_register_path("/foo"));
        assert!(!is_register_path("foo"));
    }

    #[test]
    fn test_parse_register_path_simple() {
        let (name, sub) = parse_register_path("@foo").unwrap();
        assert_eq!(name, "foo");
        assert!(sub.is_empty());
    }

    #[test]
    fn test_parse_register_path_with_subpath() {
        let (name, sub) = parse_register_path("@foo/bar/baz").unwrap();
        assert_eq!(name, "foo");
        assert_eq!(sub.to_string(), "bar/baz");
    }

    #[test]
    fn test_parse_register_path_empty() {
        let (name, sub) = parse_register_path("@").unwrap();
        assert_eq!(name, "");
        assert!(sub.is_empty());
    }

    #[test]
    fn test_parse_register_path_not_register() {
        let result = parse_register_path("/foo");
        assert!(result.is_none());
    }

    #[test]
    fn test_read_register() {
        let mut ctx = StoreContext::new();
        ctx.set_register("test", Value::Integer(42)).unwrap();
        let value = ctx.read_register("@test").unwrap().unwrap();
        assert_eq!(value, Value::Integer(42));
    }

    #[test]
    fn test_read_register_not_found() {
        let mut ctx = StoreContext::new();
        let value = ctx.read_register("@nonexistent").unwrap();
        assert!(value.is_none());
    }

    #[test]
    fn test_read_register_root() {
        let mut ctx = StoreContext::new();
        ctx.set_register("a", Value::Integer(1)).unwrap();
        let value = ctx.read_register("@").unwrap().unwrap();
        assert!(matches!(value, Value::Map(map) if map.len() == 1 && map.contains_key("a")));
    }

    #[test]
    fn test_write_register() {
        let mut ctx = StoreContext::new();
        let path = ctx
            .write_register("@myvar", Value::String("value".to_string()))
            .unwrap();
        // Path returned includes ctx/registers/ prefix now
        assert!(path.to_string().contains("myvar"));
        assert_eq!(
            ctx.get_register("myvar").unwrap(),
            Some(Value::String("value".to_string()))
        );
    }

    #[test]
    fn test_write_register_root_error() {
        let mut ctx = StoreContext::new();
        let result = ctx.write_register("@", Value::Null);
        assert!(result.is_err());
    }

    #[test]
    fn test_read_sys_time() {
        let mut ctx = StoreContext::new();
        let value = ctx.read(&path!("ctx/sys/time/now")).unwrap();
        assert!(value.is_some());
        match value.unwrap() {
            Value::String(s) => assert!(s.contains("T")),
            _ => panic!("Expected string"),
        }
    }

    #[test]
    fn test_read_help() {
        let mut ctx = StoreContext::new();
        let value = ctx.read(&path!("ctx/help")).unwrap();
        assert!(value.is_some());
        // HelpStore returns a map keyed by indexed topic name, each a link
        let topics = help_topics(&mut ctx);
        for topic in ["ctx/sys", "ctx/repl", "ctx/registers"] {
            assert!(
                topics.contains(&topic.to_string()),
                "Expected {topic} topic, got: {topics:?}"
            );
        }
    }

    #[test]
    fn test_read_help_via_redirect() {
        let mut ctx = StoreContext::new();
        // Reading through the redirect should work
        let value = ctx.read(&path!("ctx/help/ctx/sys")).unwrap();
        assert!(value.is_some());
        // Should get sys docs via redirect
        match value.unwrap() {
            Value::Map(map) => {
                assert!(map.contains_key("title"));
            }
            _ => panic!("Expected sys docs map"),
        }
    }

    #[test]
    fn test_read_repl_docs() {
        let mut ctx = StoreContext::new();
        // Read REPL docs directly
        let value = ctx.read(&path!("ctx/repl/docs")).unwrap();
        assert!(value.is_some());
        match value.unwrap() {
            Value::Map(map) => {
                assert_eq!(
                    map.get("title"),
                    Some(&Value::String("REPL Documentation".into()))
                );
            }
            _ => panic!("Expected REPL docs manifest"),
        }
    }

    #[test]
    fn test_read_help_meta() {
        let mut ctx = StoreContext::new();
        let value = ctx.read(&path!("ctx/help/meta")).unwrap();
        assert!(value.is_some());
        let Value::Map(redirects) = value.unwrap() else {
            panic!("Expected a map of redirects keyed by topic")
        };
        // Should have redirects for stores with docs, each with topic,
        // from, to and mode.
        let Some(Value::Map(sys)) = redirects.get("ctx/sys") else {
            panic!("Expected the ctx/sys redirect: {redirects:?}")
        };
        for key in ["topic", "from", "to", "mode"] {
            assert!(sys.contains_key(key), "{key}");
        }
        // Reached through the topic's encoded spelling.
        let at = path!("ctx/help/meta")
            .child(PathComponent::encode("ctx/sys"))
            .join(&path!("to"));
        assert_eq!(
            ctx.read(&at).unwrap(),
            Some(Value::String("/ctx/sys/docs".into()))
        );
    }

    #[test]
    fn a_captured_reference_dereferences_from_the_store_it_was_read_from() {
        let mut ctx = StoreContext::new();
        ctx.mount("data/odd", MountConfig::Memory).unwrap();
        let link = Reference::new("x/y").to_value();
        // Read beneath a mount: rebased on the longest mounted prefix.
        ctx.set_register_from("r", link.clone(), &path!("data/odd/a/b"))
            .unwrap();
        assert_eq!(
            ctx.dereference("r", &link).as_deref(),
            Some("/data/odd/x/y")
        );
        // Read through a docs redirect: the store the redirect reaches.
        let spelled = path!("ctx/help").child(PathComponent::encode("ctx/sys"));
        ctx.set_register_from("h", link.clone(), &spelled).unwrap();
        assert_eq!(ctx.dereference("h", &link).as_deref(), Some("/ctx/sys/x/y"));
        // Copied from another register: that register's base.
        ctx.set_register_from("copy", link.clone(), &path!("ctx/registers/r"))
            .unwrap();
        assert_eq!(
            ctx.dereference("copy", &link).as_deref(),
            Some("/data/odd/x/y")
        );
        // The base is frozen at capture: mounting something deeper later
        // does not change what the Reference means.
        ctx.mount("data/odd/a", MountConfig::Memory).unwrap();
        assert_eq!(
            ctx.dereference("r", &link).as_deref(),
            Some("/data/odd/x/y")
        );
        ctx.unmount("data/odd/a").unwrap();
        // Rewritten any other way: root-relative again.
        ctx.write_register("@r", link.clone()).unwrap();
        assert_eq!(ctx.dereference("r", &link).as_deref(), Some("/x/y"));
        ctx.write(&path!("ctx/registers/copy"), link.clone())
            .unwrap();
        assert_eq!(ctx.dereference("copy", &link).as_deref(), Some("/x/y"));
        // Strings pass through; anything else names no path.
        assert_eq!(
            ctx.dereference("s", &Value::from("/a")).as_deref(),
            Some("/a")
        );
        assert_eq!(ctx.dereference("n", &Value::Integer(1)), None);
    }

    #[test]
    fn overlay_links_are_judged_by_the_mounts_at_capture() {
        let mut ctx = StoreContext::new();
        ctx.mount("data/odd", MountConfig::Memory).unwrap();
        ctx.mount("data", MountConfig::Memory).unwrap();
        let listing = ctx.read(&path!("data")).unwrap().unwrap();
        ctx.set_register_from("la", listing, &path!("data"))
            .unwrap();
        // Unmounted after capture: the listing still holds the overlay's
        // root-relative link, and still means it.
        ctx.unmount("data/odd").unwrap();
        let read_at = path!("ctx/registers/la/odd");
        let link = ctx.read(&read_at).unwrap().unwrap();
        assert_eq!(link, Reference::new("data/odd").to_value());
        ctx.set_register_from("ta", link.clone(), &read_at).unwrap();
        assert_eq!(ctx.dereference("ta", &link).as_deref(), Some("/data/odd"));

        // Mounted after capture: the store's own link stays the store's.
        ctx.mount("net", MountConfig::Network(crate::NetworkConfig::memory()))
            .unwrap();
        let root = ctx.read(&path!("net")).unwrap().unwrap();
        ctx.set_register_from("n", root, &path!("net")).unwrap();
        ctx.mount("net/tcp", MountConfig::Memory).unwrap();
        let read_at = path!("ctx/registers/n/tcp");
        let link = ctx.read(&read_at).unwrap().unwrap();
        ctx.set_register_from("nt", link.clone(), &read_at).unwrap();
        assert_eq!(ctx.dereference("nt", &link).as_deref(), Some("/net/tcp"));
        // Copies carry the frozen routes: `la`'s copy still knows `odd`
        // was a mount when `la` was read.
        let copy = ctx.read(&path!("ctx/registers/la")).unwrap().unwrap();
        ctx.set_register_from("la2", copy, &path!("ctx/registers/la"))
            .unwrap();
        let read_at = path!("ctx/registers/la2/odd");
        let link = ctx.read(&read_at).unwrap().unwrap();
        ctx.set_register_from("ta2", link.clone(), &read_at)
            .unwrap();
        assert_eq!(ctx.dereference("ta2", &link).as_deref(), Some("/data/odd"));
    }

    #[test]
    fn mounted_help_and_registers_read_back_every_listed_key() {
        use structfs_core_store::conformance::{check_read_consistency_with, ReadConsistency};

        let mut ctx = StoreContext::new();
        ctx.set_register("alpha", Value::Integer(1)).unwrap();
        ctx.mount("data/odd", MountConfig::Memory).unwrap();
        // A network with a listener and a connection open.
        ctx.mount("net", MountConfig::Network(crate::NetworkConfig::memory()))
            .unwrap();
        let open = |field: &str, value: Value| {
            Value::Map(std::iter::once((field.to_string(), value)).collect())
        };
        ctx.write(&path!("net/tcp/listen"), open("port", Value::Integer(7)))
            .unwrap();
        ctx.write(
            &path!("net/tcp/connect"),
            open("to", Value::from("127.0.0.1:7")),
        )
        .unwrap();
        // (walk root, the minting store's mount point, depth). References
        // are relative to the store that minted them, so each walk resolves
        // links from its store's mount point; every link on these walks is
        // read and must agree with the child it abbreviates.
        let walks = [
            // Each topic's spelled address is a redirect to its docs, for
            // plain (`ctx/sys`... spelled) and multi-component topics alike.
            // Depth 4 walks into every topic's docs, the http brokers'
            // included.
            // Topic links are minted by the mount overlay: base "".
            ("ctx/help", "", 4),
            // The brokers hold no handles here, so no walk reaches a sync
            // `outstanding/{id}` (whose read would execute the request).
            ("ctx/http", "ctx/http", 6),
            ("ctx/http/docs", "ctx/http", 6),
            ("ctx/http_sync", "ctx/http_sync", 6),
            ("ctx/http_sync/docs", "ctx/http_sync", 6),
            ("ctx/help/meta", "ctx/help", 4),
            ("ctx/registers", "ctx/registers", 4),
            ("ctx/repl/docs", "ctx/repl", 6),
            ("ctx/mounts", "", 4),
            ("ctx/sys/fs", "ctx/sys/fs", 8),
            // The real environment: names such as `_` are listed by name
            // and read back at their `PathComponent::encode` spelling.
            ("ctx/sys/env", "ctx/sys/env", 2),
            ("ctx/sys/proc", "ctx/sys/proc", 4),
            ("ctx/sys/docs", "ctx/sys/docs", 6),
            // The network's References are relative to its mount.
            ("net", "net", 6),
        ];
        for (root, base, depth) in walks {
            let options = ReadConsistency::new(depth).with_link_base(Path::parse(base).unwrap());
            check_read_consistency_with(&mut ctx.store, &Path::parse(root).unwrap(), &options);
        }
        // The help links are real: reading one yields the topic's docs.
        let sys_link = path!("ctx/help").child(PathComponent::encode("ctx/sys"));
        assert!(matches!(
            ctx.read(&sys_link.join(&path!("title"))).unwrap(),
            Some(Value::String(title)) if title == "System Primitives"
        ));
    }

    #[test]
    fn test_read_help_search() {
        let mut ctx = StoreContext::new();
        // Search for "time" should find sys (which has time operations)
        let value = ctx.read(&path!("ctx/help/search/System")).unwrap();
        assert!(value.is_some());
        match value.unwrap() {
            Value::Map(result) => {
                assert_eq!(result.get("query"), Some(&Value::String("System".into())));
                // Should find at least sys (title is "System Primitives")
                if let Some(Value::Integer(count)) = result.get("count") {
                    assert!(*count > 0, "Expected search to find results");
                }
            }
            _ => panic!("Expected search result map"),
        }
    }

    #[test]
    fn test_dynamic_unmount_removes_help_topic() {
        let mut ctx = StoreContext::new();

        // Get initial topic count
        let initial_topics = help_topics(&mut ctx).len();

        // Unmount the sys store (has docs)
        ctx.unmount("ctx/sys").unwrap();
        let topics = help_topics(&mut ctx);
        assert!(
            topics.len() < initial_topics,
            "Unmounting sys should remove its help topic"
        );
        assert!(
            !topics.contains(&"ctx/sys".to_string()),
            "ctx/sys should not be in topics after unmount"
        );
    }

    #[test]
    fn test_dynamic_mount_adds_help_topic() {
        let mut ctx = StoreContext::new();

        // First unmount sys so we can remount it
        ctx.unmount("ctx/sys").unwrap();

        // Verify ctx/sys is NOT in topics
        let topics_before = help_topics(&mut ctx);
        assert!(
            !topics_before.contains(&"ctx/sys".to_string()),
            "ctx/sys should not be in topics after unmount"
        );

        // Remount sys (which has docs)
        ctx.mount("ctx/sys", MountConfig::Sys).unwrap();

        // Verify ctx/sys IS now in topics
        let topics_after = help_topics(&mut ctx);
        assert!(
            topics_after.contains(&"ctx/sys".to_string()),
            "ctx/sys should be in topics after mount"
        );
        assert_eq!(
            topics_after.len(),
            topics_before.len() + 1,
            "Topic count should increase by 1"
        );

        // Verify we can read the docs via help redirect
        let docs = ctx.read(&path!("ctx/help/ctx/sys")).unwrap();
        assert!(docs.is_some(), "Should be able to read sys docs via help");
        match docs.unwrap() {
            Value::Map(map) => {
                assert!(map.contains_key("title"), "Sys docs should have title");
            }
            _ => panic!("Expected map"),
        }
    }

    #[test]
    fn test_with_factory_no_mounts() {
        let ctx = StoreContext::with_factory(CoreReplStoreFactory);
        // Should not have default mounts
        let result = ctx.resolve_path("/ctx/sys").unwrap();
        assert_eq!(result.to_string(), "ctx/sys");
    }

    #[test]
    fn test_with_factory_and_mounts_false() {
        let ctx = StoreContext::with_factory_and_mounts(CoreReplStoreFactory, false);
        // No default mounts
        let result = ctx.resolve_path("/").unwrap();
        assert!(result.is_empty());
    }

    #[test]
    fn test_mount() {
        let mut ctx = StoreContext::with_factory(CoreReplStoreFactory);
        ctx.mount("mystore", MountConfig::Memory).unwrap();
        ctx.write(&path!("mystore/key"), Value::Integer(123))
            .unwrap();
        let value = ctx.read(&path!("mystore/key")).unwrap().unwrap();
        assert_eq!(value, Value::Integer(123));
    }

    #[test]
    fn test_default_impl() {
        let ctx: StoreContext = Default::default();
        assert!(ctx.current_path().is_empty());
    }

    #[test]
    fn context_error_display() {
        let err = ContextError::InvalidPath("test error".to_string());
        assert!(err.to_string().contains("test error"));
    }

    #[test]
    fn local_and_http_mount_through_the_mount_protocol() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("doc.json");
        let mut ctx = StoreContext::new();
        let local = Value::Map(btree! {
            "type".to_string() => Value::from("local"),
            "path".to_string() => Value::from(file.to_string_lossy().into_owned()),
        });
        ctx.write(&path!("ctx/mounts/disk"), local.clone()).unwrap();
        ctx.write(&path!("disk/greeting"), Value::from("hi"))
            .unwrap();
        assert!(file.exists());
        assert_eq!(ctx.read(&path!("ctx/mounts/disk")).unwrap(), Some(local));

        let http = Value::Map(btree! {
            "type".to_string() => Value::from("http"),
            "url".to_string() => Value::from("https://api.example.com"),
        });
        ctx.write(&path!("ctx/mounts/api"), http.clone()).unwrap();
        assert_eq!(ctx.read(&path!("ctx/mounts/api")).unwrap(), Some(http));

        let remote = Value::Map(btree! {
            "type".to_string() => Value::from("structfs"),
            "url".to_string() => Value::from("https://fs.example.com"),
        });
        assert!(matches!(
            ctx.write(&path!("ctx/mounts/remote"), remote),
            Err(ContextError::Store(CoreError::InvalidArgument { .. }))
        ));
    }

    #[test]
    fn list_registers_empty() {
        let mut ctx = StoreContext::new();
        let list = ctx.list_registers();
        assert!(list.is_empty());
    }
}

#[cfg(test)]
mod recording_mount_tests {
    use super::*;
    use structfs_core_store::path;

    /// The whole user journey, minus the terminal: mount a recording
    /// through the mount protocol, browse it, page the timeline, and
    /// find it read-only.
    #[test]
    fn a_recording_mounts_and_pages_through_the_mount_protocol() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("session.jsonl"),
            "{\"seq\":0,\"block\":\"demo/kv\",\"op\":\"read\",\"path\":\"iso/server/requests\",\"outcome\":\"found\",\"entry\":0}\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("demo")).unwrap();
        std::fs::write(
            dir.path().join("demo/kv.transcript.jsonl"),
            "{\"op\":\"read\",\"path\":\"iso/server/requests\",\"answer\":\"absent\"}\n",
        )
        .unwrap();

        let mut ctx = StoreContext::new();
        // `write /ctx/mounts/rec {"type": "recording", "path": DIR}`
        let config = Value::Map(collection_literals::btree! {
            "type".to_string() => Value::from("recording"),
            "path".to_string() => Value::from(dir.path().to_string_lossy().into_owned()),
        });
        ctx.write(&path!("ctx/mounts/rec"), config).unwrap();

        // `read /rec` lists the recording; the timeline pages.
        let root = ctx.read(&path!("rec")).unwrap().unwrap();
        let Value::Map(map) = root else {
            panic!("expected a listing, got {root:?}");
        };
        assert!(map.contains_key("session"), "{map:?}");
        let page = ctx
            .read(&path!("rec/session/entries/from/0"))
            .unwrap()
            .unwrap();
        let Value::Map(envelope) = page else {
            panic!("expected a tail envelope");
        };
        assert!(matches!(
            envelope.get("items"),
            Some(Value::Array(items)) if items.len() == 1
        ));
        // The transcript serves at its key; the recording refuses writes.
        assert!(ctx.read(&path!("rec/demo/kv/entries/0")).unwrap().is_some());
        assert!(ctx
            .write(&path!("rec/session/append"), Value::Null)
            .is_err());

        // A single log mounts standalone with `{"type": "log"}` — and,
        // being a ledger, takes appends.
        let log_config = Value::Map(collection_literals::btree! {
            "type".to_string() => Value::from("log"),
            "path".to_string() => Value::from(
                dir.path().join("notes.jsonl").to_string_lossy().into_owned(),
            ),
        });
        ctx.write(&path!("ctx/mounts/notes"), log_config).unwrap();
        let at = ctx
            .write(&path!("notes/append"), Value::from("first"))
            .unwrap();
        assert_eq!(at, path!("notes/entries/0"));
        assert_eq!(
            ctx.read(&path!("notes/len")).unwrap(),
            Some(Value::Integer(1))
        );
    }
}
