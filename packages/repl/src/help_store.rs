//! Help store that provides documentation aggregation, search, and metadata.
//!
//! Mount at `/ctx/help` to provide:
//! - `read /ctx/help` - Every topic, as a map from topic name to a
//!   Reference to its address (`PathComponent::encode(topic)`)
//! - `read /ctx/help/meta` - Redirect info keyed by topic;
//!   `meta/{topic}[/field]` with the topic spelled by `PathComponent::encode`
//!   (`meta/sys/to`)
//! - `read /ctx/help/search/{query}` - Search across all topics; the query is
//!   one component (spelled by `PathComponent::encode`) and a field of the
//!   result may follow (`search/time/count`)
//!
//! Every key a read lists reads back beneath it (see
//! `structfs_core_store::conformance::check_read_consistency`). Mounted, a
//! topic's spelled address reads as its docs through the mount redirect;
//! only an unmounted help store answers it itself, with the topic's
//! `{title, description?, path}` summary. Topics whose spelling would be
//! `meta` or `search` are refused (`reserved_topic`).
//!
//! ## Docs Protocol
//!
//! Store-specific documentation is provided by stores themselves via a `docs` path.
//! When a store is mounted, the routing system always creates a redirect
//! from `/ctx/help/{name}` to `{mount}/docs`, where `{name}` is the mount
//! path without its leading `/`; the help topic index only lists mounts whose
//! `docs` path actually reads back a manifest.
//!
//! For example, mounting SysStore at `/ctx/sys` with docs at `/ctx/sys/docs`
//! creates a redirect: `/ctx/help/ctx/sys` -> `/ctx/sys/docs`.
//!
//! HelpStore holds NO content itself - it is purely an aggregator.

use collection_literals::btree;
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use structfs_core_store::mount_store::HELP_RESERVED;
use structfs_core_store::overlay_store::RedirectMode;
use structfs_core_store::{Error, Path, PathComponent, Reader, Record, Reference, Value, Writer};

/// What bare `search` reads as.
const SEARCH_USAGE: &str = "Search every help topic: read /ctx/help/search/<query>";

/// Manifest for a docs topic (used for search indexing).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DocsManifest {
    pub title: String,
    pub description: Option<String>,
    pub children: Vec<String>,
    pub keywords: Vec<String>,
}

impl DocsManifest {
    /// Create a default manifest for a topic.
    pub fn default_for(name: &str) -> Self {
        Self {
            title: name.to_string(),
            description: None,
            children: Vec::new(),
            keywords: Vec::new(),
        }
    }

    /// Parse a manifest from a Value.
    pub fn from_value(value: Value) -> Self {
        match value {
            Value::Map(map) => {
                let title = map
                    .get("title")
                    .and_then(|v| match v {
                        Value::String(s) => Some(s.clone()),
                        _ => None,
                    })
                    .unwrap_or_default();

                let description = map.get("description").and_then(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    _ => None,
                });

                let children = map
                    .get("children")
                    .and_then(|v| match v {
                        Value::Array(arr) => Some(
                            arr.iter()
                                .filter_map(|v| match v {
                                    Value::String(s) => Some(s.clone()),
                                    _ => None,
                                })
                                .collect(),
                        ),
                        _ => None,
                    })
                    .unwrap_or_default();

                let keywords = map
                    .get("keywords")
                    .and_then(|v| match v {
                        Value::Array(arr) => Some(
                            arr.iter()
                                .filter_map(|v| match v {
                                    Value::String(s) => Some(s.clone()),
                                    _ => None,
                                })
                                .collect(),
                        ),
                        _ => None,
                    })
                    .unwrap_or_default();

                Self {
                    title,
                    description,
                    children,
                    keywords,
                }
            }
            _ => Self::default_for("unknown"),
        }
    }
}

/// Index for topic listing and search.
#[derive(Debug, Clone, Default)]
pub struct DocsIndex {
    /// topic_name -> DocsManifest
    topics: BTreeMap<String, DocsManifest>,
}

impl DocsIndex {
    pub fn new() -> Self {
        Self {
            topics: BTreeMap::new(),
        }
    }

