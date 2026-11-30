//! A store that manages mounts through read/write operations.
//!
//! This store exposes mount management through the StructFS interface itself:
//! - Read `/ctx/mounts` to list all mounts: a map from mount name to config
//!   (`null` for stores mounted without one)
//! - Read `/ctx/mounts/<spelling>` for one config, the name spelled by
//!   `PathComponent::encode` (`ctx/sys` also reads at `/ctx/mounts/ctx/sys`,
//!   an unlisted alias that navigates into the config like the spelling
//!   does, and never shadows a listed spelling)
//! - Write to `/ctx/mounts/<name>` to create a mount at `/<name>` (either
//!   form of the name)
//! - Write `null` to `/ctx/mounts/<name>` to unmount
//!
//! `MountStore` owns `ctx/mounts` and everything under `ctx/help/`: mounting a
//! store there is `InvalidArgument`. Reads of the root and of `ctx` list
//! `ctx` and `mounts` (as [`Reference`]s) so the mount table is
//! discoverable, and the overlay lists every mount point the same way.
//!
//! `MountStore` owns only the mechanism. What a mount configuration looks
//! like, and which stores it can create, belongs to the [`StoreFactory`]:
//! the factory names its config type, decodes it from the `Value` written
//! to `ctx/mounts/<name>`, encodes it back for the listing, and builds the
//! store. The REPL's factory, for example, accepts maps such as
//! `{"type": "memory"}`.
//!
//! Every mount also registers a read-only redirect from
//! `ctx/help/<spelling>` (and from `ctx/help/<name>` at the name's own path,
//! when that differs) to `<name>/docs` (the docs protocol), so the help
//! topic's listed address reaches the store's own documentation. Names
//! whose help address would land on [`HELP_RESERVED`] get no redirect there.
//! Mounting never reads the store: whether docs exist is discovered by the
//! first read through the redirect.

use std::collections::BTreeMap;

use crate::overlay_store::{OverlayStore, RedirectMode, StoreBox};
use crate::{path, Error, Path, PathComponent, Reader, Record, Reference, Value, Writer};

/// Creates stores from mount configurations and defines their wire form.
///
/// `MountStore` stores configs as `Self::Config` and never interprets them;
/// it converts through [`config_from_value`](Self::config_from_value) when a
/// config is written to `ctx/mounts/<name>` and through
/// [`config_to_value`](Self::config_to_value) when the listing is read.
pub trait StoreFactory: Send + Sync {
    /// The factory's mount configuration.
    type Config: Clone + Send + Sync;

    /// Build the store a config describes.
    fn create(&self, config: &Self::Config) -> Result<StoreBox, Error>;

    /// Decode a config from the value written to `ctx/mounts/<name>`.
    /// Malformed configs should be `Error::InvalidArgument`.
    fn config_from_value(&self, value: Value) -> Result<Self::Config, Error>;

    /// Encode a config for the `ctx/mounts` listing.
    fn config_to_value(&self, config: &Self::Config) -> Result<Value, Error>;
}

/// A store that manages mounts through read/write operations.
///
/// Every mount name is registered exactly once: mounting a name that is
/// already taken is `Error::Conflict` (unmount first), and `unmount` works
/// for names mounted through the factory and for pre-built stores mounted
/// with [`mount_store`](Self::mount_store) alike. Stores mounted without a
/// config list with a `null` config.
pub struct MountStore<F: StoreFactory> {
    overlay: OverlayStore,
    /// Registered mounts; `None` for stores mounted without a config.
    mounts: BTreeMap<String, Option<F::Config>>,
    factory: F,
}

const MOUNTS_PREFIX: [&str; 2] = ["ctx", "mounts"];

/// The names under `ctx/help` that the help lens serves itself (`meta`,
/// `search`). A mount whose help address would start with one gets no
/// redirect there: a mount at `/meta` is not a help topic, and one at
/// `/search/x` is a topic only through its spelled address.
pub const HELP_RESERVED: [&str; 2] = ["meta", "search"];

impl<F: StoreFactory> MountStore<F> {
    /// An empty mount store whose `ctx/mounts` writes build stores with
    /// `factory`.
    pub fn new(factory: F) -> Self {
        Self {
            overlay: OverlayStore::new(),
            mounts: BTreeMap::new(),
            factory,
        }
    }

    /// Mount a store created by the factory from `config` at `name`.
    ///
    /// Fails with `Error::Conflict` if `name` is already mounted, and with
    /// `Error::InvalidArgument` if it lies in a tree the mount store owns
    /// (`ctx/mounts`, beneath `ctx/help`); the factory is not consulted in
    /// either case.
    pub fn mount(&mut self, name: &str, config: F::Config) -> Result<(), Error> {
        let mount_path = self.reserve(name)?;
        let store = self.factory.create(&config)?;
        self.install(mount_path, store, Some(config))
    }

    /// Mount a pre-created store at the given path.
    ///
    /// This bypasses the factory and allows mounting stores that have
    /// complex initialization requirements (e.g., cross-store dependencies).
    /// The mount is tracked like any other (it can be unmounted and lists
    /// with a `null` config). Fails like [`mount`](Self::mount) for a taken
    /// or reserved name.
    pub fn mount_store(&mut self, name: &str, store: StoreBox) -> Result<(), Error> {
        let mount_path = self.reserve(name)?;
        self.install(mount_path, store, None)
    }

    /// Validate `name` as a mount path and check it is free. Names are
    /// compared as normalized paths, so `a/` and `a` are the same mount.
    ///
    /// A name that is itself a `_N_` spelling (`PathComponent::key_of(name)`
    /// is not the name) is `InvalidArgument`: its help alias could equal
    /// another mount's spelled help address. So is a name with a `_N_`
    /// component that spells no key (`a/_N_x`): no listing could show it.
    /// So is a name in a tree the
    /// mount store routes itself: `ctx/mounts` (and beneath), which it
    /// serves, and anything beneath `ctx/help`, where its help redirects
    /// live (a store mounted there would collide with them). Mounting
    /// `ctx/help` itself is allowed: that is where a help store goes.
    fn reserve(&self, name: &str) -> Result<Path, Error> {
        let mount_path = Path::parse(name)?;
        let key = mount_path.to_string();
        if PathComponent::key_of(&key).as_deref() != Some(key.as_str()) {
            return Err(Error::invalid_argument(format!(
                "'{key}' is spelled like an encoded name; mount names may not \
                 start with `_N_`"
            )));
        }
        crate::overlay_store::check_listable(&mount_path)?;
        let help = path!("ctx/help");
        if Self::is_mounts_path(&mount_path)
            || (mount_path.has_prefix(&help) && mount_path.len() > help.len())
        {
            return Err(Error::invalid_argument(format!(
                "'{key}' is reserved: the mount store owns ctx/mounts and the \
                 paths beneath ctx/help"
            )));
        }
        if self.mounts.contains_key(&key) {
            return Err(Error::conflict(format!("'{key}' is already mounted")));
        }
        Ok(mount_path)
    }

