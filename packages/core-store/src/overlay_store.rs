//! OverlayStore: Route reads/writes to different stores based on path prefixes.
//!
//! This implementation uses a prefix trie for efficient routing with fallthrough
//! semantics - the deepest matching prefix handles the request.
//!
//! Supports both direct store mounts and redirects (path aliases) with cycle detection.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::path_trie::PathTrie;
use crate::{Error, Path, PathComponent, Reader, Record, Reference, Store, Value, Writer};

/// A boxed store (every [`Store`] is `Send + Sync`).
pub type StoreBox = Box<dyn Store>;

/// The most redirects one resolution follows before it is `Error::Conflict`.
pub const MAX_REDIRECT_HOPS: usize = 64;

/// Access control for redirects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RedirectMode {
    /// Allow reads through this redirect.
    ReadOnly,
    /// Allow writes through this redirect.
    WriteOnly,
    /// Allow both reads and writes.
    ReadWrite,
}

/// What a route points to.
pub(crate) enum RouteTarget {
    /// Direct store mount.
    Store(StoreBox),
    /// Redirect to another path in the overlay.
    Redirect {
        /// Target path to redirect to.
        target: Path,
        /// Access mode for this redirect.
        mode: RedirectMode,
        /// Which mount created this redirect (for cascade unmount).
        source_mount: Option<String>,
    },
}

/// Route reads and writes to different stores based on path prefixes.
///
/// Uses a prefix trie internally for efficient routing. When a path is accessed,
/// the store walks the trie to find the deepest mounted store that matches the
/// path prefix, then delegates to that store with the remaining suffix.
///
/// Supports redirects (path aliases) that forward requests to other paths,
/// with cycle detection to prevent infinite loops. A path holds at most one
/// route: mounting a store where a redirect is, or adding a redirect where a
/// store or another redirect is, is `Error::Conflict` (remounting a store
/// over a store replaces it and returns the old one).
///
/// Every `Reader` verb routes the same way: `read`, `read_children` and
/// `read_children_page` all reach the mounted store with the prefix
/// stripped, so names-only discovery is served by the store that owns the
/// data rather than projected from a full read above the routing layer.
/// Where routes lie beneath a path, `read_children` merges the routed
/// store's own names with the routes' (see below), still without reading
/// values, except when every name the store lists is a canonical id: an
/// array cannot be told from a map by names alone, so that listing is
/// projected from `read`. `read_children_page` pages that merged list.
///
/// # Routes are listed
///
/// The overlay keeps reads consistent across route boundaries. When a read
/// at `p` has routes beneath it (a store mounted or a redirect at `p/c`, or
/// deeper under `p/c`), each such name `c` is settled by the overlay rather
/// than by the store routed for `p`:
///
/// - if `p/c` reads as present through the overlay, the result is a map
///   whose key `c` is a [`Reference`] to `p/c` (overlay-relative, so check it
///   with an empty `link_base`). If the routed store listed a `Reference`
///   there, its type information is kept but its path is replaced: every
///   Reference the overlay emits for a route has the overlay as its root.
///   Presence is decided by name (`read_children`), so listing a parent does
///   not read a redirect target's value unless its store cannot answer by
///   name;
/// - otherwise (a redirect whose target is absent, a route that cannot be
///   read) the key is removed.
///
/// A non-map value at `p` is shadowed by present routes beneath it, and a
/// path with mounts beneath but no data reads as a map of references. A
/// mount point always reads as present (an empty map when its store has
/// nothing at its root), so mount references never dangle. A raw record at
/// `p` cannot be merged and is `Error::UnsupportedFormat`. `read_children`
/// lists the same names.
///
/// References *returned by* a mounted store keep their own root (the store's
/// mount point): the overlay does not rebase them. A tree that nests a store
/// minting References (another overlay included) beneath the overlay
/// therefore has References relative to more than one root; check each
/// minting store's subtree with its own `link_base`.
///
/// A store cannot be mounted beneath a `WriteOnly` redirect, nor a
/// `WriteOnly` redirect added above a store (`Error::Conflict`): such a
/// mount could be listed but never read. A redirect into its own subtree
/// (`a` to `a/b`) is `Error::InvalidArgument`, and resolution gives up with
/// `Error::Conflict` after [`MAX_REDIRECT_HOPS`] redirects.
///
/// A path that no mount covers and that has no mounts beneath it is
/// `Err(Error::NoRoute)`, not `Ok(None)`; see [`Reader::read`] for how that
/// interacts with layering combinators.
///
/// # Example
///
/// ```rust
/// use structfs_core_store::{path, MemoryStore, Reader, Record, Reference, Value, Writer};
/// use structfs_core_store::overlay_store::OverlayStore;
///
/// let mut users = MemoryStore::new();
/// users.write(&path!("alice"), Record::parsed(Value::from("Alice"))).unwrap();
///
/// let mut overlay = OverlayStore::new();
/// overlay.mount(path!("users"), users).unwrap();
/// overlay.mount(path!("config"), MemoryStore::new()).unwrap();
///
/// // Reads to users/alice go to the users store with path "alice".
/// let alice = overlay.read(&path!("users/alice")).unwrap().unwrap();
/// assert_eq!(alice.as_value(), Some(&Value::from("Alice")));
///
/// // The root lists each mount point as a reference to it.
/// let root = overlay.read(&path!("")).unwrap().unwrap();
/// assert_eq!(
///     root.as_value().unwrap().get(&path!("users")),
///     Some(&Reference::new("users").to_value())
/// );
/// ```
pub struct OverlayStore {
    trie: PathTrie<RouteTarget>,
}

impl Default for OverlayStore {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayStore {
    /// Create a new empty overlay store.
    pub fn new() -> Self {
        Self {
            trie: PathTrie::new(),
        }
    }

    /// Mount a store at the given path prefix.
    ///
    /// Returns the store previously mounted at that exact path, if any.
    ///
    /// # Errors
    ///
    /// `Error::Conflict` if a redirect occupies `path`; the store is not
    /// mounted.
    pub fn mount<S: Store + 'static>(
        &mut self,
        path: Path,
        store: S,
    ) -> Result<Option<StoreBox>, Error> {
        self.mount_boxed(path, Box::new(store))
    }

    /// Mount a boxed store at the given path prefix.
    ///
    /// Returns the store previously mounted at that exact path, if any.
    ///
    /// # Errors
    ///
    /// `Error::Conflict` if a redirect occupies `path`, or a `WriteOnly`
    /// redirect lies above it (the store could never be read);
    /// `Error::InvalidArgument` if a component of `path` is a `_N_`
    /// spelling of no key (`PathComponent::key_of` is `None`), which no
    /// listing could show. The store is not mounted.
    pub fn mount_boxed(&mut self, path: Path, store: StoreBox) -> Result<Option<StoreBox>, Error> {
        check_listable(&path)?;
        if let Some(RouteTarget::Redirect { target, .. }) = self.trie.get(&path) {
            return Err(Error::conflict(format!(
                "cannot mount a store at '{path}': it is a redirect to '{target}'"
            )));
        }
        for k in 0..path.len() {
            let above = path.slice(0, k);
            if let Some(RouteTarget::Redirect {
                mode: RedirectMode::WriteOnly,
                ..
            }) = self.trie.get(&above)
            {
                return Err(Error::conflict(format!(
                    "cannot mount a store at '{path}': the write-only redirect at \
                     '{above}' would make it unreadable"
                )));
            }
        }
        Ok(match self.trie.insert(&path, RouteTarget::Store(store)) {
            Some(RouteTarget::Store(s)) => Some(s),
            _ => None,
        })
    }

    /// Unmount store at exact path, keeping any nested mounts.
    ///
    /// Returns the removed store if found. A redirect at `path` is left in
    /// place.
    pub fn unmount(&mut self, path: &Path) -> Option<StoreBox> {
        if !matches!(self.trie.get(path), Some(RouteTarget::Store(_))) {
            return None;
        }
        match self.trie.remove(path) {
            Some(RouteTarget::Store(s)) => Some(s),
            _ => None,
        }
    }

