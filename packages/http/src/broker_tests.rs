//! Tests shared by the two HTTP brokers.
//!
//! [`crate::HttpBrokerStore`] and [`crate::BackgroundHttpBrokerStore`] serve
//! the same root, `docs`, `queue` and `meta` surface; one test body runs
//! against both. Every request goes through `MockExecutor`.

use std::time::Duration;

use structfs_core_store::conformance::{check_read_consistency_with, ReadConsistency};
use structfs_core_store::{path, NoCodec, Path, Reader, Record, Reference, Value, Writer};
use structfs_serde_store::to_value;

use crate::executor::mock::MockExecutor;
use crate::types::HttpRequest;
use crate::{BackgroundHttpBrokerStore, HttpBrokerStore};

/// A broker under test, and how its surface differs.
trait Broker: Reader + Writer {
    /// Whether the broker executes in the background (and so has `wait`).
    const BACKGROUND: bool;

    fn build(executor: MockExecutor) -> Self;

    /// Let the handle at `handle` settle without walking into it on the
    /// blocking broker (whose handle reads execute).
    fn settle(&mut self, handle: &Path);
}

impl Broker for HttpBrokerStore<MockExecutor> {
    const BACKGROUND: bool = false;

    fn build(executor: MockExecutor) -> Self {
        HttpBrokerStore::with_executor(executor)
    }

    fn settle(&mut self, _handle: &Path) {}
}

impl Broker for BackgroundHttpBrokerStore<MockExecutor> {
    const BACKGROUND: bool = true;

    fn build(executor: MockExecutor) -> Self {
        BackgroundHttpBrokerStore::with_executor(executor, Duration::from_secs(5)).unwrap()
    }

    fn settle(&mut self, handle: &Path) {
        self.read(&handle.join(&path!("response/wait")))
            .unwrap()
            .expect("a settled response");
    }
}

/// Run a shared test body against both brokers.
macro_rules! both_brokers {
    ($($name:ident),* $(,)?) => {
        mod blocking {
            $(#[test] fn $name() { super::$name::<crate::HttpBrokerStore<super::MockExecutor>>(); })*
        }
        mod background {
            $(#[test] fn $name() {
                super::$name::<crate::BackgroundHttpBrokerStore<super::MockExecutor>>();
            })*
        }
    };
}

both_brokers!(
    docs_describe_the_store,
    the_root_is_a_map_of_references,
    the_meta_root_lists_meta_operations,
    the_queue_action_descriptor_is_served,
    the_meta_listing_references_handle_meta,
    handle_meta_reports_state_and_navigation,
    the_delete_action_descriptor_targets_the_handle,
    meta_rejects_bad_ids_and_reads_unknown_paths_as_absent,
    listing_keys_read_back,
    the_surface_is_read_consistent,
);

const URL: &str = "https://api.test/thing";

fn queue<B: Broker>(store: &mut B, request: HttpRequest) -> Path {
    store
        .write(&path!(""), Record::parsed(to_value(&request).unwrap()))
        .unwrap()
}

fn read<B: Broker>(store: &mut B, at: &str) -> Value {
    store
        .read(&Path::parse(at).unwrap())
        .unwrap()
        .unwrap_or_else(|| panic!("{at} reads absent"))
        .into_value(&NoCodec)
        .unwrap()
}

fn map<B: Broker>(store: &mut B, at: &str) -> std::collections::BTreeMap<String, Value> {
    match read(store, at) {
        Value::Map(map) => map,
        other => panic!("{at}: expected a map, got {other:?}"),
    }
}

fn link(value: Option<&Value>) -> Reference {
    Reference::from_value(value.expect("present")).expect("a reference")
}

fn type_name(value: Option<&Value>) -> Option<Value> {
    match value {
        Some(Value::Map(info)) => info.get("name").cloned(),
        _ => None,
    }
}

fn docs_describe_the_store<B: Broker>() {
    let mut store = B::build(MockExecutor::new());
    let docs = map(&mut store, "docs");
    for key in ["title", "description", "paths", "example"] {
        assert!(docs.contains_key(key), "missing {key}");
    }
    // docs/... navigates the documentation instead of repeating it.
    assert_eq!(read(&mut store, "docs/title"), docs["title"]);
    assert!(store.read(&path!("docs/nope")).unwrap().is_none());
}