    /// Route the store, record the mount, and link its docs into `ctx/help`.
    /// On failure nothing is left behind.
    fn install(
        &mut self,
        mount_path: Path,
        store: StoreBox,
        config: Option<F::Config>,
    ) -> Result<(), Error> {
        let name = mount_path.to_string();
        if let Some(previous) = self.overlay.mount_boxed(mount_path.clone(), store)? {
            // Unreachable while every route goes through `reserve`, but never
            // drop a store silently.
            self.overlay.mount_boxed(mount_path, previous)?;
            return Err(Error::conflict(format!("'{name}' is already routed")));
        }
        self.mounts.insert(name.clone(), config);
        if let Err(e) = self.link_help(&mount_path, &name) {
            self.unmount(&name)?;
            return Err(e);
        }
        Ok(())
    }

    /// `ctx/help/<spelling>` -> `<name>/docs`, plus `ctx/help/<name...>`
    /// at the name's own path when that differs. Registered without
    /// reading the store: a mount must not perform operations on the
    /// store it mounts. (Mounting at `ctx` or `ctx/help` itself would
    /// alias the help tree onto itself, so those names get no redirect,
    /// and neither does an address that would land on a path the help
    /// lens serves itself, `HELP_RESERVED`.)
    fn link_help(&mut self, mount_path: &Path, name: &str) -> Result<(), Error> {
        let help_prefix = path!("ctx/help");
        if help_prefix.has_prefix(mount_path) {
            return Ok(());
        }
        let docs = mount_path.join(&path!("docs"));
        let spelled = help_prefix.child(PathComponent::encode(name));
        let at_path = help_prefix.join(mount_path);
        let mut addresses = vec![spelled];
        if at_path != addresses[0] {
            addresses.push(at_path);
        }
        for from in addresses {
            if HELP_RESERVED.contains(&&from[2]) {
                continue;
            }
            self.overlay.add_redirect(
                from,
                docs.clone(),
                RedirectMode::ReadOnly,
                Some(name.to_string()),
            )?;
        }
        Ok(())
    }

    /// The help redirect that makes `name` a help topic: the one at the
    /// topic's listed address, `ctx/help/{PathComponent::encode(name)}`.
    /// `None` when the name gets no redirect (see [`HELP_RESERVED`]).
    pub fn help_redirect(&self, name: &str) -> Option<(Path, Path, RedirectMode)> {
        let spelled =
            path!("ctx/help").child(PathComponent::encode(&Path::parse(name).ok()?.to_string()));
        self.list_redirects()
            .into_iter()
            .find(|(from, _, _)| *from == spelled)
    }

    /// Unmount the store at `name`, along with any redirects it created.
    ///
    /// Fails with `Error::NotFound` if nothing is mounted there.
    pub fn unmount(&mut self, name: &str) -> Result<(), Error> {
        let mount_path = Path::parse(name)?;
        let key = mount_path.to_string();
        if !self.mounts.contains_key(&key) {
            return Err(Error::not_found(mount_path));
        }

        // Remove from overlay (the actual routing)
        self.overlay.unmount(&mount_path);

        // Cascade: remove any redirects this mount created
        self.overlay.remove_redirects_for_mount(&key);

        // Remove from tracking (the metadata)
        self.mounts.remove(&key);

        Ok(())
    }

    /// List all redirects in the overlay.
    pub fn list_redirects(&self) -> Vec<(Path, Path, RedirectMode)> {
        self.overlay.list_redirects()
    }

    /// List all mounts as `(name, config)`; the config is `None` for stores
    /// mounted with [`mount_store`](Self::mount_store).
    pub fn list_mounts(&self) -> Vec<(String, Option<F::Config>)> {
        self.mounts
            .iter()
            .map(|(path, config)| (path.clone(), config.clone()))
            .collect()
    }

    /// The factory that builds this store's mounts.
    pub fn factory(&self) -> &F {
        &self.factory
    }

    fn encode(&self, config: Option<&F::Config>) -> Result<Value, Error> {
        config.map_or(Ok(Value::Null), |config| {
            self.factory.config_to_value(config)
        })
    }

    fn is_mounts_path(path: &Path) -> bool {
        path.len() >= 2 && &path[0] == MOUNTS_PREFIX[0] && &path[1] == MOUNTS_PREFIX[1]
    }

    /// The mount name a write to `path` under `ctx/mounts` addresses, or
    /// `None` when `path` is not beneath `ctx/mounts/`.
    ///
    /// One component is a spelled name (`PathComponent::encode`, so
    /// `ctx/sys` may be written as its spelling); several components are
    /// the name's own path (`ctx/mounts/ctx/sys`). Writes follow the same
    /// precedence as reads: a multi-segment path that has an existing
    /// mount's name as a proper prefix (`ctx/mounts/data/type` while `data`
    /// is mounted) addresses that mount's config, not a mount, so it is
    /// `InvalidArgument` (use the spelling). Callers that track mounts by
    /// name (help topics) use this to name what a write mounted.
    pub fn mount_name_of(&self, path: &Path) -> Result<Option<String>, Error> {
        if !(path.len() >= 3 && Self::is_mounts_path(path)) {
            return Ok(None);
        }
        let first = PathComponent::key_of(&path[2]).ok_or_else(|| {
            Error::invalid_argument(format!(
                "'{}' is not the PathComponent::encode spelling of a mount name",
                &path[2]
            ))
        })?;
        if path.len() == 3 {
            // A spelling of a name that is not a normalized path (`a//b`,
            // `/a`, `a/`) would be a second address for the mount it
            // normalizes to, and would read back as nothing.
            if Path::parse(&first).map(|p| p.to_string()).as_deref() != Ok(first.as_ref()) {
                return Err(Error::invalid_argument(format!(
                    "'{}' spells '{first}', which is not a normalized mount name",
                    &path[2]
                )));
            }
            return Ok(Some(first.into_owned()));
        }
        let within = path.slice(2, path.len());
        let name = within.to_string();
        if let Some((owner, _)) = self.config_owner(&within) {
            return Err(Error::invalid_argument(format!(
                "ctx/mounts/{within} addresses the config of mount '{owner}'; write \
                 the mount '{name}' at ctx/mounts/{}",
                PathComponent::encode(&name)
            )));
        }
        Ok(Some(name))
    }