    /// Add a redirect from one path to another.
    ///
    /// When a path under `from` is accessed, it will be redirected to
    /// the corresponding path under `to`. An operation the `mode` does not
    /// allow (a write through a `ReadOnly` redirect, a read through a
    /// `WriteOnly` one) fails with `Error::PermissionDenied`.
    ///
    /// # Errors
    ///
    /// Nothing is changed when this fails:
    /// - `Error::InvalidArgument` if `to` is `from` or lies beneath it (every
    ///   resolution would grow without end), or a component of `from` is a
    ///   `_N_` spelling of no key (no listing could show it);
    /// - `Error::Conflict` if a store or another redirect occupies `from`,
    ///   or `mode` is `WriteOnly` and a store is mounted beneath `from`.
    pub fn add_redirect(
        &mut self,
        from: Path,
        to: Path,
        mode: RedirectMode,
        source_mount: Option<String>,
    ) -> Result<(), Error> {
        check_listable(&from)?;
        if to.has_prefix(&from) {
            return Err(Error::invalid_argument(format!(
                "cannot redirect '{from}' into its own subtree ('{to}')"
            )));
        }
        if mode == RedirectMode::WriteOnly
            && self.trie.get_subtrie(&from).is_some_and(|node| {
                node.iter()
                    .any(|(_, target)| matches!(target, RouteTarget::Store(_)))
            })
        {
            return Err(Error::conflict(format!(
                "cannot add a write-only redirect at '{from}': stores mounted beneath \
                 it would become unreadable"
            )));
        }
        match self.trie.get(&from) {
            Some(RouteTarget::Store(_)) => {
                return Err(Error::conflict(format!(
                    "cannot redirect '{from}': a store is mounted there"
                )))
            }
            Some(RouteTarget::Redirect { target, .. }) => {
                return Err(Error::conflict(format!(
                    "cannot redirect '{from}': it already redirects to '{target}'"
                )))
            }
            None => {}
        }
        self.trie.insert(
            &from,
            RouteTarget::Redirect {
                target: to,
                mode,
                source_mount,
            },
        );
        Ok(())
    }

    /// Remove all redirects created by a specific mount.
    pub fn remove_redirects_for_mount(&mut self, mount_name: &str) {
        // Collect paths to remove (can't mutate while iterating)
        let to_remove: Vec<Path> = self
            .trie
            .iter()
            .filter_map(|(path, target)| match target {
                RouteTarget::Redirect {
                    source_mount: Some(src),
                    ..
                } if src == mount_name => Some(path),
                _ => None,
            })
            .collect();

        for path in to_remove {
            self.trie.remove(&path);
        }
    }

    /// List all redirects as `(from, to, mode)`.
    pub fn list_redirects(&self) -> Vec<(Path, Path, RedirectMode)> {
        self.trie
            .iter()
            .filter_map(|(from, target)| match target {
                RouteTarget::Redirect { target, mode, .. } => Some((from, target.clone(), *mode)),
                _ => None,
            })
            .collect()
    }

    /// Number of mounted stores (excluding redirects).
    pub fn store_count(&self) -> usize {
        self.trie
            .iter()
            .filter(|(_, t)| matches!(t, RouteTarget::Store(_)))
            .count()
    }

    /// True if no routes mounted.
    pub fn is_empty(&self) -> bool {
        self.trie.is_empty()
    }
}

/// Result of resolving a path through redirects.
struct ResolvedRoute<'a> {
    store: &'a mut StoreBox,
    suffix: Path,
    /// The prefix that led to this store (for reconstructing full paths).
    prefix: Path,
}

/// Where a path leads: every overlay path visited (the requested one, then
/// each redirect's rewrite), and the length of the mount point within the
/// last one, or `None` when no store covers it.
struct Resolution {
    hops: Vec<Path>,
    mount_len: Option<usize>,
}

impl Resolution {
    fn last(&self) -> &Path {
        self.hops.last().expect("a resolution visits its own path")
    }

    /// Whether the path resolves to a mount point itself.
    fn at_mount_point(&self) -> bool {
        self.mount_len == Some(self.last().len())
    }

    fn no_route(&self) -> Error {
        Error::NoRoute {
            path: self.last().clone(),
        }
    }
}

impl OverlayStore {
    /// Follow redirects from `path`, checking each redirect's mode.
    fn resolve(&self, path: &Path, is_write: bool) -> Result<Resolution, Error> {
        let operation = if is_write { "write" } else { "read" };
        let mut hops: Vec<Path> = Vec::new();
        let mut current = path.clone();
        loop {
            if hops.contains(&current) {
                return Err(Error::conflict(format!(
                    "redirect cycle detected at '{current}' while resolving '{path}'"
                )));
            }
            if hops.len() > MAX_REDIRECT_HOPS {
                return Err(Error::conflict(format!(
                    "more than {MAX_REDIRECT_HOPS} redirects while resolving '{path}'"
                )));
            }
            hops.push(current.clone());
            let Some((target, suffix)) = self.trie.find_ancestor(&current) else {
                return Ok(Resolution {
                    hops,
                    mount_len: None,
                });
            };
            let prefix_len = current.len() - suffix.len();
            match target {
                RouteTarget::Store(_) => {
                    return Ok(Resolution {
                        hops,
                        mount_len: Some(prefix_len),
                    })
                }
                RouteTarget::Redirect { target, mode, .. } => {
                    let allowed = !matches!(
                        (is_write, mode),
                        (false, RedirectMode::WriteOnly) | (true, RedirectMode::ReadOnly)
                    );
                    if !allowed {
                        return Err(Error::permission_denied(format!(
                            "redirect at {} does not allow {}",
                            current.slice(0, prefix_len),
                            operation
                        )));
                    }
                    current = target.join(&suffix);
                }
            }
        }
    }