    /// Add a topic to the index.
    pub fn add_topic(&mut self, name: &str, manifest: Option<Value>) {
        let manifest = manifest
            .map(DocsManifest::from_value)
            .unwrap_or_else(|| DocsManifest::default_for(name));
        self.topics.insert(name.to_string(), manifest);
    }

    /// Remove a topic from the index.
    pub fn remove_topic(&mut self, name: &str) {
        self.topics.remove(name);
    }

    /// List all topic names.
    pub fn list_topics(&self) -> Value {
        let topics: Vec<Value> = self
            .topics
            .keys()
            .map(|k| Value::String(k.clone()))
            .collect();
        Value::Array(topics)
    }

    /// List topics with full metadata.
    pub fn list_topics_full(&self) -> Value {
        let topics: Vec<Value> = self
            .topics
            .iter()
            .map(|(name, manifest)| {
                let mut map = btree! {
                    "name".into() => Value::String(name.clone()),
                    "title".into() => Value::String(manifest.title.clone()),
                };
                if let Some(ref desc) = manifest.description {
                    map.insert("description".into(), Value::String(desc.clone()));
                }
                Value::Map(map)
            })
            .collect();
        Value::Array(topics)
    }

    /// Search across all topics.
    pub fn search(&self, query: &str) -> Value {
        let query_lower = query.to_lowercase();
        let matches: Vec<Value> = self
            .topics
            .iter()
            .filter(|(name, manifest)| {
                name.to_lowercase().contains(&query_lower)
                    || manifest.title.to_lowercase().contains(&query_lower)
                    || manifest
                        .description
                        .as_ref()
                        .is_some_and(|d| d.to_lowercase().contains(&query_lower))
                    || manifest
                        .keywords
                        .iter()
                        .any(|k| k.to_lowercase().contains(&query_lower))
            })
            .map(|(name, manifest)| {
                Value::Map(btree! {
                    "topic".into() => Value::String(name.clone()),
                    "title".into() => Value::String(manifest.title.clone()),
                    "path".into() => Value::String(format!("/ctx/help/{}", name)),
                })
            })
            .collect();

        Value::Map(btree! {
            "query".into() => Value::String(query.to_string()),
            "count".into() => Value::Integer(matches.len() as i64),
            "results".into() => Value::Array(matches),
        })
    }
}

/// Redirect information stored for introspection.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RedirectInfo {
    pub from: String,
    pub to: String,
    pub mode: RedirectMode,
}

/// Shared state for HelpStore, allowing updates after mounting.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct HelpStoreState {
    /// Index for search functionality
    pub index: DocsIndex,
    /// Cached redirect info for introspection
    pub redirects: BTreeMap<String, RedirectInfo>,
}

impl HelpStoreState {
    pub fn new() -> Self {
        Self {
            index: DocsIndex::new(),
            redirects: BTreeMap::new(),
        }
    }

    /// Called when a docs redirect is created.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a topic whose address would be one of the
    /// paths the help store serves itself (`meta`, `search`; see
    /// [`reserved_topic`]).
    pub fn index_docs(&mut self, topic: &str, manifest: Option<Value>) -> Result<(), Error> {
        reserved_topic(topic)?;
        self.index.add_topic(topic, manifest);
        Ok(())
    }

    /// Called when a docs redirect is removed.
    pub fn unindex_docs(&mut self, topic: &str) {
        self.index.remove_topic(topic);
        self.redirects.remove(topic);
    }

    /// Register a redirect for introspection.
    ///
    /// # Errors
    ///
    /// `InvalidArgument` for a reserved topic, as [`index_docs`](Self::index_docs).
    pub fn register_redirect(
        &mut self,
        topic: &str,
        from: &str,
        to: &str,
        mode: RedirectMode,
    ) -> Result<(), Error> {
        reserved_topic(topic)?;
        self.redirects.insert(
            topic.to_string(),
            RedirectInfo {
                from: from.to_string(),
                to: to.to_string(),
                mode,
            },
        );
        Ok(())
    }
}

