//! Tests for the background HTTP broker. Every request goes through
//! `MockExecutor`; nothing here touches the network.

use super::*;
use crate::executor::mock::MockExecutor;
use crate::types::{HttpRequest, HttpResponse, Method};
use structfs_core_store::{path, NoCodec, Reference, Value};
use structfs_serde_store::{from_value, to_value};

fn broker(executor: MockExecutor) -> BackgroundHttpBrokerStore<MockExecutor> {
    BackgroundHttpBrokerStore::with_executor(executor, Duration::from_secs(5)).unwrap()
}

fn queue(store: &mut BackgroundHttpBrokerStore<MockExecutor>, request: HttpRequest) -> Path {
    store
        .write(&path!(""), Record::parsed(to_value(&request).unwrap()))
        .unwrap()
}

fn value_of(record: Record) -> Value {
    record.into_value(&NoCodec).unwrap()
}

fn items(store: &mut BackgroundHttpBrokerStore<MockExecutor>, at: &Path) -> Vec<Value> {
    let Value::Map(map) = value_of(store.read(at).unwrap().unwrap()) else {
        panic!("expected a map");
    };
    let Some(Value::Array(items)) = map.get("items") else {
        panic!("expected an items array");
    };
    items.clone()
}

#[test]
fn paths_outside_the_store_surface_are_rejected() {
    let mut store = broker(MockExecutor::new());
    for bad in ["other/123", "invalid"] {
        let error = store.read(&Path::parse(bad).unwrap()).unwrap_err();
        assert!(matches!(error, Error::InvalidArgument { .. }), "{bad}");
        assert!(error.to_string().contains("Invalid path"), "{bad}");
    }
    let error = store.read(&path!("outstanding/abc")).unwrap_err();
    assert!(matches!(error, Error::InvalidArgument { .. }));
    assert!(error.to_string().contains("Invalid handle ID"));
}

#[test]
fn status_fields_read_back() {
    let mock = MockExecutor::new().with_response(
        "https://api.test/thing",
        MockExecutor::success_response(serde_json::json!({"ok": true})),
    );
    let mut store = broker(mock);
    let handle = queue(&mut store, HttpRequest::get("https://api.test/thing"));
    store.read(&handle.join(&path!("response/wait"))).unwrap();

    assert_eq!(
        value_of(store.read(&handle.join(&path!("state"))).unwrap().unwrap()),
        Value::String("complete".into())
    );
    // `error` is only present on a failed request.
    assert!(store.read(&handle.join(&path!("error"))).unwrap().is_none());
}

#[test]
fn queueing_starts_the_request_and_a_wait_collects_it() {
    let mock = MockExecutor::new().with_response(
        "https://api.test/thing",
        MockExecutor::success_response(serde_json::json!({"ok": true})),
    );
    let mut store = broker(mock);

    let handle = queue(&mut store, HttpRequest::get("https://api.test/thing"));
    assert_eq!(handle.to_string(), "outstanding/0");

    // The status snapshot is always readable.
    assert!(store.read(&handle).unwrap().is_some());

    let record = store
        .read(&handle.join(&path!("response/wait")))
        .unwrap()
        .unwrap();
    let response: HttpResponse = from_value(value_of(record)).unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, serde_json::json!({"ok": true}));
}

#[test]
fn unknown_handles_read_as_absent() {
    let mut store = broker(MockExecutor::new());
    assert!(store.read(&path!("outstanding/999")).unwrap().is_none());
}

#[test]
fn unknown_sub_paths_are_argument_errors() {
    let mut store = broker(MockExecutor::new());
    queue(&mut store, HttpRequest::get("https://api.test/thing"));

    let error = store.read(&path!("outstanding/0/unknown")).unwrap_err();
    assert!(error.to_string().contains("Unknown sub-path"));
}