fn the_root_is_a_map_of_references<B: Broker>() {
    let mut store = B::build(MockExecutor::new());
    let root = map(&mut store, "");
    for key in ["outstanding", "queue", "meta", "docs"] {
        link(root.get(key));
    }
    // The queue action path reads as its schema, like `meta/queue`.
    assert_eq!(link(root.get("queue")).path, "meta/queue");
    assert_eq!(read(&mut store, "queue"), read(&mut store, "meta/queue"));
}

fn the_meta_root_lists_meta_operations<B: Broker>() {
    let mut store = B::build(MockExecutor::new());
    let meta = map(&mut store, "meta");
    assert_eq!(link(meta.get("queue")).path, "meta/queue");
    assert_eq!(link(meta.get("outstanding")).path, "meta/outstanding");
}

fn the_queue_action_descriptor_is_served<B: Broker>() {
    let mut store = B::build(MockExecutor::new());
    let action = map(&mut store, "meta/queue");
    assert_eq!(type_name(action.get("type")), Some(Value::from("action")));
    assert_eq!(action.get("method"), Some(&Value::from("write")));
    assert_eq!(link(action.get("target")).path, "");
    let Some(Value::Map(accepts)) = action.get("accepts") else {
        panic!("expected accepts map");
    };
    assert!(accepts.contains_key("method"));
    assert!(accepts.contains_key("path"));
    assert_eq!(read(&mut store, "meta/queue/method"), Value::from("write"));
}