/// Refuse a topic whose listed address, `PathComponent::encode(topic)`,
/// is a path the help store serves itself
/// ([`HELP_RESERVED`]:
/// `meta`, `search`). The mount store gives such names no help redirect.
pub fn reserved_topic(topic: &str) -> Result<(), Error> {
    let spelled = PathComponent::encode(topic);
    if HELP_RESERVED.contains(&spelled.as_str()) {
        return Err(Error::invalid_argument(format!(
            "'{topic}' is reserved in the help tree"
        )));
    }
    Ok(())
}

/// Handle to shared HelpStore state for external updates.
pub type HelpStoreHandle = Arc<RwLock<HelpStoreState>>;

/// A store that provides help documentation aggregation.
///
/// The HelpStore provides three services:
/// 1. Topic listing - Derived from indexed topics
/// 2. Metadata - Expose redirect mappings
/// 3. Search - Query across all indexed docs
///
/// Store-specific docs are accessed via redirects (handled by OverlayStore).
///
/// The internal state is wrapped in `Arc<RwLock<>>` so it can be updated
/// after mounting (e.g., when stores are dynamically mounted/unmounted).
pub struct HelpStore {
    state: HelpStoreHandle,
}

impl HelpStore {
    pub fn new() -> Self {
        Self {
            state: Arc::new(RwLock::new(HelpStoreState::new())),
        }
    }

    /// Create a HelpStore with shared state.
    ///
    /// Use this when you need to update the help index after mounting.
    pub fn with_shared_state(state: HelpStoreHandle) -> Self {
        Self { state }
    }

    /// Get a handle to the shared state for external updates.
    pub fn handle(&self) -> HelpStoreHandle {
        Arc::clone(&self.state)
    }

    /// The shared state. It is plain data that `StoreContext` rebuilds
    /// wholesale, so a poisoned lock still holds a usable index.
    fn state(&self) -> std::sync::RwLockReadGuard<'_, HelpStoreState> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `meta` maps each topic to its redirect info; `meta/{topic}[/field]`
    /// navigates it, with the topic spelled by [`PathComponent::encode`]
    /// (`meta/sys/to`; `ctx/sys` is `meta/{encode("ctx/sys")}`).
    fn read_meta(&self, path: &Path) -> Result<Option<Record>, Error> {
        let all = Self::list_all_redirects(&self.state());
        Ok(all.get(path).cloned().map(Record::parsed))
    }

    fn list_all_redirects(state: &HelpStoreState) -> Value {
        Value::Map(
            state
                .redirects
                .iter()
                .map(|(topic, info)| {
                    let info = Value::Map(btree! {
                        "topic".into() => Value::String(topic.clone()),
                        "from".into() => Value::String(info.from.clone()),
                        "to".into() => Value::String(info.to.clone()),
                        "mode".into() => Value::String(format!("{:?}", info.mode)),
                    });
                    (topic.clone(), info)
                })
                .collect(),
        )
    }

    /// `read /ctx/help`: each topic linked to its address,
    /// `{topic: {"path": encode(topic), "type": {"name": "help-topic"}}}`.
    /// Mounted, every topic's spelled address is a redirect to its docs
    /// (the mount store registers one at `ctx/help/{encode(name)}`), so the
    /// link always reaches the docs. Only an unmounted help store answers
    /// the address itself, with [`topic_summary`](Self::topic_summary).
    fn topic_links(state: &HelpStoreState) -> Value {
        Value::Map(
            state
                .index
                .topics
                .keys()
                .map(|topic| {
                    let link = Reference::with_type(
                        PathComponent::encode(topic).into_string(),
                        "help-topic",
                    );
                    (topic.clone(), link.to_value())
                })
                .collect(),
        )
    }

    /// What a topic's spelled address reads as when no redirect answers it:
    /// `{title, description?, path}`, with `path` the docs redirect.
    fn topic_summary(&self, path: &Path) -> Option<Value> {
        let state = self.state();
        let topic = PathComponent::key_of(&path[0])?;
        let manifest = state.index.topics.get(topic.as_ref())?;
        let mut summary = btree! {
            "title".into() => Value::String(manifest.title.clone()),
            "path".into() => Value::String(format!("/ctx/help/{topic}")),
        };
        if let Some(description) = &manifest.description {
            summary.insert("description".into(), Value::String(description.clone()));
        }
        Value::Map(summary).get(&path.slice(1, path.len())).cloned()
    }