    /// The mount whose config a path under `ctx/mounts/` (`within`, two or
    /// more components) navigates, and the rest of the path inside that
    /// config: the **shortest** proper prefix of `within` that names a
    /// mount, by spelling (one component) or by its own path (several).
    /// Shorter names win, so a listed spelling is never shadowed by a
    /// longer mount's alias.
    fn config_owner(&self, within: &Path) -> Option<(String, Path)> {
        if let Some(first) = PathComponent::key_of(&within[0]) {
            if self.mounts.contains_key(first.as_ref()) {
                return Some((first.into_owned(), within.slice(1, within.len())));
            }
        }
        (2..within.len()).find_map(|k| {
            let name = within.slice(0, k).to_string();
            self.mounts
                .contains_key(&name)
                .then(|| (name, within.slice(k, within.len())))
        })
    }

    /// The mount listing as a Value: `{name: config|null}`, each name
    /// addressed by its `PathComponent::encode` spelling.
    fn mounts_to_value(&self) -> Result<Value, Error> {
        let map = self
            .mounts
            .iter()
            .map(|(name, config)| Ok((name.clone(), self.encode(config.as_ref())?)))
            .collect::<Result<BTreeMap<_, _>, Error>>()?;
        Ok(Value::Map(map))
    }

    /// The value served at `ctx/mounts...`, if `from` addresses that tree.
    ///
    /// `ctx/mounts/{spelling}[/...]` reads a config (and navigates into it).
    /// A multi-segment name is also readable at its own path
    /// (`ctx/mounts/ctx/sys[/...]`, navigating the same way), an unlisted
    /// alias: the shortest prefix naming a mount wins (see
    /// [`config_owner`](Self::config_owner)), so it never shadows a listed
    /// spelling.
    fn read_mounts_value(&self, from: &Path) -> Option<Result<Option<Value>, Error>> {
        if !Self::is_mounts_path(from) {
            return None;
        }
        if from.len() == 2 {
            return Some(self.mounts_to_value().map(Some));
        }
        let within = from.slice(2, from.len());
        let (name, rest) = match self.config_owner(&within) {
            Some(owner) => owner,
            None if within.len() == 1 => return Some(Ok(None)),
            // A full multi-segment name with nothing beneath it.
            None => (within.to_string(), path!("")),
        };
        let Some(config) = self.mounts.get(&name) else {
            return Some(Ok(None));
        };
        Some(
            self.encode(config.as_ref())
                .map(|value| value.get(&rest).cloned()),
        )
    }

    /// The parents of `ctx/mounts` (the root and `ctx`) list the next
    /// component toward it, so the mount table is discoverable from the
    /// root: `overlay` (the routed read, `NoRoute` read as nothing) with a
    /// [`Reference`] added.
    fn with_mounts_link(
        from: &Path,
        overlay: Result<Option<Record>, Error>,
    ) -> Result<Option<Record>, Error> {
        if !leads_to_mounts(from) {
            return overlay;
        }
        let mounts = path!("ctx/mounts");
        let mut map = match overlay {
            Ok(Some(Record::Parsed(Value::Map(map)))) => map,
            // A raw record cannot be merged with the link.
            Ok(Some(raw)) if raw.is_raw() => return Err(Error::UnsupportedFormat(raw.format())),
            Ok(_) | Err(Error::NoRoute { .. }) => BTreeMap::new(),
            Err(e) => return Err(e),
        };
        let next = &mounts[from.len()];
        map.insert(
            next.to_string(),
            Reference::new(mounts.slice(0, from.len() + 1).to_string()).to_value(),
        );
        Ok(Some(Record::parsed(Value::Map(map))))
    }

    /// Child names under `ctx/mounts...`, if `from` addresses that tree:
    /// the spellings of the mount names, then a config's keys.
    fn mounts_children(&self, from: &Path) -> Option<Result<Option<Vec<String>>, Error>> {
        self.read_mounts_value(from)
            .map(|value| value.map(|value| value.as_ref().map(crate::children::names_of_value)))
    }
}

/// Whether `from` is a proper prefix of `ctx/mounts` (the root or `ctx`),
/// whose listings [`MountStore::with_mounts_link`] extends.
fn leads_to_mounts(from: &Path) -> bool {
    let mounts = path!("ctx/mounts");
    from.len() < mounts.len() && mounts.has_prefix(from)
}

impl<F: StoreFactory> Reader for MountStore<F> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        if let Some(value) = self.read_mounts_value(from) {
            return Ok(value?.map(Record::parsed));
        }
        Self::with_mounts_link(from, self.overlay.read(from))
    }

    fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
        if let Some(names) = self.mounts_children(from) {
            return names;
        }
        if leads_to_mounts(from) {
            return Ok(self
                .read(from)?
                .and_then(|record| record.as_value().map(crate::children::names_of_value)));
        }
        self.overlay.read_children(from)
    }

    fn read_children_page(
        &mut self,
        from: &Path,
        offset: usize,
        limit: usize,
    ) -> Result<Option<crate::ChildPage>, Error> {
        if Self::is_mounts_path(from) || leads_to_mounts(from) {
            crate::children::check_page_limit(limit)?;
            return self
                .read_children(from)?
                .map(|names| crate::children::page_names(names, offset, limit))
                .transpose();
        }
        self.overlay.read_children_page(from, offset, limit)
    }
}