#[test]
fn a_root_write_that_is_not_a_request_is_rejected() {
    let mut store = broker(MockExecutor::new());
    let result = store.write(
        &path!(""),
        Record::parsed(to_value(&"not a request").unwrap()),
    );
    // A parsed value of the wrong shape is a caller argument error, not a
    // codec failure.
    assert!(matches!(result, Err(Error::InvalidArgument { .. })));
}

#[test]
fn the_recorded_timeout_is_reported() {
    let store = broker(MockExecutor::new());
    assert_eq!(store.timeout(), Duration::from_secs(5));
}

#[test]
fn outstanding_lists_references() {
    let mut store = broker(MockExecutor::new());
    queue(&mut store, HttpRequest::get("/a"));
    queue(&mut store, HttpRequest::get("/b"));

    let listed = items(&mut store, &path!("outstanding"));
    assert_eq!(listed.len(), 2);
    for item in &listed {
        assert!(Reference::from_value(item).is_some());
    }
}

#[test]
fn the_queued_request_is_readable() {
    let mut store = broker(MockExecutor::new());
    let handle = queue(
        &mut store,
        HttpRequest::get("https://api.test/users").with_header("Authorization", "Bearer token123"),
    );

    let record = store
        .read(&handle.join(&path!("request")))
        .unwrap()
        .unwrap();
    let retrieved: HttpRequest = from_value(value_of(record)).unwrap();

    assert_eq!(retrieved.method, Method::GET);
    assert_eq!(retrieved.path, "https://api.test/users");
    assert_eq!(
        retrieved.headers.get("Authorization"),
        Some(&"Bearer token123".to_string())
    );
}

#[test]
fn writing_null_deletes_a_handle() {
    let mut store = broker(MockExecutor::new());
    let handle = queue(&mut store, HttpRequest::get("/test"));
    assert_eq!(items(&mut store, &path!("outstanding")).len(), 1);

    store.write(&handle, Record::parsed(Value::Null)).unwrap();

    assert!(items(&mut store, &path!("outstanding")).is_empty());
}

#[test]
fn a_queued_request_cannot_be_overwritten() {
    let mut store = broker(MockExecutor::new());
    let handle = queue(&mut store, HttpRequest::get("/original"));

    let error = store
        .write(
            &handle,
            Record::parsed(to_value(&HttpRequest::get("/replacement")).unwrap()),
        )
        .unwrap_err();
    assert!(matches!(error, Error::Conflict { .. }));
    assert!(error.to_string().contains("overwrite"));
}

#[test]
fn writes_outside_the_store_surface_are_argument_errors() {
    let mut store = broker(MockExecutor::new());
    let error = store
        .write(
            &path!("something/else"),
            Record::parsed(to_value(&HttpRequest::get("/test")).unwrap()),
        )
        .unwrap_err();
    assert!(error.to_string().contains("Invalid write path"));
}

// The docs, queue and meta surface is tested against both brokers in
// `broker_tests.rs`.

#[test]
fn writes_at_or_below_an_unknown_handle_are_not_found() {
    let mut store = broker(MockExecutor::new());
    let request = Record::parsed(to_value(&HttpRequest::get("/x")).unwrap());
    for target in ["outstanding/99", "outstanding/99/request"] {
        let error = store
            .write(&Path::parse(target).unwrap(), request.clone())
            .unwrap_err();
        assert!(
            matches!(error, Error::NotFound { .. }),
            "{target}: {error:?}"
        );
    }
    // Releasing an unknown handle stays an idempotent no-op.
    store
        .write(&path!("outstanding/99"), Record::parsed(Value::Null))
        .unwrap();

    // Below a *live* handle there is nothing writable.
    queue(&mut store, HttpRequest::get("/x"));
    let error = store
        .write(&path!("outstanding/0/request"), request)
        .unwrap_err();
    assert!(matches!(error, Error::InvalidArgument { .. }), "{error:?}");
}