    /// The store a resolution reached.
    fn route(&mut self, resolution: &Resolution) -> Option<ResolvedRoute<'_>> {
        let len = resolution.mount_len?;
        let at = resolution.last();
        match self.trie.find_ancestor_mut(at) {
            Some((RouteTarget::Store(store), suffix)) => Some(ResolvedRoute {
                store,
                suffix,
                prefix: at.slice(0, len),
            }),
            _ => None,
        }
    }

    /// The child names under `from` that lead to mounted stores: a trie
    /// child of any path the resolution visited whose subtree holds a store.
    fn mounted_children(&self, resolution: &Resolution) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for hop in &resolution.hops {
            let Some(node) = self.trie.get_subtrie(hop) else {
                continue;
            };
            for (name, child) in node.children() {
                if child
                    .iter()
                    .any(|(_, target)| matches!(target, RouteTarget::Store(_)))
                {
                    names.insert(name.to_string());
                }
            }
        }
        names
    }

    /// The child names under `from` that lead to any route (store or
    /// redirect), at any path the resolution visited.
    fn route_children(&self, resolution: &Resolution) -> BTreeSet<String> {
        let mut names = BTreeSet::new();
        for hop in &resolution.hops {
            if let Some(node) = self.trie.get_subtrie(hop) {
                names.extend(
                    node.children()
                        .filter(|(_, child)| !child.is_empty())
                        .map(|(name, _)| name.to_string()),
                );
            }
        }
        names
    }

    /// Whether `read(at)` would be `Some`, without building its listing: a
    /// path that cannot be read (a write-only redirect, a cycle) is absent.
    ///
    /// The routed store is asked by name only (`read_children(..).is_some()`,
    /// which the `Reader` contract ties to `read(..).is_some()`), so listing a
    /// parent never materializes a redirect target's value. When
    /// `read_children` fails with anything but `NoRoute`
    /// (`UnsupportedFormat` — the default over raw records —,
    /// `PermissionDenied`, `Overloaded`, ...) the store is asked with `read`
    /// instead, and the child is absent only if that also fails or is
    /// `None`; that is the only case in which listing reads a target. Stores
    /// whose reads have effects should answer `read_children` themselves.
    fn reads_present(&mut self, at: &Path) -> bool {
        let Ok(resolution) = self.resolve(at, false) else {
            return false;
        };
        if resolution.at_mount_point() || !self.mounted_children(&resolution).is_empty() {
            return true;
        }
        let Some(route) = self.route(&resolution) else {
            return false;
        };
        match route.store.read_children(&route.suffix) {
            Ok(names) => names.is_some(),
            Err(Error::NoRoute { .. }) => false,
            // Discovery refused or failed (unsupported, denied, overloaded):
            // the child may still be readable, so ask with `read`.
            Err(_) => matches!(route.store.read(&route.suffix), Ok(Some(_))),
        }
    }

    /// `read_children(from)` when routes lie beneath `from`: the names
    /// `read(from)` would list, built from the routed store's own
    /// `read_children` and the routes' presence, without reading values.
    ///
    /// A listing whose names are all canonical ids may be an array, which
    /// `read` keeps whole (no routes are merged into it) or replaces
    /// (when a route beneath is present); names alone cannot tell it from
    /// a map, so that case is projected from `read`.
    fn merged_children(
        &mut self,
        from: &Path,
        resolution: &Resolution,
        routes: BTreeSet<String>,
    ) -> Result<Option<Vec<String>>, Error> {
        let stores_below = !self.mounted_children(resolution).is_empty();
        let at_mount_point = resolution.at_mount_point();
        let names = match self.route(resolution) {
            Some(route) => route.store.read_children(&route.suffix)?,
            None if stores_below => None,
            None => return Err(resolution.no_route()),
        };
        if names.is_none() && !stores_below && !at_mount_point {
            return Ok(None);
        }
        if names.as_ref().is_some_and(|names| {
            !names.is_empty() && names.iter().all(|n| PathComponent::id_of(n).is_some())
        }) {
            return Ok(self
                .read(from)?
                .and_then(|record| record.as_value().map(crate::children::names_of_value)));
        }
        // A map (or a scalar or empty container, which lists nothing and is
        // shadowed by present routes): its names, less absent routes, plus
        // present ones, in key order as `read`'s map lists them.
        let mut merged: BTreeMap<String, String> = names
            .unwrap_or_default()
            .into_iter()
            .map(|name| {
                (
                    PathComponent::key_of(&name).map_or_else(|| name.clone(), Cow::into_owned),
                    name,
                )
            })
            .collect();
        for name in routes {
            let Some(key) = PathComponent::key_of(&name).map(Cow::into_owned) else {
                continue;
            };
            if self.reads_present(&from.child(PathComponent::trusted(name.clone()))) {
                merged.insert(key, name);
            } else {
                merged.remove(&key);
            }
        }
        Ok(Some(merged.into_values().collect()))
    }
}

/// Refuse a route path that a parent listing could never show: one with a
/// `_N_` component that spells no key (`PathComponent::key_of` is `None`,
/// such as `_N_x`, which decodes to `x` but is not how `x` is spelled).
pub(crate) fn check_listable(path: &Path) -> Result<(), Error> {
    match path.iter().find(|c| PathComponent::key_of(c).is_none()) {
        Some(c) => Err(Error::invalid_argument(format!(
            "cannot route '{path}': '{c}' is not the PathComponent::encode spelling of any \
             key, so no listing could show it"
        ))),
        None => Ok(()),
    }
}

/// The overlay's link to the child at `at`: overlay-relative, carrying the
/// type information of a Reference the routed store listed there, if any.
fn overlay_link(at: &Path, listed: Option<&Value>) -> Value {
    Reference {
        path: at.to_string(),
        type_info: listed
            .and_then(Reference::from_value)
            .and_then(|link| link.type_info),
    }
    .to_value()
}

impl Reader for OverlayStore {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        let resolution = self.resolve(from, false)?;
        let stores_below = !self.mounted_children(&resolution).is_empty();
        let record = match self.route(&resolution) {
            Some(route) => route.store.read(&route.suffix)?,
            None if stores_below => None,
            None => return Err(resolution.no_route()),
        };
        // Present exactly when `reads_present` says so: data, a mount point,
        // or stores beneath. Redirects alone do not make a path present.
        if record.is_none() && !stores_below && !resolution.at_mount_point() {
            return Ok(None);
        }
        let children = self.route_children(&resolution);
        if children.is_empty() {
            return Ok(Some(record.unwrap_or_else(|| Record::parsed(Value::map()))));
        }
        let entries: Vec<(String, bool)> = children
            .into_iter()
            .map(|name| {
                let at = from.child(PathComponent::trusted(name.clone()));
                let present = self.reads_present(&at);
                (name, present)
            })
            .collect();
        let any_present = entries.iter().any(|(_, present)| *present);
        let mut map = match record {
            Some(Record::Parsed(Value::Map(map))) => map,
            None => BTreeMap::new(),
            Some(Record::Parsed(_)) if any_present => BTreeMap::new(),
            Some(Record::Parsed(other)) => return Ok(Some(Record::Parsed(other))),
            Some(raw) => return Err(Error::UnsupportedFormat(raw.format())),
        };
        for (name, present) in entries {
            let Some(key) = PathComponent::key_of(&name).map(|key| key.into_owned()) else {
                continue;
            };
            if !present {
                map.remove(&key);
                continue;
            }
            let at = from.child(PathComponent::trusted(name));
            let link = overlay_link(&at, map.get(&key));
            map.insert(key, link);
        }
        Ok(Some(Record::parsed(Value::Map(map))))
    }

    fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
        let resolution = self.resolve(from, false)?;
        let routes = self.route_children(&resolution);
        if !routes.is_empty() {
            return self.merged_children(from, &resolution, routes);
        }
        let at_mount_point = resolution.at_mount_point();
        let Some(route) = self.route(&resolution) else {
            return Err(resolution.no_route());
        };
        let names = route.store.read_children(&route.suffix)?;
        Ok(names.or_else(|| at_mount_point.then(Vec::new)))
    }

    fn read_children_page(
        &mut self,
        from: &Path,
        offset: usize,
        limit: usize,
    ) -> Result<Option<crate::ChildPage>, Error> {
        let resolution = self.resolve(from, false)?;
        if !self.route_children(&resolution).is_empty() {
            crate::children::check_page_limit(limit)?;
            return self
                .read_children(from)?
                .map(|names| crate::children::page_names(names, offset, limit))
                .transpose();
        }
        let at_mount_point = resolution.at_mount_point();
        let Some(route) = self.route(&resolution) else {
            return Err(resolution.no_route());
        };
        match route
            .store
            .read_children_page(&route.suffix, offset, limit)?
        {
            None if at_mount_point => {
                crate::children::page_names(Vec::new(), offset, limit).map(Some)
            }
            page => Ok(page),
        }
    }
}

impl Writer for OverlayStore {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        let resolution = self.resolve(to, true)?;
        let Some(route) = self.route(&resolution) else {
            return Err(resolution.no_route());
        };
        let result_suffix = route.store.write(&route.suffix, data)?;
        Ok(route.prefix.join(&result_suffix))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{path, MemoryStore, ReadOnly, Value};

    fn store_with(path: &Path, value: Value) -> MemoryStore {
        let mut store = MemoryStore::new();
        store.write(path, Record::parsed(value)).unwrap();
        store
    }

    fn value_of(overlay: &mut OverlayStore, at: &Path) -> Option<Value> {
        overlay
            .read(at)
            .unwrap()
            .map(|r| r.into_value(&crate::NoCodec).unwrap())
    }

    #[test]
    fn basic_routing() {
        let mut overlay = OverlayStore::new();

        overlay
            .mount(
                path!("users"),
                store_with(&path!("alice"), Value::from("Alice")),
            )
            .unwrap();
        overlay
            .mount(
                path!("config"),
                store_with(&path!("theme"), Value::from("dark")),
            )
            .unwrap();

        assert_eq!(
            value_of(&mut overlay, &path!("users/alice")),
            Some(Value::from("Alice"))
        );
        assert_eq!(
            value_of(&mut overlay, &path!("config/theme")),
            Some(Value::from("dark"))
        );
    }