impl<F: StoreFactory> Writer for MountStore<F> {
    fn write(&mut self, destination: &Path, data: Record) -> Result<Path, Error> {
        if Self::is_mounts_path(destination) {
            // Handle writes to /ctx/mounts/*
            let Some(name) = self.mount_name_of(destination)? else {
                return Err(Error::permission_denied(
                    "cannot write directly to ctx/mounts; write a config to ctx/mounts/<name>",
                ));
            };
            // Get the value from the record
            let value = data.into_value(&crate::NoCodec)?;

            if value == Value::Null {
                // Unmount
                self.unmount(&name)?;
            } else {
                let config = self.factory.config_from_value(value)?;
                self.mount(&name, config)?;
            }
            return Ok(destination.clone());
        }

        // Delegate to overlay
        self.overlay.write(destination, data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{path, MemoryStore, NoCodec};
    use collection_literals::btree;

    /// A config the tests' factories understand: any map with a string
    /// `type`. The mechanism never looks inside it.
    #[derive(Debug, Clone, PartialEq)]
    struct TestConfig(Value);

    fn memory() -> TestConfig {
        TestConfig(Value::Map(
            btree! {"type".to_string() => Value::from("memory")},
        ))
    }

    fn local(path: &str) -> TestConfig {
        TestConfig(Value::Map(btree! {
            "type".to_string() => Value::from("local"),
            "path".to_string() => Value::from(path),
        }))
    }

    fn decode_test_config(value: Value) -> Result<TestConfig, Error> {
        match &value {
            Value::Map(map) if matches!(map.get("type"), Some(Value::String(_))) => {
                Ok(TestConfig(value))
            }
            _ => Err(Error::invalid_argument("config needs a string 'type'")),
        }
    }

    /// Implements the config half of `StoreFactory` for `TestConfig`.
    macro_rules! test_config_codec {
        () => {
            type Config = TestConfig;
            fn config_from_value(&self, value: Value) -> Result<TestConfig, Error> {
                decode_test_config(value)
            }
            fn config_to_value(&self, config: &TestConfig) -> Result<Value, Error> {
                Ok(config.0.clone())
            }
        };
    }

    // Simple factory that always creates memory stores
    struct TestFactory;

    impl StoreFactory for TestFactory {
        test_config_codec!();
        fn create(&self, _config: &TestConfig) -> Result<StoreBox, Error> {
            Ok(Box::new(MemoryStore::new()))
        }
    }

    #[test]
    fn mount_and_access() {
        let mut store = MountStore::new(TestFactory);

        // Mount a store
        store.mount("data", memory()).unwrap();

        // Write to it
        store
            .write(&path!("data/test"), Record::parsed(Value::from("hello")))
            .unwrap();

        // Read back
        let record = store.read(&path!("data/test")).unwrap().unwrap();
        let value = record.into_value(&NoCodec).unwrap();
        assert_eq!(value, Value::from("hello"));
    }

    #[test]
    fn list_mounts() {
        let mut store = MountStore::new(TestFactory);

        store.mount("data", memory()).unwrap();
        store.mount("local", local("/tmp")).unwrap();

        // Read /ctx/mounts
        let record = store.read(&path!("ctx/mounts")).unwrap().unwrap();
        let value = record.into_value(&NoCodec).unwrap();

        assert_eq!(
            value,
            Value::Map(btree! {
                "data".to_string() => memory().0,
                "local".to_string() => local("/tmp").0,
            })
        );
        assert_eq!(
            store.list_mounts(),
            vec![
                ("data".to_string(), Some(memory())),
                ("local".to_string(), Some(local("/tmp"))),
            ]
        );
    }

    #[test]
    fn mount_via_write() {
        let mut store = MountStore::new(TestFactory);

        // Mount via write to /ctx/mounts/<name>
        store
            .write(&path!("ctx/mounts/data"), Record::parsed(memory().0))
            .unwrap();

        // Verify mount exists, and the listing is the factory's encoding.
        let mounts = store.list_mounts();
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].0, "data");
        assert_eq!(
            store
                .read(&path!("ctx/mounts/data"))
                .unwrap()
                .unwrap()
                .as_value(),
            Some(&memory().0)
        );
    }

    #[test]
    fn malformed_config_is_the_factorys_error_and_mounts_nothing() {
        let mut store = MountStore::new(TestFactory);
        for bad in [
            Value::from("not a map"),
            Value::Map(BTreeMap::new()),
            Value::Map(btree! {"type".to_string() => Value::Integer(1)}),
        ] {
            let err = store
                .write(&path!("ctx/mounts/data"), Record::parsed(bad))
                .unwrap_err();
            assert!(matches!(err, Error::InvalidArgument { .. }), "{err}");
        }
        assert!(store.list_mounts().is_empty());
    }

    #[test]
    fn listing_propagates_encode_errors() {
        struct Opaque;
        impl StoreFactory for Opaque {
            type Config = ();
            fn create(&self, _: &()) -> Result<StoreBox, Error> {
                Ok(Box::new(MemoryStore::new()))
            }
            fn config_from_value(&self, _: Value) -> Result<(), Error> {
                Ok(())
            }
            fn config_to_value(&self, _: &()) -> Result<Value, Error> {
                Err(Error::invalid_argument("unencodable"))
            }
        }
        let mut store = MountStore::new(Opaque);
        store.mount("x", ()).unwrap();
        assert!(matches!(
            store.read(&path!("ctx/mounts")),
            Err(Error::InvalidArgument { .. })
        ));
        assert!(matches!(
            store.read_children(&path!("ctx/mounts/x")),
            Err(Error::InvalidArgument { .. })
        ));
        // Unrelated reads are unaffected.
        assert!(store.read(&path!("x/anything")).unwrap().is_none());
    }

    #[test]
    fn unmount_via_write_null() {
        let mut store = MountStore::new(TestFactory);

        // Mount first
        store.mount("data", memory()).unwrap();
        assert_eq!(store.list_mounts().len(), 1);

        // Unmount via write null
        store
            .write(&path!("ctx/mounts/data"), Record::parsed(Value::Null))
            .unwrap();

        assert_eq!(store.list_mounts().len(), 0);
    }

    #[test]
    fn mount_store_directly() {
        let mut store = MountStore::new(TestFactory);

        // Mount a store directly without using factory
        store
            .mount_store("direct", Box::new(MemoryStore::new()))
            .unwrap();

        // Write to it
        store
            .write(
                &path!("direct/test"),
                Record::parsed(Value::from("direct_value")),
            )
            .unwrap();

        // Read back
        let record = store.read(&path!("direct/test")).unwrap().unwrap();
        let value = record.into_value(&NoCodec).unwrap();
        assert_eq!(value, Value::from("direct_value"));

        // Tracked like any other mount: listed with a null config, and
        // unmountable.
        assert_eq!(store.list_mounts(), vec![("direct".to_string(), None)]);
        assert_eq!(
            store
                .read(&path!("ctx/mounts/direct"))
                .unwrap()
                .unwrap()
                .as_value(),
            Some(&Value::Null)
        );
        store.unmount("direct").unwrap();
        assert!(store.list_mounts().is_empty());
        assert!(matches!(
            store.read(&path!("direct/test")),
            Err(Error::NoRoute { .. })
        ));
    }