/// Malformed, relative and non-http(s) URLs are rejected by the real
/// executor *before* any network I/O, as `InvalidArgument`.
#[test]
fn malformed_request_urls_are_invalid_arguments() {
    let mut store = BackgroundHttpBrokerStore::with_default_timeout().unwrap();
    for bad in ["not a url", "/x", "ftp://api.test/file"] {
        let handle = store
            .write(
                &path!(""),
                Record::parsed(to_value(&HttpRequest::get(bad)).unwrap()),
            )
            .unwrap();
        let error = store
            .read(&handle.join(&path!("response/wait")))
            .unwrap_err();
        assert!(
            matches!(error, Error::InvalidArgument { .. }),
            "{bad}: {error:?}"
        );
    }
}

#[test]
fn constructing_with_the_default_executor_works() {
    assert!(BackgroundHttpBrokerStore::with_default_timeout().is_ok());
    assert!(BackgroundHttpBrokerStore::new(Duration::from_secs(5)).is_ok());
}

#[test]
fn the_default_limits_are_explicit() {
    let store = broker(MockExecutor::new());
    assert_eq!(store.limits(), BrokerLimits::default());
    assert_eq!(store.limits().max_handles, 256);
    assert_eq!(store.limits().max_in_flight, 16);
}

#[test]
fn queuing_past_the_handle_limit_is_overloaded() {
    let mut store = BackgroundHttpBrokerStore::with_limits(
        MockExecutor::new(),
        Duration::from_secs(5),
        BrokerLimits::default().with_max_handles(2),
    )
    .unwrap();
    let first = queue(&mut store, HttpRequest::get("https://api.test/1"));
    queue(&mut store, HttpRequest::get("https://api.test/2"));

    let error = store
        .write(
            &path!(""),
            Record::parsed(to_value(&HttpRequest::get("https://api.test/3")).unwrap()),
        )
        .unwrap_err();
    assert!(matches!(error, Error::Overloaded { .. }), "{error:?}");

    store.write(&first, Record::parsed(Value::Null)).unwrap();
    queue(&mut store, HttpRequest::get("https://api.test/3"));
}

/// An executor whose calls block until the gate opens, recording how many
/// run at once.
#[derive(Clone, Default)]
struct GatedExecutor(std::sync::Arc<(std::sync::Mutex<Gated>, std::sync::Condvar)>);

#[derive(Default)]
struct Gated {
    open: bool,
    running: usize,
    peak: usize,
    calls: usize,
}

impl GatedExecutor {
    fn state(&self) -> std::sync::MutexGuard<'_, Gated> {
        self.0 .0.lock().unwrap()
    }

    fn open(&self) {
        self.state().open = true;
        self.0 .1.notify_all();
    }

    /// Wait until `n` calls are executing at once.
    fn wait_running(&self, n: usize) {
        let state = self.state();
        let (state, timeout) = self
            .0
             .1
            .wait_timeout_while(state, Duration::from_secs(10), |s| s.running < n)
            .unwrap();
        assert!(!timeout.timed_out(), "only {} running", state.running);
    }
}

impl BlockingHttpExecutor for GatedExecutor {
    fn execute(&self, _request: &HttpRequest) -> Result<HttpResponse, crate::Error> {
        let mut state = self.state();
        state.calls += 1;
        state.running += 1;
        state.peak = state.peak.max(state.running);
        self.0 .1.notify_all();
        let mut state = self.0 .1.wait_while(state, |s| !s.open).unwrap();
        state.running -= 1;
        Ok(HttpResponse::new(200))
    }
}

fn gated_broker(max_in_flight: usize) -> (BackgroundHttpBrokerStore<GatedExecutor>, GatedExecutor) {
    let executor = GatedExecutor::default();
    let store = BackgroundHttpBrokerStore::with_limits(
        executor.clone(),
        Duration::from_secs(5),
        BrokerLimits::default()
            .with_max_handles(1000)
            .with_max_in_flight(max_in_flight),
    )
    .unwrap();
    (store, executor)
}

fn queue_gated(store: &mut BackgroundHttpBrokerStore<GatedExecutor>) -> Path {
    let request = HttpRequest::get("https://api.test/slow");
    store
        .write(&path!(""), Record::parsed(to_value(&request).unwrap()))
        .unwrap()
}