    #[test]
    fn mount_replaces_existing() {
        let mut overlay = OverlayStore::new();

        let store1 = store_with(&path!("key"), Value::from("first"));
        let store2 = store_with(&path!("key"), Value::from("second"));

        // Mount store1, then replace with store2
        let old = overlay.mount(path!("data"), store1).unwrap();
        assert!(old.is_none());

        let old = overlay.mount(path!("data"), store2).unwrap();
        assert!(old.is_some());

        assert_eq!(
            value_of(&mut overlay, &path!("data/key")),
            Some(Value::from("second"))
        );

        // Only one store mounted
        assert_eq!(overlay.store_count(), 1);
    }

    #[test]
    fn root_mount() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(path!(""), store_with(&path!("test"), Value::from("value")))
            .unwrap();
        assert_eq!(
            value_of(&mut overlay, &path!("test")),
            Some(Value::from("value"))
        );
    }

    #[test]
    fn no_route_error() {
        let mut overlay = OverlayStore::new();

        let result = overlay.read(&path!("nonexistent"));
        assert!(matches!(result, Err(Error::NoRoute { .. })));
        assert!(matches!(
            overlay.read_children(&path!("nonexistent")),
            Err(Error::NoRoute { .. })
        ));
        assert!(matches!(
            overlay.read_children_page(&path!("nonexistent"), 0, 1),
            Err(Error::NoRoute { .. })
        ));
    }

    #[test]
    fn write_through_overlay() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("data"), MemoryStore::new()).unwrap();

        let result = overlay.write(&path!("data/key"), Record::parsed(Value::from("value")));
        assert!(result.is_ok());
        assert_eq!(
            value_of(&mut overlay, &path!("data/key")),
            Some(Value::from("value"))
        );
    }

    #[test]
    fn read_only_mount_rejects_writes() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(path!("readonly"), ReadOnly::new(MemoryStore::new()))
            .unwrap();

        let result = overlay.write(&path!("readonly/key"), Record::parsed(Value::from("value")));
        assert!(matches!(result, Err(Error::PermissionDenied { .. })));
    }

    #[test]
    fn store_count() {
        let mut overlay = OverlayStore::new();
        assert_eq!(overlay.store_count(), 0);

        overlay.mount(path!("a"), MemoryStore::new()).unwrap();
        assert_eq!(overlay.store_count(), 1);

        overlay.mount(path!("b"), MemoryStore::new()).unwrap();
        assert_eq!(overlay.store_count(), 2);
    }

    #[test]
    fn overlay_store_default() {
        let overlay = OverlayStore::default();
        assert_eq!(overlay.store_count(), 0);
    }

    #[test]
    fn write_no_route_error() {
        let mut overlay = OverlayStore::new();
        let result = overlay.write(&path!("nonexistent"), Record::parsed(Value::Null));
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("no route"));
    }

    #[test]
    fn write_returns_full_path() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("prefix"), MemoryStore::new()).unwrap();

        // Write returns the full path including the prefix
        let result = overlay.write(&path!("prefix/key"), Record::parsed(Value::from("data")));
        assert_eq!(result.unwrap(), path!("prefix/key"));
    }

    #[test]
    fn nested_prefix() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(
                path!("a/b"),
                store_with(&path!("deep/key"), Value::from("value")),
            )
            .unwrap();
        assert_eq!(
            value_of(&mut overlay, &path!("a/b/deep/key")),
            Some(Value::from("value"))
        );
    }

    #[test]
    fn unmount_existing() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("a"), MemoryStore::new()).unwrap();
        overlay.mount(path!("b"), MemoryStore::new()).unwrap();
        assert_eq!(overlay.store_count(), 2);

        // Unmount "a"
        let removed = overlay.unmount(&path!("a"));
        assert!(removed.is_some());
        assert_eq!(overlay.store_count(), 1);

        // Reading from "a" should now fail
        let result = overlay.read(&path!("a/key"));
        assert!(result.is_err());

        // "b" should still work
        overlay
            .write(&path!("b/key"), Record::parsed(Value::from("test")))
            .unwrap();
        let result = overlay.read(&path!("b/key"));
        assert!(result.unwrap().is_some());
    }

    #[test]
    fn unmount_nonexistent() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("a"), MemoryStore::new()).unwrap();

        // Try to unmount non-existent
        let removed = overlay.unmount(&path!("nonexistent"));
        assert!(removed.is_none());
        assert_eq!(overlay.store_count(), 1);
    }

    #[test]
    fn unmount_keeps_children() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("data"), MemoryStore::new()).unwrap();
        overlay
            .mount(path!("data/nested"), MemoryStore::new())
            .unwrap();
        assert_eq!(overlay.store_count(), 2);

        // Write to nested
        overlay
            .write(
                &path!("data/nested/key"),
                Record::parsed(Value::from("nested_value")),
            )
            .unwrap();

        // Unmount data (not nested)
        overlay.unmount(&path!("data"));
        assert_eq!(overlay.store_count(), 1);

        // nested should still work
        let result = overlay.read(&path!("data/nested/key")).unwrap();
        assert!(result.is_some());
    }

    #[test]
    fn deeper_mount_wins() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("data"), MemoryStore::new()).unwrap();
        overlay
            .mount(path!("data/special"), MemoryStore::new())
            .unwrap();

        // Write to data/special/key goes to the special store
        overlay
            .write(
                &path!("data/special/key"),
                Record::parsed(Value::from("special")),
            )
            .unwrap();

        // Write to data/other/key goes to the data store
        overlay
            .write(
                &path!("data/other/key"),
                Record::parsed(Value::from("other")),
            )
            .unwrap();

        // Unmount special
        overlay.unmount(&path!("data/special"));

        // data should still work
        let result = overlay.read(&path!("data/other/key")).unwrap();
        assert!(result.is_some());

        // But data/special/key is now routed to data store (which doesn't have it)
        let result = overlay.read(&path!("data/special/key")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn is_empty() {
        let mut overlay = OverlayStore::new();
        assert!(overlay.is_empty());

        overlay.mount(path!("a"), MemoryStore::new()).unwrap();
        assert!(!overlay.is_empty());

        overlay.unmount(&path!("a"));
        assert!(overlay.is_empty());
    }

    #[test]
    fn mount_boxed() {
        let mut overlay = OverlayStore::new();
        let store: StoreBox = Box::new(MemoryStore::new());
        overlay.mount_boxed(path!("boxed"), store).unwrap();

        overlay
            .write(&path!("boxed/key"), Record::parsed(Value::from("value")))
            .unwrap();
        let result = overlay.read(&path!("boxed/key")).unwrap();
        assert!(result.is_some());
    }

    #[test]
    fn fallthrough_routing() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("data"), MemoryStore::new()).unwrap();

        // Write via fallthrough (path goes deep but store is at data)
        overlay
            .write(
                &path!("data/deep/nested/key"),
                Record::parsed(Value::from("value")),
            )
            .unwrap();

        // Read via fallthrough
        let result = overlay.read(&path!("data/deep/nested/key")).unwrap();
        assert!(result.is_some());
    }

    #[test]
    fn empty_path_mounts_at_root() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!(""), MemoryStore::new()).unwrap();

        // Everything routes to root store
        overlay
            .write(&path!("any/path"), Record::parsed(Value::from("v")))
            .unwrap();
        let result = overlay.read(&path!("any/path")).unwrap();
        assert!(result.is_some());
    }

    // === One route per path ===

    #[test]
    fn a_store_and_a_redirect_never_share_a_path() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(path!("data"), store_with(&path!("k"), Value::from(1i64)))
            .unwrap();
        overlay
            .add_redirect(path!("alias"), path!("data"), RedirectMode::ReadOnly, None)
            .unwrap();

        // A redirect over a store is refused, and the store keeps serving.
        assert!(matches!(
            overlay.add_redirect(path!("data"), path!("x"), RedirectMode::ReadOnly, None),
            Err(Error::Conflict { .. })
        ));
        assert_eq!(
            value_of(&mut overlay, &path!("data/k")),
            Some(Value::from(1i64))
        );
        // A store over a redirect is refused, and the redirect keeps working.
        assert!(matches!(
            overlay.mount(path!("alias"), MemoryStore::new()),
            Err(Error::Conflict { .. })
        ));
        assert_eq!(
            value_of(&mut overlay, &path!("alias/k")),
            Some(Value::from(1i64))
        );
        // A second redirect at the same path is refused too.
        assert!(matches!(
            overlay.add_redirect(path!("alias"), path!("y"), RedirectMode::ReadOnly, None),
            Err(Error::Conflict { .. })
        ));
        assert_eq!(overlay.list_redirects().len(), 1);
        // Unmount never removes a redirect.
        assert!(overlay.unmount(&path!("alias")).is_none());
        assert_eq!(overlay.list_redirects().len(), 1);
        assert_eq!(overlay.store_count(), 1);
    }

    // === Mount points in listings ===

    #[test]
    fn a_mount_shadows_the_parent_stores_key_in_its_listing() {
        let mut root = MemoryStore::new();
        root.write(&path!("users"), Record::parsed(Value::from(1i64)))
            .unwrap();
        root.write(&path!("plain"), Record::parsed(Value::from("p")))
            .unwrap();
        let mut overlay = OverlayStore::new();
        overlay.mount(path!(""), root).unwrap();
        overlay
            .mount(
                path!("users"),
                store_with(&path!("alice"), Value::from("A")),
            )
            .unwrap();
        // A store mounted beneath a missing path, two levels down.
        overlay
            .mount(path!("deep/er"), store_with(&path!("x"), Value::from(1i64)))
            .unwrap();
        // An empty store: its mount point still reads as present.
        overlay.mount(path!("empty"), MemoryStore::new()).unwrap();

        let listing = value_of(&mut overlay, &path!("")).unwrap();
        assert_eq!(
            listing.get(&path!("users")),
            Some(&Reference::new("users").to_value())
        );
        assert_eq!(
            listing.get(&path!("deep")),
            Some(&Reference::new("deep").to_value())
        );
        assert_eq!(listing.get(&path!("plain")), Some(&Value::from("p")));
        assert_eq!(
            value_of(&mut overlay, &path!("users")),
            Some(Value::Map([("alice".to_string(), Value::from("A"))].into()))
        );
        assert_eq!(
            value_of(&mut overlay, &path!("deep")),
            Some(Value::Map(
                [("er".to_string(), Reference::new("deep/er").to_value())].into()
            ))
        );
        assert_eq!(value_of(&mut overlay, &path!("empty")), Some(Value::map()));
        assert_eq!(
            overlay.read_children(&path!("empty")).unwrap(),
            Some(vec![])
        );
        assert_eq!(
            overlay
                .read_children_page(&path!("empty"), 0, 3)
                .unwrap()
                .unwrap()
                .names,
            Vec::<String>::new()
        );
        assert_eq!(
            overlay.read_children(&path!("")).unwrap(),
            Some(vec![
                "deep".to_string(),
                "empty".into(),
                "plain".into(),
                "users".into()
            ])
        );
        let page = overlay
            .read_children_page(&path!(""), 1, 2)
            .unwrap()
            .unwrap();
        assert_eq!(page.names, vec!["empty".to_string(), "plain".into()]);
        crate::conformance::check_read_consistency(&mut overlay, &path!(""), 6);
    }

    #[test]
    fn mounts_without_a_root_store_are_still_discoverable() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(path!("a/b"), store_with(&path!("k"), Value::from(1i64)))
            .unwrap();
        overlay.mount(path!("c"), MemoryStore::new()).unwrap();
        // A redirect that reads as present is listed like a mount.
        overlay
            .add_redirect(path!("alias"), path!("a/b"), RedirectMode::ReadOnly, None)
            .unwrap();
        assert_eq!(
            overlay.read_children(&path!("")).unwrap(),
            Some(vec!["a".to_string(), "alias".into(), "c".into()])
        );
        crate::conformance::check_read_consistency(&mut overlay, &path!(""), 6);
        // A scalar shadowed by a mount beneath it: the mount wins.
        let mut overlay = OverlayStore::new();
        overlay
            .mount(path!("s"), store_with(&path!(""), Value::from("scalar")))
            .unwrap();
        overlay.mount(path!("s/m"), MemoryStore::new()).unwrap();
        assert_eq!(
            value_of(&mut overlay, &path!("s")),
            Some(Value::Map(
                [("m".to_string(), Reference::new("s/m").to_value())].into()
            ))
        );
        crate::conformance::check_read_consistency(&mut overlay, &path!(""), 4);
    }

    #[test]
    fn mounts_beneath_a_redirect_target_are_listed_at_the_alias() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(path!("data"), store_with(&path!("k"), Value::from(1i64)))
            .unwrap();
        overlay
            .mount(
                path!("data/sub"),
                store_with(&path!("x"), Value::from(2i64)),
            )
            .unwrap();
        overlay
            .add_redirect(path!("alias"), path!("data"), RedirectMode::ReadOnly, None)
            .unwrap();
        let listing = value_of(&mut overlay, &path!("alias")).unwrap();
        assert_eq!(listing.get(&path!("k")), Some(&Value::from(1i64)));
        assert_eq!(
            listing.get(&path!("sub")),
            Some(&Reference::new("alias/sub").to_value())
        );
        crate::conformance::check_read_consistency(&mut overlay, &path!("alias"), 4);
    }

    // === Discovery verbs ===

    /// Store that answers discovery from its own index without ever serving
    /// a readable record, so any fallback to `read` + projection is visible.
    struct IndexOnly;

    impl Reader for IndexOnly {
        fn read(&mut self, _from: &Path) -> Result<Option<Record>, Error> {
            panic!("discovery must not fall back to read")
        }

        fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
            Ok(Some(vec![format!("child_of_{}", from.len())]))
        }

        fn read_children_page(
            &mut self,
            from: &Path,
            offset: usize,
            limit: usize,
        ) -> Result<Option<crate::ChildPage>, Error> {
            let _ = from;
            Ok(Some(crate::ChildPage::new(
                vec![format!("page_{offset}_{limit}")],
                None,
            )))
        }
    }

    impl Writer for IndexOnly {
        fn write(&mut self, to: &Path, _data: Record) -> Result<Path, Error> {
            Ok(to.clone())
        }
    }

    #[test]
    fn read_children_forwards_to_routed_store_with_prefix_stripped() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("idx"), IndexOnly).unwrap();

        assert_eq!(
            overlay.read_children(&path!("idx/a/b")).unwrap(),
            Some(vec!["child_of_2".to_string()])
        );
        let page = overlay
            .read_children_page(&path!("idx/a"), 3, 7)
            .unwrap()
            .unwrap();
        assert_eq!(page.names, vec!["page_3_7".to_string()]);
    }

    #[test]
    fn read_children_forwards_through_redirect_and_root_mount() {
        let mut overlay = OverlayStore::new();
        let mut root = MemoryStore::new();
        root.write(&path!("users/alice"), Record::parsed(Value::from(1i64)))
            .unwrap();
        root.write(&path!("users/bob"), Record::parsed(Value::from(2i64)))
            .unwrap();
        overlay.mount(path!(""), root).unwrap();
        overlay
            .add_redirect(path!("alias"), path!("users"), RedirectMode::ReadOnly, None)
            .unwrap();

        // Root mount: no prefix to strip.
        assert_eq!(
            overlay.read_children(&path!("users")).unwrap(),
            Some(vec!["alice".to_string(), "bob".to_string()])
        );
        // Redirect: `alias` resolves to `users` before reaching the store.
        assert_eq!(
            overlay.read_children(&path!("alias")).unwrap(),
            Some(vec!["alice".to_string(), "bob".to_string()])
        );
        let page = overlay
            .read_children_page(&path!("alias"), 1, 1)
            .unwrap()
            .unwrap();
        assert_eq!(page.names, vec!["bob".to_string()]);
        assert_eq!(page.next, None);
        // Missing under a routed store is None, not NoRoute.
        assert_eq!(overlay.read_children(&path!("nothing")).unwrap(), None);
    }

    // === Redirect tests ===

    #[test]
    fn redirect_basic() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(
                path!("data"),
                store_with(&path!("key"), Value::from("value")),
            )
            .unwrap();
        overlay
            .add_redirect(path!("alias"), path!("data"), RedirectMode::ReadWrite, None)
            .unwrap();

        // Reading /alias/key should follow redirect to /data/key
        assert_eq!(
            value_of(&mut overlay, &path!("alias/key")),
            Some(Value::from("value"))
        );
    }

    #[test]
    fn redirect_write() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("data"), MemoryStore::new()).unwrap();
        overlay
            .add_redirect(path!("alias"), path!("data"), RedirectMode::ReadWrite, None)
            .unwrap();

        // Write via redirect
        overlay
            .write(&path!("alias/key"), Record::parsed(Value::from("written")))
            .unwrap();

        // Read via original path
        assert_eq!(
            value_of(&mut overlay, &path!("data/key")),
            Some(Value::from("written"))
        );
    }

    #[test]
    fn redirect_read_only_denies_writes() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(
                path!("data"),
                store_with(&path!("key"), Value::from("value")),
            )
            .unwrap();
        overlay
            .add_redirect(
                path!("readonly"),
                path!("data"),
                RedirectMode::ReadOnly,
                None,
            )
            .unwrap();

        // Reading works
        let result = overlay.read(&path!("readonly/key")).unwrap();
        assert!(result.is_some());

        // Writing is denied — explicitly, not reported as a missing route.
        let result = overlay.write(&path!("readonly/key"), Record::parsed(Value::Null));
        assert!(matches!(result, Err(Error::PermissionDenied { .. })));
    }

    #[test]
    fn redirect_write_only_denies_reads() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("data"), MemoryStore::new()).unwrap();
        overlay
            .add_redirect(
                path!("writeonly"),
                path!("data"),
                RedirectMode::WriteOnly,
                None,
            )
            .unwrap();

        // Writing works
        overlay
            .write(
                &path!("writeonly/key"),
                Record::parsed(Value::from("value")),
            )
            .unwrap();

        // Reading (any verb) is denied
        assert!(matches!(
            overlay.read(&path!("writeonly/key")),
            Err(Error::PermissionDenied { .. })
        ));
        assert!(matches!(
            overlay.read_children(&path!("writeonly")),
            Err(Error::PermissionDenied { .. })
        ));

        // But original path still works
        let result = overlay.read(&path!("data/key")).unwrap();
        assert!(result.is_some());
    }

    #[test]
    fn redirect_cycle_detection() {
        let mut overlay = OverlayStore::new();

        // Create a cycle: /a -> /b -> /a
        overlay
            .add_redirect(path!("a"), path!("b"), RedirectMode::ReadWrite, None)
            .unwrap();
        overlay
            .add_redirect(path!("b"), path!("a"), RedirectMode::ReadWrite, None)
            .unwrap();

        // Attempting to resolve should detect the cycle: a state conflict.
        let err = overlay.read(&path!("a/key")).unwrap_err();
        assert!(matches!(err, Error::Conflict { .. }), "{err}");
        assert!(err.to_string().contains("cycle"));
        assert!(matches!(
            overlay.write(&path!("b"), Record::parsed(Value::Null)),
            Err(Error::Conflict { .. })
        ));
    }

    #[test]
    fn redirect_chain() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(
                path!("data"),
                store_with(&path!("key"), Value::from("chained")),
            )
            .unwrap();

        // Create a chain: /a -> /b -> /data
        overlay
            .add_redirect(path!("b"), path!("data"), RedirectMode::ReadWrite, None)
            .unwrap();
        overlay
            .add_redirect(path!("a"), path!("b"), RedirectMode::ReadWrite, None)
            .unwrap();

        // Reading through the chain works
        assert_eq!(
            value_of(&mut overlay, &path!("a/key")),
            Some(Value::from("chained"))
        );
    }

    #[test]
    fn redirect_to_unmounted_target_is_no_route() {
        let mut overlay = OverlayStore::new();
        overlay
            .add_redirect(path!("alias"), path!("gone"), RedirectMode::ReadWrite, None)
            .unwrap();
        assert!(matches!(
            overlay.read(&path!("alias/key")),
            Err(Error::NoRoute { path }) if path == path!("gone/key")
        ));
    }

    #[test]
    fn redirect_remove_for_mount() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("data"), MemoryStore::new()).unwrap();

        // Add redirects with source_mount
        for (from, source) in [
            (path!("alias1"), "mymount"),
            (path!("alias2"), "mymount"),
            (path!("other"), "othermount"),
        ] {
            overlay
                .add_redirect(
                    from,
                    path!("data"),
                    RedirectMode::ReadWrite,
                    Some(source.to_string()),
                )
                .unwrap();
        }

        assert_eq!(overlay.list_redirects().len(), 3);

        // Remove redirects for "mymount"
        overlay.remove_redirects_for_mount("mymount");

        // Only "other" redirect remains
        let redirects = overlay.list_redirects();
        assert_eq!(redirects.len(), 1);
        assert_eq!(redirects[0].0, path!("other"));
    }

    #[test]
    fn redirect_list() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("data"), MemoryStore::new()).unwrap();

        overlay
            .add_redirect(path!("alias"), path!("data"), RedirectMode::ReadOnly, None)
            .unwrap();

        let redirects = overlay.list_redirects();
        assert_eq!(redirects.len(), 1);
        assert_eq!(redirects[0].0, path!("alias"));
        assert_eq!(redirects[0].1, path!("data"));
        assert_eq!(redirects[0].2, RedirectMode::ReadOnly);
        // Redirects are not stores.
        assert_eq!(overlay.store_count(), 1);
    }

    // === Review counterexamples ===

    fn mem(entries: &[(&str, Value)]) -> MemoryStore {
        let mut store = MemoryStore::new();
        for (p, v) in entries {
            store
                .write(&Path::parse(p).unwrap(), Record::parsed(v.clone()))
                .unwrap();
        }
        store
    }

    #[test]
    fn a_redirect_settles_the_routed_stores_key_under_its_name() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(path!(""), mem(&[("alias/k", Value::from(1i64))]))
            .unwrap();
        overlay
            .mount(path!("data"), mem(&[("k", Value::from(2i64))]))
            .unwrap();
        overlay
            .add_redirect(path!("alias"), path!("data"), RedirectMode::ReadOnly, None)
            .unwrap();
        let root = value_of(&mut overlay, &path!("")).unwrap();
        assert_eq!(
            root.get(&path!("alias")),
            Some(&Reference::new("alias").to_value())
        );
        crate::conformance::check_read_consistency(&mut overlay, &path!(""), 6);

        // A redirect whose target is absent removes the routed store's key.
        let mut overlay = OverlayStore::new();
        overlay
            .mount(path!(""), mem(&[("gone/k", Value::from(1i64))]))
            .unwrap();
        overlay.mount(path!("data"), MemoryStore::new()).unwrap();
        overlay
            .add_redirect(
                path!("gone"),
                path!("data/missing"),
                RedirectMode::ReadOnly,
                None,
            )
            .unwrap();
        let root = value_of(&mut overlay, &path!("")).unwrap();
        assert_eq!(root.get(&path!("gone")), None);
        assert_eq!(
            overlay.read_children(&path!("")).unwrap(),
            Some(vec!["data".to_string()])
        );
        crate::conformance::check_read_consistency(&mut overlay, &path!(""), 6);
    }

    #[test]
    fn route_links_are_overlay_relative_and_keep_the_stores_type() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(
                path!("m"),
                mem(&[
                    ("c", Reference::with_type("c", "thing").to_value()),
                    ("real/c", Value::from("m's c")),
                ]),
            )
            .unwrap();
        overlay
            .mount(path!("m/c"), mem(&[("x", Value::from(1i64))]))
            .unwrap();
        overlay
            .mount(path!("m/d"), mem(&[("y", Value::from(2i64))]))
            .unwrap();
        overlay
            .add_redirect(path!("alias"), path!("m"), RedirectMode::ReadOnly, None)
            .unwrap();
        overlay
            .mount(path!("alias/c"), mem(&[("who", Value::from("alias's c"))]))
            .unwrap();
        // One base for the whole listing: the overlay. The store's type
        // information survives; its store-relative path does not.
        let m = value_of(&mut overlay, &path!("m")).unwrap();
        assert_eq!(
            m.get(&path!("c")),
            Some(&Reference::with_type("m/c", "thing").to_value())
        );
        assert_eq!(m.get(&path!("d")), Some(&Reference::new("m/d").to_value()));
        // Through the alias, the link names what the alias serves.
        let alias = value_of(&mut overlay, &path!("alias")).unwrap();
        assert_eq!(
            alias.get(&path!("c")),
            Some(&Reference::with_type("alias/c", "thing").to_value())
        );
        crate::conformance::check_read_consistency(&mut overlay, &path!(""), 6);
    }

    #[test]
    fn listing_a_parent_probes_redirect_targets_by_name() {
        use std::sync::{Arc, Mutex};
        /// Records every `read`; answers `read_children` from its own map.
        struct Counting(MemoryStore, Arc<Mutex<Vec<String>>>);
        impl Reader for Counting {
            fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
                self.1.lock().unwrap().push(from.to_string());
                self.0.read(from)
            }
            fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
                self.0.read_children(from)
            }
        }
        impl Writer for Counting {
            fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
                self.0.write(to, data)
            }
        }
        let reads = Arc::new(Mutex::new(Vec::new()));
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("p"), MemoryStore::new()).unwrap();
        overlay
            .mount(
                path!("big"),
                Counting(
                    mem(&[("outstanding/0", Value::from("pending request"))]),
                    reads.clone(),
                ),
            )
            .unwrap();
        for i in 0..5usize {
            overlay
                .add_redirect(
                    path!("p").child(i),
                    path!("big/outstanding/0"),
                    RedirectMode::ReadOnly,
                    None,
                )
                .unwrap();
        }
        let p = value_of(&mut overlay, &path!("p")).unwrap();
        assert_eq!(crate::children::names_of_value(&p).len(), 5);
        assert!(reads.lock().unwrap().is_empty(), "{:?}", reads.lock());
    }

    #[test]
    fn listing_names_above_routes_does_not_read_the_routed_store() {
        use std::sync::{Arc, Mutex};
        /// Records every `read`; answers `read_children` from its own map.
        struct Counting(MemoryStore, Arc<Mutex<Vec<String>>>);
        impl Reader for Counting {
            fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
                self.1.lock().unwrap().push(from.to_string());
                self.0.read(from)
            }
            fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
                self.0.read_children(from)
            }
        }
        impl Writer for Counting {
            fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
                self.0.write(to, data)
            }
        }
        let reads = Arc::new(Mutex::new(Vec::new()));
        let mut root = mem(&[("a/deep", Value::from(1)), ("gone", Value::from(2))]);
        root.write(
            &Path::from_components(vec![PathComponent::encode("x-y").into_string()]),
            Record::parsed(Value::from(3)),
        )
        .unwrap();
        let mut overlay = OverlayStore::new();
        overlay
            .mount(path!(""), Counting(root, reads.clone()))
            .unwrap();
        overlay.mount(path!("m"), MemoryStore::new()).unwrap();
        // An absent redirect target removes the name it shadows.
        overlay
            .add_redirect(
                path!("gone"),
                path!("nowhere"),
                RedirectMode::ReadOnly,
                None,
            )
            .unwrap();
        let names = overlay.read_children(&path!("")).unwrap().unwrap();
        let page = overlay
            .read_children_page(&path!(""), 1, 2)
            .unwrap()
            .unwrap();
        assert!(reads.lock().unwrap().is_empty(), "{:?}", reads.lock());
        let listed = crate::children::names_of_value(&value_of(&mut overlay, &path!("")).unwrap());
        assert_eq!(names, listed);
        assert_eq!(names, ["a", "m", PathComponent::encode("x-y").as_str()]);
        assert_eq!(page.names, names[1..3]);
    }

    #[test]
    fn listing_names_above_routes_matches_read_for_every_shape() {
        let shapes = [
            Value::from(7),
            Value::Array(vec![Value::from(1), Value::from(2)]),
            Value::map(),
        ];
        for shape in shapes {
            for route in ["0", "5", "k"] {
                for present in [true, false] {
                    let mut overlay = OverlayStore::new();
                    overlay
                        .mount(path!(""), store_with(&path!("p"), shape.clone()))
                        .unwrap();
                    let at = path!("p").join(&Path::parse(route).unwrap());
                    if present {
                        overlay.mount(at, MemoryStore::new()).unwrap();
                    } else {
                        overlay
                            .add_redirect(at, path!("nowhere"), RedirectMode::ReadOnly, None)
                            .unwrap();
                    }
                    let listed = value_of(&mut overlay, &path!("p"))
                        .map(|v| crate::children::names_of_value(&v));
                    assert_eq!(
                        overlay.read_children(&path!("p")).unwrap(),
                        listed,
                        "{shape:?} {route} {present}"
                    );
                }
            }
        }
    }

    #[test]
    fn write_only_redirects_and_mounts_beneath_them_are_refused() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("data"), MemoryStore::new()).unwrap();
        overlay
            .add_redirect(path!("w"), path!("data"), RedirectMode::WriteOnly, None)
            .unwrap();
        assert!(matches!(
            overlay.mount(path!("w/s"), MemoryStore::new()),
            Err(Error::Conflict { .. })
        ));
        overlay.mount(path!("m/s"), MemoryStore::new()).unwrap();
        assert!(matches!(
            overlay.add_redirect(path!("m"), path!("data"), RedirectMode::WriteOnly, None),
            Err(Error::Conflict { .. })
        ));
        // Read-write redirects above stores are fine.
        overlay
            .add_redirect(path!("m"), path!("data"), RedirectMode::ReadWrite, None)
            .unwrap();
        crate::conformance::check_read_consistency(&mut overlay, &path!(""), 6);
    }

    #[test]
    fn unreadable_routes_are_not_listed() {
        // A cycle beneath a path: listed nowhere, so nothing dangles.
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("data"), MemoryStore::new()).unwrap();
        overlay
            .add_redirect(path!("x/a"), path!("x/b"), RedirectMode::ReadOnly, None)
            .unwrap();
        overlay
            .add_redirect(path!("x/b"), path!("x/a"), RedirectMode::ReadOnly, None)
            .unwrap();
        assert_eq!(
            overlay.read_children(&path!("")).unwrap(),
            Some(vec!["data".to_string()])
        );
        crate::conformance::check_read_consistency(&mut overlay, &path!(""), 6);
    }

    #[test]
    fn routes_at_spellings_of_no_key_are_refused() {
        let mut overlay = OverlayStore::new();
        let unlisted = Path::from_components(vec!["a".to_string(), "_N_x".to_string()]);
        assert!(matches!(
            overlay.mount(unlisted.clone(), MemoryStore::new()),
            Err(Error::InvalidArgument { .. })
        ));
        assert!(matches!(
            overlay.add_redirect(unlisted, path!("b"), RedirectMode::ReadWrite, None),
            Err(Error::InvalidArgument { .. })
        ));
        assert!(overlay.is_empty());
        // A canonical spelling is listed under the key it spells.
        let spelled = path!("a").child(PathComponent::encode("x-y"));
        overlay.mount(spelled.clone(), MemoryStore::new()).unwrap();
        let listing = overlay.read(&path!("a")).unwrap().unwrap();
        assert_eq!(
            listing.as_value().unwrap(),
            &Value::Map(BTreeMap::from([(
                "x-y".to_string(),
                Reference::new(spelled.to_string()).to_value()
            )]))
        );
        crate::conformance::check_read_consistency(&mut overlay, &path!(""), 4);
    }

    #[test]
    fn redirects_cannot_grow_without_end() {
        let mut overlay = OverlayStore::new();
        // Into its own subtree: refused outright.
        for (from, to) in [(path!("a"), path!("a/b")), (path!("a"), path!("a"))] {
            assert!(matches!(
                overlay.add_redirect(from, to, RedirectMode::ReadWrite, None),
                Err(Error::InvalidArgument { .. })
            ));
        }
        assert!(overlay.list_redirects().is_empty());
        // Mutually growing redirects never repeat a hop; the cap ends them.
        overlay
            .add_redirect(path!("a"), path!("b/c"), RedirectMode::ReadWrite, None)
            .unwrap();
        overlay
            .add_redirect(path!("b"), path!("a/d"), RedirectMode::ReadWrite, None)
            .unwrap();
        let err = overlay.read(&path!("a/x")).unwrap_err();
        assert!(matches!(err, Error::Conflict { .. }), "{err}");
        assert!(err.to_string().contains("redirects"), "{err}");
    }

    struct RawRoot;
    impl Reader for RawRoot {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            Ok(from.is_empty().then(|| {
                Record::raw(
                    bytes::Bytes::from_static(b"{\"keep\":1}"),
                    crate::Format::JSON,
                )
            }))
        }
        fn read_children(&mut self, from: &Path) -> Result<Option<Vec<String>>, Error> {
            Ok(from.is_empty().then(|| vec!["keep".to_string()]))
        }
    }
    impl Writer for RawRoot {
        fn write(&mut self, to: &Path, _: Record) -> Result<Path, Error> {
            Ok(to.clone())
        }
    }

    #[test]
    fn a_raw_parent_with_routes_beneath_is_unsupported_not_dropped() {
        let mut overlay = OverlayStore::new();
        overlay.mount(path!(""), RawRoot).unwrap();
        // With nothing beneath, the raw record passes through.
        assert!(overlay.read(&path!("")).unwrap().unwrap().is_raw());
        overlay.mount(path!("m"), MemoryStore::new()).unwrap();
        assert!(matches!(
            overlay.read(&path!("")),
            Err(Error::UnsupportedFormat(_))
        ));
    }

    #[test]
    fn mounts_beneath_redirects_survive_unmounting_the_target() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(path!("data"), mem(&[("k", Value::from(1i64))]))
            .unwrap();
        overlay
            .add_redirect(path!("alias"), path!("data"), RedirectMode::ReadWrite, None)
            .unwrap();
        overlay
            .mount(path!("alias/x"), mem(&[("y", Value::from(2i64))]))
            .unwrap();
        overlay
            .mount(path!("data/sub"), mem(&[("z", Value::from(3i64))]))
            .unwrap();
        crate::conformance::check_read_consistency(&mut overlay, &path!(""), 6);
        assert!(overlay.unmount(&path!("data")).is_some());
        crate::conformance::check_read_consistency(&mut overlay, &path!(""), 6);
        assert_eq!(
            value_of(&mut overlay, &path!("alias/sub/z")),
            Some(Value::from(3i64))
        );
        assert!(overlay.unmount(&path!("alias")).is_none());
        assert_eq!(overlay.list_redirects().len(), 1);
    }

    #[test]
    fn keys_colliding_with_mounts_at_several_depths_list_consistently() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(
                path!(""),
                mem(&[
                    ("a", Value::from("scalar a")),
                    ("b/c", Value::from("parent b/c")),
                    ("b/d", Value::from(1i64)),
                    ("e/f/g", Value::from("deep")),
                ]),
            )
            .unwrap();
        overlay.mount(path!("a/m"), MemoryStore::new()).unwrap();
        overlay
            .mount(path!("b/c"), mem(&[("own", Value::from(1i64))]))
            .unwrap();
        overlay
            .mount(path!("e/f/g/h"), mem(&[("i", Value::from(1i64))]))
            .unwrap();
        overlay
            .mount(path!("e/f/g/h/j"), MemoryStore::new())
            .unwrap();
        overlay
            .mount(path!("only/mount/here"), MemoryStore::new())
            .unwrap();
        crate::conformance::check_read_consistency(&mut overlay, &path!(""), 8);
        for p in [
            "",
            "a",
            "b",
            "e",
            "e/f",
            "e/f/g",
            "e/f/g/h",
            "only",
            "only/mount",
        ] {
            let at = Path::parse(p).unwrap();
            let names = overlay.read_children(&at).unwrap().unwrap();
            let page = overlay.read_children_page(&at, 0, 100).unwrap().unwrap();
            assert_eq!(names, page.names, "{p}");
            let value = value_of(&mut overlay, &at).unwrap();
            assert_eq!(crate::children::names_of_value(&value), names, "{p}");
        }
    }

    #[test]
    fn a_nested_overlay_mints_references_relative_to_its_own_root() {
        let mut inner = OverlayStore::new();
        inner.mount(path!("x/y"), MemoryStore::new()).unwrap();
        let mut overlay = OverlayStore::new();
        overlay.mount(path!("inner"), inner).unwrap();
        // Not rebased: the inner overlay's links are relative to `inner`.
        assert_eq!(
            value_of(&mut overlay, &path!("inner")),
            Some(Value::Map(
                [("x".to_string(), Reference::new("x").to_value())].into()
            ))
        );
        // So its subtree is certified with its own link base.
        let options = crate::conformance::ReadConsistency::new(6).with_link_base(path!("inner"));
        crate::conformance::check_read_consistency_with(&mut overlay, &path!("inner"), &options);
    }

    /// Readable, but refuses (or transiently fails) names-only discovery.
    struct NoListing(MemoryStore, fn() -> Error);
    impl Reader for NoListing {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            self.0.read(from)
        }
        fn read_children(&mut self, _: &Path) -> Result<Option<Vec<String>>, Error> {
            Err((self.1)())
        }
    }
    impl Writer for NoListing {
        fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
            self.0.write(to, data)
        }
    }

    #[test]
    fn a_child_whose_discovery_fails_is_listed_when_it_reads() {
        let errors: [fn() -> Error; 3] = [
            || Error::permission_denied("no listing"),
            || Error::overloaded("busy"),
            || Error::UnsupportedFormat(crate::Format::JSON),
        ];
        for error in errors {
            let mut overlay = OverlayStore::new();
            overlay
                .mount(path!(""), mem(&[("plain", Value::from(1i64))]))
                .unwrap();
            overlay
                .mount(
                    path!("data"),
                    NoListing(mem(&[("k", Value::from("readable"))]), error),
                )
                .unwrap();
            overlay
                .add_redirect(
                    path!("alias"),
                    path!("data/k"),
                    RedirectMode::ReadOnly,
                    None,
                )
                .unwrap();
            let root = value_of(&mut overlay, &path!("")).unwrap();
            assert_eq!(
                root.get(&path!("alias")),
                Some(&Reference::new("alias").to_value()),
                "{}",
                error()
            );
            assert_eq!(
                value_of(&mut overlay, &path!("alias")),
                Some(Value::from("readable"))
            );
        }
        // Control: a store that answers by name.
        let mut overlay = OverlayStore::new();
        overlay
            .mount(path!(""), mem(&[("plain", Value::from(1i64))]))
            .unwrap();
        overlay
            .mount(path!("data"), mem(&[("k", Value::from("readable"))]))
            .unwrap();
        overlay
            .add_redirect(
                path!("alias"),
                path!("data/k"),
                RedirectMode::ReadOnly,
                None,
            )
            .unwrap();
        let root = value_of(&mut overlay, &path!("")).unwrap();
        assert!(root.get(&path!("alias")).is_some());
    }

    #[test]
    fn a_failing_store_beneath_does_not_erase_the_routed_stores_key() {
        let mut overlay = OverlayStore::new();
        overlay
            .mount(path!("p"), mem(&[("c/own", Value::from("parent data"))]))
            .unwrap();
        overlay
            .mount(
                path!("q"),
                NoListing(mem(&[("k", Value::from(1i64))]), || {
                    Error::overloaded("busy")
                }),
            )
            .unwrap();
        // A redirect beneath p/c keeps `c` a route child of `p`.
        overlay
            .add_redirect(path!("p/c/r"), path!("q/k"), RedirectMode::ReadOnly, None)
            .unwrap();
        let p = value_of(&mut overlay, &path!("p")).unwrap();
        assert_eq!(p.get(&path!("c")), Some(&Reference::new("p/c").to_value()));
        let c = value_of(&mut overlay, &path!("p/c")).unwrap();
        assert_eq!(c.get(&path!("own")), Some(&Value::from("parent data")));
        assert_eq!(
            c.get(&path!("r")),
            Some(&Reference::new("p/c/r").to_value())
        );
    }
}