    #[test]
    fn duplicate_mount_name_is_conflict() {
        struct CountingFactory(std::sync::Mutex<usize>);
        impl StoreFactory for CountingFactory {
            test_config_codec!();
            fn create(&self, _config: &TestConfig) -> Result<StoreBox, Error> {
                *self.0.lock().unwrap() += 1;
                Ok(Box::new(MemoryStore::new()))
            }
        }

        let mut store = MountStore::new(CountingFactory(std::sync::Mutex::new(0)));
        store.mount("data", memory()).unwrap();
        store
            .write(&path!("data/key"), Record::parsed(Value::Integer(1)))
            .unwrap();

        let err = store.mount("data", memory()).unwrap_err();
        assert!(matches!(err, Error::Conflict { .. }));
        // The factory was not consulted for the rejected mount, and the
        // original store is untouched.
        assert_eq!(*store.factory.0.lock().unwrap(), 1);
        assert!(store.read(&path!("data/key")).unwrap().is_some());

        assert!(matches!(
            store.mount_store("data", Box::new(MemoryStore::new())),
            Err(Error::Conflict { .. })
        ));
        assert!(matches!(
            store.write(&path!("ctx/mounts/data"), Record::parsed(memory().0)),
            Err(Error::Conflict { .. })
        ));
    }

    #[test]
    fn mount_does_not_read_the_mounted_store() {
        /// A store that fails loudly if anything reads it.
        struct Touchy;
        impl Reader for Touchy {
            fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
                panic!("mount must not read the store (read {from})")
            }
        }
        impl Writer for Touchy {
            fn write(&mut self, to: &Path, _: Record) -> Result<Path, Error> {
                Ok(to.clone())
            }
        }
        struct TouchyFactory;
        impl StoreFactory for TouchyFactory {
            test_config_codec!();
            fn create(&self, _: &TestConfig) -> Result<StoreBox, Error> {
                Ok(Box::new(Touchy))
            }
        }

        let mut store = MountStore::new(TouchyFactory);
        store.mount("quiet", memory()).unwrap();
        store.mount_store("quieter", Box::new(Touchy)).unwrap();