fn the_meta_listing_references_handle_meta<B: Broker>() {
    let mut store = B::build(MockExecutor::new());
    queue(&mut store, HttpRequest::get("/test"));

    let Some(Value::Array(items)) = map(&mut store, "meta/outstanding").remove("items") else {
        panic!("expected an items array");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(link(items.first()).path, "meta/outstanding/0");
}

fn handle_meta_reports_state_and_navigation<B: Broker>() {
    let mut store = B::build(MockExecutor::new());
    let handle = queue(&mut store, HttpRequest::get(URL));
    // Settle the background request so the state holds still.
    store.settle(&handle);

    let meta = map(&mut store, "meta/outstanding/0");
    let Some(Value::Map(state)) = meta.get("state") else {
        panic!("expected a state map");
    };
    let status = if B::BACKGROUND { "complete" } else { "pending" };
    assert_eq!(state.get("status"), Some(&Value::from(status)));
    assert_eq!(state.get("url"), Some(&Value::from(URL)));

    // `request` is a data link — the queued request is always readable.
    assert_eq!(link(meta.get("request")).path, "outstanding/0/request");
    // `response`, `wait` and `delete` link to their descriptions, never to
    // data that may be absent or execute.
    assert_eq!(link(meta.get("delete")).path, "meta/outstanding/0/delete");
    assert_eq!(
        link(meta.get("response")).path,
        "meta/outstanding/0/response"
    );
    assert_eq!(meta.contains_key("wait"), B::BACKGROUND);
    if B::BACKGROUND {
        assert_eq!(link(meta.get("wait")).path, "meta/outstanding/0/wait");
        let wait = map(&mut store, "meta/outstanding/0/wait");
        assert_eq!(wait.get("readable"), Some(&Value::Bool(true)));
    }
    let response = map(&mut store, "meta/outstanding/0/response");
    assert_eq!(response.get("readable"), Some(&Value::Bool(true)));

    // Below the id, the full node's entries read back.
    assert_eq!(read(&mut store, "meta/outstanding/0/state"), meta["state"]);
    assert_eq!(
        read(&mut store, "meta/outstanding/0/state/url"),
        Value::from(URL)
    );
}

fn the_delete_action_descriptor_targets_the_handle<B: Broker>() {
    let mut store = B::build(MockExecutor::new());
    queue(&mut store, HttpRequest::get("/test"));

    let action = map(&mut store, "meta/outstanding/0/delete");
    assert_eq!(type_name(action.get("type")), Some(Value::from("action")));
    assert_eq!(link(action.get("target")).path, "outstanding/0");
    assert_eq!(action.get("accepts"), Some(&Value::from("null")));
}

fn meta_rejects_bad_ids_and_reads_unknown_paths_as_absent<B: Broker>() {
    let mut store = B::build(MockExecutor::new());
    queue(&mut store, HttpRequest::get("/test"));

    for missing in [
        "meta/unknown",
        "meta/queue/x",
        "meta/outstanding/0/bogus",
        "meta/outstanding/999",
        "meta/outstanding/999/delete",
    ] {
        assert!(
            store
                .read(&Path::parse(missing).unwrap())
                .unwrap()
                .is_none(),
            "{missing}"
        );
    }

    // `00` is not a second spelling of handle 0: ids have one address.
    for bad in [
        "meta/outstanding/abc",
        "outstanding/abc",
        "meta/outstanding/00",
        "outstanding/00",
        "outstanding/00/request",
    ] {
        let error = store.read(&Path::parse(bad).unwrap()).unwrap_err();
        assert!(
            matches!(error, structfs_core_store::Error::InvalidArgument { .. }),
            "{bad}"
        );
        assert!(error.to_string().contains("Invalid handle ID"), "{bad}");
    }
    let error = store
        .write(&path!("outstanding/00"), Record::parsed(Value::Null))
        .unwrap_err();
    assert!(
        matches!(error, structfs_core_store::Error::InvalidArgument { .. }),
        "{error:?}"
    );
    // Handle 0 survived the malformed delete.
    assert!(store.read(&path!("meta/outstanding/0")).unwrap().is_some());
}

fn listing_keys_read_back<B: Broker>() {
    let mut store = B::build(MockExecutor::new());
    queue(&mut store, HttpRequest::get("/test"));

    for (listing, target) in [
        ("outstanding", "outstanding/0"),
        ("meta/outstanding", "meta/outstanding/0"),
    ] {
        let Some(Value::Array(items)) = map(&mut store, listing).remove("items") else {
            panic!("{listing}: expected an items array");
        };
        assert_eq!(
            read(&mut store, &format!("{listing}/items")),
            Value::Array(items)
        );
        assert_eq!(
            read(&mut store, &format!("{listing}/items/0/path")),
            Value::from(target)
        );
    }
}

fn the_surface_is_read_consistent<B: Broker>() {
    let executor = MockExecutor::new().with_response(
        URL,
        MockExecutor::success_response(serde_json::json!({"ok": true, "list": [1, 2]})),
    );
    let mut store = B::build(executor.clone());
    let handle = queue(
        &mut store,
        HttpRequest::get(URL).with_header("Accept", "json"),
    );
    store.settle(&handle);

    // The walks reach every handle (through `outstanding/items/0` and the
    // handle root); the blocking broker executes on its first handle read
    // and serves the cached response afterwards.
    for root in ["", "meta", "docs", "meta/outstanding/0", "queue"] {
        check_read_consistency_with(
            &mut store,
            &Path::parse(root).unwrap(),
            &ReadConsistency::new(8),
        );
    }
    check_read_consistency_with(&mut store, &handle, &ReadConsistency::new(8));
    // However many reads the walks made, the request went out once.
    assert_eq!(executor.recorded_requests().len(), 1);
}

/// A failed background handle is walkable too: its status carries the
/// error and no `response` link, so nothing dangles.
#[test]
fn a_failed_background_handle_is_read_consistent() {
    let executor = MockExecutor::new().fail_with("Connection refused");
    let mut store = <BackgroundHttpBrokerStore<MockExecutor> as Broker>::build(executor.clone());
    let handle = queue(&mut store, HttpRequest::get(URL));
    assert!(store.read(&handle.join(&path!("response/wait"))).is_err());

    assert_eq!(
        read(&mut store, "outstanding/0/state"),
        Value::from("failed")
    );
    for root in ["", "meta/outstanding/0"] {
        check_read_consistency_with(
            &mut store,
            &Path::parse(root).unwrap(),
            &ReadConsistency::new(8),
        );
    }
    check_read_consistency_with(&mut store, &handle, &ReadConsistency::new(8));
    assert_eq!(executor.recorded_requests().len(), 1);
}