#[test]
fn writing_and_releasing_in_a_loop_stays_within_the_execution_limit() {
    let (mut store, executor) = gated_broker(2);

    // Fill both execution slots with requests that block.
    queue_gated(&mut store);
    queue_gated(&mut store);
    executor.wait_running(2);

    // Every further request queues without a thread, and releasing it
    // means it never runs.
    for _ in 0..50 {
        let handle = queue_gated(&mut store);
        store.write(&handle, Record::parsed(Value::Null)).unwrap();
    }
    {
        let state = executor.state();
        assert_eq!(state.peak, 2);
        assert_eq!(state.calls, 2);
    }

    // Once the slots free up, a new request runs; the released ones never
    // did.
    executor.open();
    let handle = queue_gated(&mut store);
    let response = store
        .read(&handle.join(&path!("response/wait/status")))
        .unwrap()
        .unwrap();
    assert_eq!(value_of(response), to_value(&200u16).unwrap());
    let state = executor.state();
    assert_eq!(state.calls, 3);
    assert!(state.peak <= 2, "peak {}", state.peak);
}

#[test]
fn releasing_an_executing_request_returns_promptly() {
    let (mut store, executor) = gated_broker(1);
    let handle = queue_gated(&mut store);
    executor.wait_running(1);

    // Safety valve: if release waited for the blocked call, the gate opens
    // after a while and the elapsed-time check below fails instead of the
    // test hanging.
    let valve = executor.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(5));
        valve.open();
    });

    let started = std::time::Instant::now();
    store.write(&handle, Record::parsed(Value::Null)).unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "release waited {:?}",
        started.elapsed()
    );
    assert!(store.read(&handle).unwrap().is_none());

    // The abandoned call still holds its slot until it returns; then the
    // next request runs.
    executor.open();
    let next = queue_gated(&mut store);
    assert!(store
        .read(&next.join(&path!("response/wait")))
        .unwrap()
        .is_some());
}

#[test]
fn dropping_the_broker_does_not_wait_for_executing_requests() {
    let (mut store, executor) = gated_broker(1);
    queue_gated(&mut store);
    executor.wait_running(1);

    let started = std::time::Instant::now();
    drop(store);
    assert!(started.elapsed() < Duration::from_secs(2));
    // Let the abandoned call finish.
    executor.open();
}

/// An executor with a bug.
struct Panicking;

impl BlockingHttpExecutor for Panicking {
    fn execute(&self, _request: &HttpRequest) -> Result<HttpResponse, crate::Error> {
        panic!("executor bug");
    }
}

#[test]
fn a_panicking_executor_fails_the_request_instead_of_hanging_it() {
    let mut store =
        BackgroundHttpBrokerStore::with_executor(Panicking, Duration::from_secs(5)).unwrap();
    let handle = store
        .write(
            &path!(""),
            Record::parsed(to_value(&HttpRequest::get("https://api.test/x")).unwrap()),
        )
        .unwrap();

    let (done, waited) = std::sync::mpsc::channel();
    let wait_at = handle.join(&path!("response/wait"));
    std::thread::spawn(move || {
        let result = store.read(&wait_at).map(|_| ());
        let state = store
            .read(&handle.join(&path!("state")))
            .unwrap()
            .map(|r| r.into_value(&NoCodec).unwrap());
        let error = store
            .read(&handle.join(&path!("error")))
            .unwrap()
            .map(|r| r.into_value(&NoCodec).unwrap());
        done.send((result, state, error)).unwrap();
    });
    let (result, state, error) = waited
        .recv_timeout(Duration::from_secs(5))
        .expect("response/wait settles after a panic");
    assert!(result.is_err(), "{result:?}");
    assert_eq!(state, Some(Value::String("failed".into())));
    assert!(
        matches!(&error, Some(Value::String(message)) if message.contains("executor bug")),
        "{error:?}"
    );
}