        // The docs redirect exists without having probed the store.
        let redirects = store.list_redirects();
        assert!(redirects.contains(&(
            path!("ctx/help/quiet"),
            path!("quiet/docs"),
            RedirectMode::ReadOnly
        )));
        assert!(redirects.contains(&(
            path!("ctx/help/quieter"),
            path!("quieter/docs"),
            RedirectMode::ReadOnly
        )));
        // Unmount cascades the redirect away.
        store.unmount("quiet").unwrap();
        assert_eq!(store.list_redirects().len(), 1);
    }

    #[test]
    fn help_redirect_serves_docs_when_present() {
        let mut store = MountStore::new(TestFactory);
        store.mount("documented", memory()).unwrap();
        store.mount("bare", memory()).unwrap();
        store
            .write(
                &path!("documented/docs"),
                Record::parsed(Value::from("manual")),
            )
            .unwrap();

        assert_eq!(
            store
                .read(&path!("ctx/help/documented"))
                .unwrap()
                .unwrap()
                .as_value(),
            Some(&Value::from("manual"))
        );
        // A store without docs reads as absent, not as an error.
        assert!(store.read(&path!("ctx/help/bare")).unwrap().is_none());
        // Writes through the help redirect are denied.
        assert!(matches!(
            store.write(&path!("ctx/help/bare"), Record::parsed(Value::Null)),
            Err(Error::PermissionDenied { .. })
        ));
    }

    #[test]
    fn multi_segment_and_reserved_names_get_the_right_help_redirects() {
        let mut store = MountStore::new(TestFactory);
        store.mount("ctx/sys", memory()).unwrap();
        store.mount("meta", memory()).unwrap();
        store.mount("search/x", memory()).unwrap();
        let spelled = |name: &str| path!("ctx/help").child(PathComponent::encode(name));
        let from: Vec<Path> = store
            .list_redirects()
            .into_iter()
            .map(|(from, _, _)| from)
            .collect();
        // `ctx/sys`: its listed (spelled) address and its own path.
        assert!(from.contains(&spelled("ctx/sys")));
        assert!(from.contains(&path!("ctx/help/ctx/sys")));
        // `meta` would shadow the help lens: no redirect, no topic.
        assert!(!from.contains(&path!("ctx/help/meta")));
        assert!(store.help_redirect("meta").is_none());
        // `search/x` is a topic only through its spelling.
        assert!(from.contains(&spelled("search/x")));
        assert!(!from.contains(&path!("ctx/help/search/x")));
        assert_eq!(
            store.help_redirect("ctx/sys").map(|(_, to, _)| to),
            Some(path!("ctx/sys/docs"))
        );
        store.unmount("ctx/sys").unwrap();
        assert!(store.help_redirect("ctx/sys").is_none());
        assert!(!store
            .list_redirects()
            .iter()
            .any(|(from, _, _)| *from == path!("ctx/help/ctx/sys")));
    }

    #[test]
    fn mounts_listing_is_read_consistent_and_keyed_by_spelling() {
        let mut store = MountStore::new(TestFactory);
        store.mount("data", memory()).unwrap();
        store.mount("ctx/sys", local("/tmp")).unwrap();
        store
            .mount_store("bare", Box::new(MemoryStore::new()))
            .unwrap();
        crate::conformance::check_read_consistency(&mut store, &path!("ctx/mounts"), 4);

        let spelled = path!("ctx/mounts").child(PathComponent::encode("ctx/sys"));
        let read = |store: &mut MountStore<TestFactory>, at: &Path| {
            store.read(at).unwrap().and_then(|r| r.as_value().cloned())
        };
        assert_eq!(read(&mut store, &spelled), Some(local("/tmp").0));
        assert_eq!(
            read(&mut store, &spelled.join(&path!("type"))),
            Some(Value::from("local"))
        );
        // The multi-segment path is an unlisted alias for the same config,
        // and navigates into it like the spelling does.
        assert_eq!(
            read(&mut store, &path!("ctx/mounts/ctx/sys")),
            Some(local("/tmp").0)
        );
        assert_eq!(
            read(&mut store, &path!("ctx/mounts/ctx/sys/type")),
            Some(Value::from("local"))
        );
        assert_eq!(read(&mut store, &path!("ctx/mounts/ctx/sys/missing")), None);
        assert_eq!(
            store
                .read_children(&path!("ctx/mounts/ctx/sys"))
                .unwrap()
                .unwrap(),
            vec!["path".to_string(), "type".to_string()]
        );
        crate::conformance::check_read_consistency(&mut store, &path!("ctx/mounts/ctx/sys"), 4);
        // A prefix of a name that names no mount reads nothing.
        assert_eq!(read(&mut store, &path!("ctx/mounts/ctx")), None);
        // No index addressing.
        assert_eq!(read(&mut store, &path!("ctx/mounts/0")), None);
        let mut names = store.read_children(&path!("ctx/mounts")).unwrap().unwrap();
        names.sort();
        let mut expected = vec![
            "bare".to_string(),
            "data".into(),
            PathComponent::encode("ctx/sys").into_string(),
        ];
        expected.sort();
        assert_eq!(names, expected);

        // A listed spelling wins over an alias: with `data` mounted,
        // `ctx/mounts/data/type` is data's config field, not a mount
        // named `data/type`.
        store.mount("data/type", memory()).unwrap();
        assert_eq!(
            read(&mut store, &path!("ctx/mounts/data/type")),
            Some(Value::from("memory"))
        );
        // Writes follow the same precedence: the alias cannot unmount
        // `data/type` while it reads as data's config field...
        assert!(matches!(
            store.write(&path!("ctx/mounts/data/type"), Record::parsed(Value::Null)),
            Err(Error::InvalidArgument { .. })
        ));
        assert!(store
            .list_mounts()
            .iter()
            .any(|(name, _)| name == "data/type"));
        // ...the spelling can.
        let data_type = path!("ctx/mounts").child(PathComponent::encode("data/type"));
        store
            .write(&data_type, Record::parsed(Value::Null))
            .unwrap();
        assert!(!store
            .list_mounts()
            .iter()
            .any(|(name, _)| name == "data/type"));

        // Unmounting through the spelling reaches the multi-segment mount.
        store.write(&spelled, Record::parsed(Value::Null)).unwrap();
        assert!(read(&mut store, &spelled).is_none());
        assert!(matches!(
            store.write(&path!("ctx/mounts/_N_bogus"), Record::parsed(memory().0)),
            Err(Error::InvalidArgument { .. })
        ));
    }

    #[test]
    fn the_trees_the_mount_store_owns_are_reserved() {
        let mut store = MountStore::new(TestFactory);
        store.mount("x", memory()).unwrap();
        for name in [
            "ctx/mounts",
            "ctx/mounts/foo",
            "ctx/help/x",
            "ctx/help/ctx/sys",
        ] {
            assert!(
                matches!(
                    store.mount_store(name, Box::new(MemoryStore::new())),
                    Err(Error::InvalidArgument { .. })
                ),
                "{name}"
            );
            assert!(
                matches!(
                    store.write(
                        &path!("ctx/mounts").child(PathComponent::encode(name)),
                        Record::parsed(memory().0)
                    ),
                    Err(Error::InvalidArgument { .. })
                ),
                "{name}"
            );
        }
        // The multi-segment write form cannot reach them either.
        assert!(matches!(
            store.write(
                &path!("ctx/mounts/ctx/mounts/foo"),
                Record::parsed(memory().0)
            ),
            Err(Error::InvalidArgument { .. })
        ));
        assert_eq!(store.list_mounts().len(), 1);
        // `x`'s help redirect is intact, and agrees with the listing.
        assert_eq!(
            store.help_redirect("x").map(|(_, to, _)| to),
            Some(path!("x/docs"))
        );
        // The help tree itself, and its ancestors, can be mounted.
        store
            .mount_store("ctx/help", Box::new(MemoryStore::new()))
            .unwrap();
        store
            .mount_store("ctx", Box::new(MemoryStore::new()))
            .unwrap();
    }

    #[test]
    fn the_whole_tree_is_read_consistent_from_the_root() {
        let mut store = MountStore::new(TestFactory);
        store.mount("data", memory()).unwrap();
        store.mount("ctx/sys", local("/tmp")).unwrap();
        store.mount("nested/deep/name", memory()).unwrap();
        store
            .write(
                &path!("data/users/alice"),
                Record::parsed(Value::from(1i64)),
            )
            .unwrap();
        let read = |store: &mut MountStore<TestFactory>, at: &Path| {
            store.read(at).unwrap().and_then(|r| r.as_value().cloned())
        };
        let root = read(&mut store, &path!("")).unwrap();
        for name in ["ctx", "data", "nested"] {
            assert_eq!(
                root.get(&Path::parse(name).unwrap()),
                Some(&Reference::new(name).to_value()),
                "{name}"
            );
        }
        let ctx = read(&mut store, &path!("ctx")).unwrap();
        assert_eq!(
            ctx.get(&path!("mounts")),
            Some(&Reference::new("ctx/mounts").to_value())
        );
        assert_eq!(
            ctx.get(&path!("sys")),
            Some(&Reference::new("ctx/sys").to_value())
        );
        assert_eq!(
            store.read_children(&path!("ctx")).unwrap(),
            Some(vec!["mounts".to_string(), "sys".to_string()])
        );
        assert_eq!(
            store
                .read_children_page(&path!(""), 0, 2)
                .unwrap()
                .unwrap()
                .names,
            vec!["ctx".to_string(), "data".to_string()]
        );
        crate::conformance::check_read_consistency(&mut store, &path!(""), 8);
        // With nothing mounted the mount table is still reachable.
        let mut empty = MountStore::new(TestFactory);
        assert_eq!(
            empty.read_children(&path!("")).unwrap(),
            Some(vec!["ctx".to_string()])
        );
        crate::conformance::check_read_consistency(&mut empty, &path!(""), 4);
    }

    fn mem(entries: &[(&str, Value)]) -> StoreBox {
        let mut store = MemoryStore::new();
        for (p, v) in entries {
            store
                .write(&Path::parse(p).unwrap(), Record::parsed(v.clone()))
                .unwrap();
        }
        Box::new(store)
    }

    #[test]
    fn a_ctx_store_listing_a_help_key_stays_read_consistent() {
        let mut store = MountStore::new(TestFactory);
        store
            .mount_store("ctx", mem(&[("help/x", Value::from("ctx store's own x"))]))
            .unwrap();
        // `x` has no docs, so its help redirect reads absent: the ctx store's
        // own `help/x` is dropped from the listing rather than contradicted.
        store.mount("x", memory()).unwrap();
        assert_eq!(
            store.read(&path!("ctx/help")).unwrap().unwrap().as_value(),
            Some(&Value::map())
        );
        crate::conformance::check_read_consistency(&mut store, &path!(""), 8);
        // With docs, it is listed as a link to the topic.
        store
            .write(&path!("x/docs"), Record::parsed(Value::from("manual")))
            .unwrap();
        assert_eq!(
            store
                .read(&path!("ctx/help"))
                .unwrap()
                .unwrap()
                .as_value()
                .and_then(|v| v.get(&path!("x")).cloned()),
            Some(Reference::new("ctx/help/x").to_value())
        );
        crate::conformance::check_read_consistency(&mut store, &path!(""), 8);
    }

    #[test]
    fn a_root_mount_and_tricky_names_stay_read_consistent() {
        let mut store = MountStore::new(TestFactory);
        store
            .mount_store(
                "",
                mem(&[
                    ("ctx/mounts", Value::from("shadowed")),
                    ("ctx/other", Value::from(1i64)),
                    ("plain", Value::from(2i64)),
                ]),
            )
            .unwrap();
        for name in ["a", "a/b/c", "0", "ctx/sys", "ctx/help"] {
            store.mount(name, memory()).unwrap();
        }
        crate::conformance::check_read_consistency(&mut store, &path!(""), 8);
        for p in ["", "ctx", "ctx/mounts"] {
            let at = Path::parse(p).unwrap();
            let names = store.read_children(&at).unwrap().unwrap();
            let page = store.read_children_page(&at, 0, 100).unwrap().unwrap();
            assert_eq!(names, page.names, "{p}");
        }
        // A failed mount leaves nothing behind.
        let mut empty = MountStore::new(TestFactory);
        for bad in ["ctx/mounts", "ctx/mounts/x", "ctx/help/x", "_N_x"] {
            assert!(empty.mount(bad, memory()).is_err(), "{bad}");
        }
        assert!(empty.list_mounts().is_empty());
        assert!(empty.list_redirects().is_empty());
    }

    #[test]
    fn mounting_the_help_tree_itself_adds_no_self_redirect() {
        let mut store = MountStore::new(TestFactory);
        store
            .mount_store("ctx/help", Box::new(MemoryStore::new()))
            .unwrap();
        store
            .mount_store("ctx", Box::new(MemoryStore::new()))
            .unwrap();
        assert!(store.list_redirects().is_empty());
        store.unmount("ctx/help").unwrap();
        store.unmount("ctx").unwrap();
    }

    #[test]
    fn unmount_nonexistent_is_not_found() {
        let mut store = MountStore::new(TestFactory);

        let result = store.unmount("nonexistent");
        assert!(matches!(
            result,
            Err(Error::NotFound { path }) if path == path!("nonexistent")
        ));
    }

    #[test]
    fn read_specific_mount_config() {
        let mut store = MountStore::new(TestFactory);

        store.mount("mydata", local("/my/path")).unwrap();

        // Read /ctx/mounts/mydata
        let record = store.read(&path!("ctx/mounts/mydata")).unwrap().unwrap();
        let value = record.into_value(&NoCodec).unwrap();

        match value {
            Value::Map(map) => {
                assert_eq!(map.get("type"), Some(&Value::String("local".to_string())));
                assert_eq!(
                    map.get("path"),
                    Some(&Value::String("/my/path".to_string()))
                );
            }
            _ => panic!("expected map"),
        }
    }

    #[test]
    fn read_nonexistent_mount_config() {
        let mut store = MountStore::new(TestFactory);

        // Read /ctx/mounts/nonexistent
        let result = store.read(&path!("ctx/mounts/nonexistent")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn write_directly_to_mounts_is_permission_denied() {
        let mut store = MountStore::new(TestFactory);

        // Try to write directly to /ctx/mounts (without specifying a name)
        let result = store.write(&path!("ctx/mounts"), Record::parsed(Value::Null));
        assert!(matches!(result, Err(Error::PermissionDenied { .. })));
    }

    // Factory that fails
    struct FailingFactory;

    impl StoreFactory for FailingFactory {
        test_config_codec!();
        fn create(&self, _config: &TestConfig) -> Result<StoreBox, Error> {
            Err(Error::store("factory", "create", "Factory failed"))
        }
    }

    #[test]
    fn mount_with_failing_factory() {
        let mut store = MountStore::new(FailingFactory);

        let result = store.mount("data", memory());
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Factory failed"));
        // A failed mount leaves no registration behind.
        assert!(store.list_mounts().is_empty());
        assert!(store.list_redirects().is_empty());
    }

    #[test]
    fn nested_mount_path() {
        let mut store = MountStore::new(TestFactory);

        // Mount via write to a nested path: /ctx/mounts/nested/path
        store
            .write(&path!("ctx/mounts/nested/path"), Record::parsed(memory().0))
            .unwrap();

        // Verify mount exists with nested name
        let mounts = store.list_mounts();
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].0, "nested/path");
    }

    #[test]
    fn delegate_to_overlay_read() {
        let mut store = MountStore::new(TestFactory);

        // Read from unmounted path (delegates to empty overlay)
        // Overlay returns an error when no route is found
        let result = store.read(&path!("unmounted/path"));
        assert!(matches!(result, Err(Error::NoRoute { .. })));
    }

    #[test]
    fn discovery_verbs_route_to_mounted_store() {
        let mut store = MountStore::new(TestFactory);
        store.mount("data", memory()).unwrap();
        store
            .write(
                &path!("data/users/alice"),
                Record::parsed(Value::Integer(1)),
            )
            .unwrap();
        store
            .write(&path!("data/users/bob"), Record::parsed(Value::Integer(2)))
            .unwrap();

        assert_eq!(
            store.read_children(&path!("data/users")).unwrap(),
            Some(vec!["alice".to_string(), "bob".to_string()])
        );
        let page = store
            .read_children_page(&path!("data/users"), 1, 5)
            .unwrap()
            .unwrap();
        assert_eq!(page.names, vec!["bob".to_string()]);
        assert_eq!(page.next, None);
        assert_eq!(store.read_children(&path!("data/missing")).unwrap(), None);
        assert!(matches!(
            store.read_children(&path!("unmounted")),
            Err(Error::NoRoute { .. })
        ));
    }

    #[test]
    fn discovery_verbs_cover_the_mount_listing() {
        let mut store = MountStore::new(TestFactory);
        store.mount("a", memory()).unwrap();
        store.mount("b", local("/x")).unwrap();

        store
            .mount_store("nested/name", Box::new(MemoryStore::new()))
            .unwrap();

        // The listing's children are the mount names' spellings.
        assert_eq!(
            store.read_children(&path!("ctx/mounts")).unwrap(),
            Some(vec![
                "a".to_string(),
                "b".to_string(),
                PathComponent::encode("nested/name").into_string(),
            ])
        );
        let page = store
            .read_children_page(&path!("ctx/mounts"), 1, 1)
            .unwrap()
            .unwrap();
        assert_eq!(page.names, vec!["b".to_string()]);
        // A config map: children are its keys.
        assert_eq!(
            store.read_children(&path!("ctx/mounts/b")).unwrap(),
            Some(vec!["path".to_string(), "type".to_string()])
        );
        assert_eq!(
            store.read_children(&path!("ctx/mounts/missing")).unwrap(),
            None
        );
        assert!(matches!(
            store.read_children_page(&path!("ctx/mounts"), 0, 0),
            Err(Error::InvalidArgument { .. })
        ));
    }

    #[test]
    fn mount_names_are_normalized_paths() {
        let mut store = MountStore::new(TestFactory);
        store.mount("a/", memory()).unwrap();
        assert!(matches!(
            store.mount("a", memory()),
            Err(Error::Conflict { .. })
        ));
        assert!(matches!(
            store.mount_store("/a", Box::new(MemoryStore::new())),
            Err(Error::Conflict { .. })
        ));
        assert_eq!(store.list_mounts(), vec![("a".to_string(), Some(memory()))]);
        assert!(store.read(&path!("ctx/mounts/a")).unwrap().is_some());
        // Unmount by any spelling of the same path, redirect included.
        store.unmount("a/").unwrap();
        assert!(store.list_mounts().is_empty());
        assert!(store.list_redirects().is_empty());
    }

    #[test]
    fn is_mounts_path_variations() {
        // Test the is_mounts_path helper
        assert!(MountStore::<TestFactory>::is_mounts_path(&path!(
            "ctx/mounts"
        )));
        assert!(MountStore::<TestFactory>::is_mounts_path(&path!(
            "ctx/mounts/foo"
        )));
        assert!(MountStore::<TestFactory>::is_mounts_path(&path!(
            "ctx/mounts/foo/bar"
        )));
        assert!(!MountStore::<TestFactory>::is_mounts_path(&path!("ctx")));
        assert!(!MountStore::<TestFactory>::is_mounts_path(&path!(
            "ctx/other"
        )));
        assert!(!MountStore::<TestFactory>::is_mounts_path(&path!("other")));
    }

    #[test]
    fn mount_name_of_variations() {
        let mut store = MountStore::new(TestFactory);
        let name = |store: &MountStore<TestFactory>, p: Path| store.mount_name_of(&p).unwrap();
        assert_eq!(
            name(&store, path!("ctx/mounts/foo")),
            Some("foo".to_string())
        );
        assert_eq!(
            name(&store, path!("ctx/mounts/foo/bar")),
            Some("foo/bar".to_string())
        );
        let spelled = path!("ctx/mounts").child(PathComponent::encode("foo/bar"));
        assert_eq!(name(&store, spelled), Some("foo/bar".to_string()));
        assert_eq!(name(&store, path!("ctx/mounts")), None);
        assert_eq!(name(&store, path!("ctx")), None);
        assert!(store.mount_name_of(&path!("ctx/mounts/_N_bogus")).is_err());
        // Once `foo` is mounted, `ctx/mounts/foo/bar` is foo's config field,
        // for writes as for reads.
        store.mount("foo", memory()).unwrap();
        assert!(matches!(
            store.mount_name_of(&path!("ctx/mounts/foo/bar")),
            Err(Error::InvalidArgument { .. })
        ));
    }

    #[test]
    fn names_spelled_like_encodings_are_refused() {
        let mut store = MountStore::new(TestFactory);
        let spelling = PathComponent::encode("a-b").into_string();
        for name in [spelling.as_str(), "_N_bogus"] {
            assert!(
                matches!(
                    store.mount(name, memory()),
                    Err(Error::InvalidArgument { .. })
                ),
                "{name}"
            );
        }
        // Through the listing, the spelling names the decoded mount instead.
        assert!(matches!(
            store.write(
                &path!("ctx/mounts").child(PathComponent::encode(&spelling)),
                Record::parsed(memory().0)
            ),
            Err(Error::InvalidArgument { .. })
        ));
        assert!(store.list_mounts().is_empty());
    }

    #[test]
    fn spellings_of_unnormalized_names_and_unlistable_components_are_refused() {
        let mut store = MountStore::new(TestFactory);
        for name in ["a//b", "/a/b", "a/b/"] {
            let at = path!("ctx/mounts").child(PathComponent::encode(name));
            assert!(
                matches!(
                    store.write(&at, Record::parsed(memory().0)),
                    Err(Error::InvalidArgument { .. })
                ),
                "{name}"
            );
        }
        assert!(matches!(
            store.mount("a/_N_x", memory()),
            Err(Error::InvalidArgument { .. })
        ));
        assert!(store.list_mounts().is_empty());
        // The normalized spelling still mounts, and reads back where written.
        let at = path!("ctx/mounts").child(PathComponent::encode("a/b"));
        assert_eq!(store.write(&at, Record::parsed(memory().0)).unwrap(), at);
        assert!(store.read(&at).unwrap().is_some());
    }

    #[test]
    fn unmount_removes_from_overlay() {
        let mut store = MountStore::new(TestFactory);
        store.mount("data", memory()).unwrap();

        // Write something
        store
            .write(&path!("data/key"), Record::parsed(Value::Integer(42)))
            .unwrap();

        // Verify it's readable
        let result = store.read(&path!("data/key")).unwrap();
        assert!(result.is_some());

        // Unmount
        store.unmount("data").unwrap();

        // Verify it's no longer routable (should return NoRoute error)
        let result = store.read(&path!("data/key"));
        assert!(result.is_err());
    }

    #[test]
    fn unmount_allows_remount() {
        let mut store = MountStore::new(TestFactory);
        store.mount("data", memory()).unwrap();
        store
            .write(&path!("data/key"), Record::parsed(Value::Integer(1)))
            .unwrap();

        store.unmount("data").unwrap();
        store.mount("data", memory()).unwrap();

        // New mount should be empty
        let result = store.read(&path!("data/key")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn unmount_priority_preserved() {
        let mut store = MountStore::new(TestFactory);

        // Mount two stores at overlapping paths
        store.mount("data", memory()).unwrap();
        store.mount("data/nested", memory()).unwrap();

        // Write to nested
        store
            .write(&path!("data/nested/key"), Record::parsed(Value::Integer(1)))
            .unwrap();

        // Unmount nested
        store.unmount("data/nested").unwrap();

        // data should still work
        store
            .write(&path!("data/other"), Record::parsed(Value::Integer(2)))
            .unwrap();
        let result = store.read(&path!("data/other")).unwrap();
        assert!(result.is_some());
    }
}