    /// `search/{query}` is one component (a query that is not a valid
    /// component — `ctx/sys`, `two words` — is addressed by its
    /// [`PathComponent::encode`] spelling); anything after it navigates the
    /// result (`search/time/count`). Bare `search` reads as a usage string:
    /// a map there would list keys that read back as searches.
    fn read_search(&self, path: &Path) -> Result<Option<Record>, Error> {
        let Some(first) = path.iter().next() else {
            return Ok(Some(Record::parsed(Value::String(SEARCH_USAGE.into()))));
        };
        // Exactly one spelling per query: a `_N_` component that is no
        // query's encoding searches nothing.
        let Some(query) = PathComponent::key_of(first) else {
            return Ok(None);
        };
        let result = self.state().index.search(&query);
        Ok(result
            .get(&path.slice(1, path.len()))
            .cloned()
            .map(Record::parsed))
    }
}

impl Default for HelpStore {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader for HelpStore {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        if from.is_empty() {
            // GET /ctx/help -> every topic, linked
            return Ok(Some(Record::parsed(Self::topic_links(&self.state()))));
        }

        match &from[0] {
            "meta" => self.read_meta(&from.slice(1, from.len())),
            "search" => self.read_search(&from.slice(1, from.len())),
            // A topic's spelled address, when no redirect answered it.
            _ => Ok(self.topic_summary(from).map(Record::parsed)),
        }
    }
}

impl Writer for HelpStore {
    fn write(&mut self, _to: &Path, _data: Record) -> Result<Path, Error> {
        Err(Error::permission_denied("Help store is read-only"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::{path, NoCodec};

    fn read_help(help: &mut HelpStore, path: &str) -> Value {
        let result = help.read(&Path::parse(path).unwrap()).unwrap();
        result.unwrap().into_value(&NoCodec).unwrap()
    }

    #[test]
    fn test_help_root_empty() {
        let mut help = HelpStore::new();
        assert_eq!(read_help(&mut help, ""), Value::map());
    }

    #[test]
    fn test_help_root_with_topics() {
        let state = Arc::new(RwLock::new(HelpStoreState::new()));
        state.write().unwrap().index_docs("sys", None).unwrap();
        state.write().unwrap().index_docs("ctx/repl", None).unwrap();

        let mut help = HelpStore::with_shared_state(state);
        let Value::Map(topics) = read_help(&mut help, "") else {
            panic!("Expected map")
        };
        assert_eq!(topics.len(), 2);
        assert_eq!(
            topics.get("sys"),
            Some(&Reference::with_type("sys", "help-topic").to_value())
        );
        assert_eq!(
            topics.get("ctx/repl"),
            Some(
                &Reference::with_type(
                    PathComponent::encode("ctx/repl").into_string(),
                    "help-topic"
                )
                .to_value()
            )
        );
    }

    #[test]
    fn test_help_meta_empty() {
        let mut help = HelpStore::new();
        assert_eq!(read_help(&mut help, "meta"), Value::map());
    }

    #[test]
    fn test_help_meta_with_redirects() {
        let state = Arc::new(RwLock::new(HelpStoreState::new()));
        state
            .write()
            .unwrap()
            .register_redirect(
                "sys",
                "/ctx/help/sys",
                "/ctx/sys/docs",
                RedirectMode::ReadOnly,
            )
            .unwrap();

        let mut help = HelpStore::with_shared_state(state);
        let Value::Map(meta) = read_help(&mut help, "meta") else {
            panic!("Expected map")
        };
        assert_eq!(meta.len(), 1);
        let Some(Value::Map(info)) = meta.get("sys") else {
            panic!("Expected sys redirect")
        };
        assert_eq!(info.get("topic"), Some(&Value::String("sys".into())));
        assert_eq!(info.get("to"), Some(&Value::String("/ctx/sys/docs".into())));
    }

    #[test]
    fn test_help_meta_single() {
        let state = Arc::new(RwLock::new(HelpStoreState::new()));
        state
            .write()
            .unwrap()
            .register_redirect(
                "sys",
                "/ctx/help/sys",
                "/ctx/sys/docs",
                RedirectMode::ReadOnly,
            )
            .unwrap();

        let mut help = HelpStore::with_shared_state(state);
        let value = read_help(&mut help, "meta/sys");
        match value {
            Value::Map(map) => {
                assert_eq!(map.get("topic"), Some(&Value::String("sys".into())));
            }
            _ => panic!("Expected map"),
        }
    }

    #[test]
    fn test_help_meta_single_not_found() {
        let mut help = HelpStore::new();
        let result = help.read(&path!("meta/nonexistent")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_help_search_no_query() {
        let mut help = HelpStore::new();
        let value = read_help(&mut help, "search");
        assert_eq!(value, Value::String(SEARCH_USAGE.into()));
    }

    /// A help store with two topics (one spanning components) and their
    /// redirects registered, as `StoreContext` would set it up.
    fn populated() -> HelpStore {
        let state = Arc::new(RwLock::new(HelpStoreState::new()));
        {
            let mut guard = state.write().unwrap();
            for (topic, title) in [("ctx/sys", "System Primitives"), ("data", "Data")] {
                guard
                    .index_docs(
                        topic,
                        Some(Value::Map(btree! {
                            "title".into() => Value::String(title.into()),
                            "keywords".into() => Value::Array(vec![Value::String("time".into())]),
                        })),
                    )
                    .unwrap();
                guard
                    .register_redirect(
                        topic,
                        &format!("/ctx/help/{topic}"),
                        &format!("/{topic}/docs"),
                        RedirectMode::ReadOnly,
                    )
                    .unwrap();
            }
        }
        HelpStore::with_shared_state(state)
    }

    #[test]
    fn every_listed_key_reads_back() {
        use structfs_core_store::conformance::check_read_consistency;

        let mut help = populated();
        for root in ["", "meta", "search/time", "search"] {
            check_read_consistency(&mut help, &Path::parse(root).unwrap(), 6);
        }
        let ctx_sys = PathComponent::encode("ctx/sys");
        let spelled = |base: &str, rest: &str| {
            Path::parse(base)
                .unwrap()
                .child(ctx_sys.clone())
                .join(&Path::parse(rest).unwrap())
        };
        let read_at = |help: &mut HelpStore, at: &Path| {
            help.read(at)
                .unwrap()
                .and_then(|r| r.into_value(&NoCodec).ok())
        };
        assert_eq!(
            read_at(&mut help, &spelled("meta", "to")),
            Some(Value::String("/ctx/sys/docs".into()))
        );
        assert_eq!(
            read_help(&mut help, "meta/data/from"),
            Value::String("/ctx/help/data".into())
        );
        // Unmounted, a topic's address reads as its summary.
        assert_eq!(
            read_at(&mut help, &spelled("", "path")),
            Some(Value::String("/ctx/help/ctx/sys".into()))
        );
        assert_eq!(
            read_help(&mut help, "data/title"),
            Value::String("Data".into())
        );
        assert_eq!(read_help(&mut help, "search/time/count"), Value::Integer(2));
        assert_eq!(read_help(&mut help, "search/Data/count"), Value::Integer(1));
        // A query that is not a path component travels encoded.
        let encoded = PathComponent::encode("ctx/sys");
        let at = path!("search")
            .child(encoded)
            .join(&path!("results/0/topic"));
        assert_eq!(
            help.read(&at)
                .unwrap()
                .and_then(|r| r.into_value(&NoCodec).ok()),
            Some(Value::String("ctx/sys".into()))
        );
        // No index hacks, no multi-component aliases, and exactly one
        // spelling per query (`_N_plain` is not how `plain` is spelled).
        for absent in [
            "0",
            "meta/0",
            "meta/ctx",
            "meta/ctx/sys",
            "ctx/sys",
            "data/nope",
            "search/time/nope",
            "search/_N_time",
        ] {
            assert!(
                help.read(&Path::parse(absent).unwrap()).unwrap().is_none(),
                "{absent}"
            );
        }
    }

    #[test]
    fn reserved_topics_are_refused() {
        let mut state = HelpStoreState::new();
        for reserved in ["meta", "search"] {
            assert!(matches!(
                state.index_docs(reserved, None),
                Err(Error::InvalidArgument { .. })
            ));
            assert!(matches!(
                state.register_redirect(reserved, "/a", "/b", RedirectMode::ReadOnly),
                Err(Error::InvalidArgument { .. })
            ));
        }
        // A multi-component topic under a reserved name is addressed by its
        // spelling, which cannot collide.
        state.index_docs("meta/x", None).unwrap();
        assert!(state.index.topics.contains_key("meta/x"));
    }

    #[test]
    fn test_help_search_finds_topics() {
        let state = Arc::new(RwLock::new(HelpStoreState::new()));
        state
            .write()
            .unwrap()
            .index_docs(
                "sys",
                Some(Value::Map({
                    let mut m = BTreeMap::new();
                    m.insert("title".into(), Value::String("System Primitives".into()));
                    m.insert(
                        "keywords".into(),
                        Value::Array(vec![Value::String("time".into())]),
                    );
                    m
                })),
            )
            .unwrap();

        let mut help = HelpStore::with_shared_state(state);
        let value = read_help(&mut help, "search/time");
        match value {
            Value::Map(result) => {
                assert_eq!(result.get("query"), Some(&Value::String("time".into())));
                assert_eq!(result.get("count"), Some(&Value::Integer(1)));
                if let Some(Value::Array(results)) = result.get("results") {
                    assert_eq!(results.len(), 1);
                }
            }
            _ => panic!("Expected map"),
        }
    }

    #[test]
    fn test_help_search_no_results() {
        let state = Arc::new(RwLock::new(HelpStoreState::new()));
        state.write().unwrap().index_docs("sys", None).unwrap();

        let mut help = HelpStore::with_shared_state(state);
        let value = read_help(&mut help, "search/nonexistent");
        match value {
            Value::Map(result) => {
                assert_eq!(result.get("count"), Some(&Value::Integer(0)));
            }
            _ => panic!("Expected map"),
        }
    }

    #[test]
    fn test_help_unknown_topic_returns_none() {
        let mut help = HelpStore::new();
        let result = help.read(&path!("unknown")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_help_read_only() {
        let mut help = HelpStore::new();
        let result = help.write(&path!("test"), Record::parsed(Value::Null));
        assert!(result.is_err());
    }

    #[test]
    fn test_default_impl() {
        let _help: HelpStore = Default::default();
    }

    #[test]
    fn test_index_and_unindex() {
        let state = Arc::new(RwLock::new(HelpStoreState::new()));
        state.write().unwrap().index_docs("test", None).unwrap();
        state
            .write()
            .unwrap()
            .register_redirect(
                "test",
                "/ctx/help/test",
                "/test/docs",
                RedirectMode::ReadOnly,
            )
            .unwrap();

        let mut help = HelpStore::with_shared_state(Arc::clone(&state));

        // Should have topic and redirect
        let len = |value: Value| match value {
            Value::Map(map) => map.len(),
            other => panic!("Expected map, got {other:?}"),
        };
        assert_eq!(len(read_help(&mut help, "")), 1);
        assert_eq!(len(read_help(&mut help, "meta")), 1);

        // Unindex via shared state
        state.write().unwrap().unindex_docs("test");

        assert_eq!(len(read_help(&mut help, "")), 0);
        assert_eq!(len(read_help(&mut help, "meta")), 0);
    }

    #[test]
    fn test_docs_manifest_from_value() {
        let mut m = BTreeMap::new();
        m.insert("title".into(), Value::String("Test Title".into()));
        m.insert(
            "description".into(),
            Value::String("Test Description".into()),
        );
        m.insert(
            "children".into(),
            Value::Array(vec![Value::String("a".into()), Value::String("b".into())]),
        );
        m.insert(
            "keywords".into(),
            Value::Array(vec![Value::String("k1".into())]),
        );

        let manifest = DocsManifest::from_value(Value::Map(m));
        assert_eq!(manifest.title, "Test Title");
        assert_eq!(manifest.description, Some("Test Description".to_string()));
        assert_eq!(manifest.children, vec!["a", "b"]);
        assert_eq!(manifest.keywords, vec!["k1"]);
    }

    #[test]
    fn test_docs_manifest_default_for() {
        let manifest = DocsManifest::default_for("test");
        assert_eq!(manifest.title, "test");
        assert!(manifest.description.is_none());
        assert!(manifest.children.is_empty());
        assert!(manifest.keywords.is_empty());
    }

    #[test]
    fn test_docs_manifest_from_non_map() {
        let manifest = DocsManifest::from_value(Value::String("not a map".into()));
        assert_eq!(manifest.title, "unknown");
    }

    #[test]
    fn test_docs_index_list_topics_full() {
        let mut index = DocsIndex::new();
        index.add_topic(
            "test",
            Some(Value::Map({
                let mut m = BTreeMap::new();
                m.insert("title".into(), Value::String("Test Title".into()));
                m.insert("description".into(), Value::String("Test Desc".into()));
                m
            })),
        );

        let value = index.list_topics_full();
        match value {
            Value::Array(arr) => {
                assert_eq!(arr.len(), 1);
                if let Value::Map(map) = &arr[0] {
                    assert_eq!(map.get("name"), Some(&Value::String("test".into())));
                    assert_eq!(map.get("title"), Some(&Value::String("Test Title".into())));
                    assert_eq!(
                        map.get("description"),
                        Some(&Value::String("Test Desc".into()))
                    );
                }
            }
            _ => panic!("Expected array"),
        }
    }

    #[test]
    fn test_search_by_name() {
        let mut index = DocsIndex::new();
        index.add_topic("system", None);

        let result = index.search("sys");
        match result {
            Value::Map(m) => {
                assert_eq!(m.get("count"), Some(&Value::Integer(1)));
            }
            _ => panic!("Expected map"),
        }
    }

    #[test]
    fn test_search_by_title() {
        let mut index = DocsIndex::new();
        index.add_topic(
            "sys",
            Some(Value::Map({
                let mut m = BTreeMap::new();
                m.insert("title".into(), Value::String("System Primitives".into()));
                m
            })),
        );

        let result = index.search("primitives");
        match result {
            Value::Map(m) => {
                assert_eq!(m.get("count"), Some(&Value::Integer(1)));
            }
            _ => panic!("Expected map"),
        }
    }

    #[test]
    fn test_search_by_description() {
        let mut index = DocsIndex::new();
        index.add_topic(
            "sys",
            Some(Value::Map({
                let mut m = BTreeMap::new();
                m.insert(
                    "description".into(),
                    Value::String("OS primitives for time and env".into()),
                );
                m
            })),
        );

        let result = index.search("primitives");
        match result {
            Value::Map(m) => {
                assert_eq!(m.get("count"), Some(&Value::Integer(1)));
            }
            _ => panic!("Expected map"),
        }
    }

    #[test]
    fn test_search_case_insensitive() {
        let mut index = DocsIndex::new();
        index.add_topic(
            "SYS",
            Some(Value::Map({
                let mut m = BTreeMap::new();
                m.insert("title".into(), Value::String("SYSTEM".into()));
                m
            })),
        );

        let result = index.search("sys");
        match result {
            Value::Map(m) => {
                assert_eq!(m.get("count"), Some(&Value::Integer(1)));
            }
            _ => panic!("Expected map"),
        }
    }

    #[test]
    fn test_handle_returns_shared_state() {
        let help = HelpStore::new();
        let handle = help.handle();

        // Modify via handle
        handle.write().unwrap().index_docs("test", None).unwrap();

        // Should be visible through HelpStore
        let mut help = HelpStore::with_shared_state(handle);
        let value = read_help(&mut help, "");
        assert!(matches!(value, Value::Map(map) if map.contains_key("test")));
    }
}
