//! The background HTTP broker's handle protocol, on
//! `structfs_service::handles`.
//!
//! [`crate::BackgroundHttpBrokerStore`] is a thin sync facade (in
//! `background_broker.rs`) over a [`HandleStore`] running this protocol. The
//! scaffolding — id minting, `outstanding/{id}` routing, the no-overwrite
//! rule, Null-write release with cancellation, listing — comes from the
//! handle store; this module only defines what an HTTP request handle *is*:
//! queued request, status, response, and a parked `response/wait` read that
//! cancels on release instead of sleep-polling.
//!
//! Requests run through the same [`BlockingHttpExecutor`] seam the other
//! stores use, on a runtime's blocking pool, at most `max_in_flight` at
//! once: a queued request waits for a permit as a parked task, not a
//! thread. Releasing a handle closes it: a request still waiting for a
//! permit never runs, and one already executing is abandoned (its blocking
//! call cannot be interrupted, so it finishes — bounded by the executor's
//! timeout — and its result is discarded). Release never waits for it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use structfs_core_store::{DetachedFuture, Error, Path, Record, Value};
use structfs_serde_store::{from_value, to_value};
use structfs_service::handles::{CancelToken, Gate, HandleCx, HandleProtocol, Opened};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use crate::broker_common::CachedFailure;
use crate::executor::BlockingHttpExecutor;
use crate::handle::RequestStatus;
use crate::types::{HttpRequest, HttpResponse};

struct HandleState {
    status: RequestStatus,
    response: Option<HttpResponse>,
    failure: Option<CachedFailure>,
}

struct Shared {
    state: Mutex<HandleState>,
    gate: Gate,
    /// Set by `close`: the request must not start, and a result arriving
    /// later is discarded.
    abandoned: AtomicBool,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, HandleState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_abandoned(&self) -> bool {
        self.abandoned.load(Ordering::SeqCst)
    }

    /// Record the executor's outcome and wake parked waits.
    fn settle(&self, id: u64, result: Result<HttpResponse, crate::Error>) {
        if self.is_abandoned() {
            return;
        }
        {
            let mut state = self.lock();
            match result {
                Ok(response) => {
                    state.status = RequestStatus::complete(id.to_string());
                    state.response = Some(response);
                }
                Err(error) => {
                    let failure = CachedFailure::new(error);
                    state.status = RequestStatus::failed(id.to_string(), failure.message().into());
                    state.failure = Some(failure);
                }
            }
        }
        self.gate.notify();
    }
}

/// Per-request handle state.
pub(crate) struct HttpHandle {
    request: HttpRequest,
    shared: Arc<Shared>,
    cancel: CancelToken,
    /// The task that waits for a permit and hands the request to the
    /// blocking pool; aborted on close.
    task: Mutex<Option<JoinHandle<()>>>,
}

impl HttpHandle {
    /// The queued request.
    pub(crate) fn request(&self) -> &HttpRequest {
        &self.request
    }

    /// A snapshot of the request status.
    pub(crate) fn status(&self) -> RequestStatus {
        self.shared.lock().status.clone()
    }

    /// Whether the request finished (successfully or not).
    pub(crate) fn is_settled(&self) -> bool {
        let state = self.shared.lock();
        state.response.is_some() || state.failure.is_some()
    }
}

/// A bounded pool for blocking executor calls: a runtime's blocking pool,
/// entered only with one of `permits`.
pub(crate) struct Pool<E> {
    executor: Arc<E>,
    runtime: tokio::runtime::Handle,
    permits: Arc<Semaphore>,
}

// Not derived: that would demand `E: Clone`.
impl<E> Clone for Pool<E> {
    fn clone(&self) -> Self {
        Self {
            executor: self.executor.clone(),
            runtime: self.runtime.clone(),
            permits: self.permits.clone(),
        }
    }
}

impl<E> Pool<E> {
    /// Run at most `max_in_flight` (at least 1) requests at once on
    /// `runtime`'s blocking pool.
    pub(crate) fn new(executor: E, runtime: tokio::runtime::Handle, max_in_flight: usize) -> Self {
        Self {
            executor: Arc::new(executor),
            runtime,
            permits: Arc::new(Semaphore::new(max_in_flight.max(1))),
        }
    }
}

/// How the protocol executes requests.
pub(crate) enum Execution<E> {
    /// Run requests on a bounded pool.
    Pooled(Pool<E>),
    /// Never execute — handles stay pending forever. Test-only: makes
    /// parked-read cancellation deterministic.
    #[cfg(test)]
    Never,
}

/// The handle protocol for the background HTTP broker.
pub(crate) struct HttpBrokerProtocol<E: BlockingHttpExecutor + 'static> {
    pub(crate) execution: Execution<E>,
}

impl<E: BlockingHttpExecutor + 'static> HandleProtocol for HttpBrokerProtocol<E> {
    type Handle = HttpHandle;

    fn open(&self, cx: HandleCx, request_value: Value) -> DetachedFuture<Opened<Self::Handle>> {
        let pool = match &self.execution {
            Execution::Pooled(pool) => Some(pool.clone()),
            #[cfg(test)]
            Execution::Never => None,
        };
        // Parsing and starting the request happen when the store polls the open.
        Box::pin(async move { Self::start(pool, cx, request_value).map(Opened::Handle) })
    }

    /// Abandon the request: one still waiting for a permit never runs, and
    /// the result of one already executing is discarded. Does not block.
    fn close(&self, handle: Arc<Self::Handle>) {
        handle.shared.abandoned.store(true, Ordering::SeqCst);
        let task = handle.task.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(task) = task {
            task.abort();
        }
    }

    fn read(&self, handle: Arc<Self::Handle>, sub: Path) -> DetachedFuture<Option<Record>> {
        read_handle(handle, sub)
    }

    fn handle_type(&self) -> &str {
        crate::broker_common::REQUEST_HANDLE
    }

    fn write(&self, _handle: Arc<Self::Handle>, sub: Path, _data: Record) -> DetachedFuture<Path> {
        Box::pin(async move {
            Err(Error::invalid_argument(format!(
                "Invalid write path 'outstanding/{{id}}/{}'. Write to root to queue a \
                 request, or write null to outstanding/{{id}} to delete.",
                sub
            )))
        })
    }
}

impl<E: BlockingHttpExecutor + 'static> HttpBrokerProtocol<E> {
    /// Queue `request_value` and start executing it on `pool` (never, if
    /// there is none).
    fn start(
        pool: Option<Pool<E>>,
        cx: HandleCx,
        request_value: Value,
    ) -> Result<HttpHandle, Error> {
        let request: HttpRequest = from_value(request_value)
            .map_err(|e| Error::invalid_argument(format!("Data must be an HttpRequest: {e}")))?;

        let shared = Arc::new(Shared {
            state: Mutex::new(HandleState {
                status: RequestStatus::pending(cx.id.to_string()),
                response: None,
                failure: None,
            }),
            gate: Gate::new(),
            abandoned: AtomicBool::new(false),
        });

        // Take the budget slot before sending anything: a handle the store
        // refuses (over its handle limit) must not start a request.
        cx.admit(0)?;

        let task = pool.map(|pool| {
            let worker = shared.clone();
            let request = request.clone();
            let id = cx.id;
            let Pool {
                executor,
                runtime,
                permits,
            } = pool;
            runtime.spawn(async move {
                // Waiting here costs a parked task, not a thread; `close`
                // aborts it.
                let Ok(permit) = permits.acquire_owned().await else {
                    return;
                };
                // The permit travels with the blocking call, so the bound
                // holds even for a call whose handle was released mid-flight.
                drop(tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    if worker.is_abandoned() {
                        return;
                    }
                    // A panicking executor must still settle the handle,
                    // or `response/wait` would park forever.
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        executor.execute(&request)
                    }))
                    .unwrap_or_else(|panic| {
                        let what = panic
                            .downcast_ref::<String>()
                            .map(String::as_str)
                            .or_else(|| panic.downcast_ref::<&str>().copied())
                            .unwrap_or("no message");
                        Err(crate::Error::Other {
                            message: format!("HTTP executor panicked: {what}"),
                        })
                    });
                    worker.settle(id, result);
                }));
            })
        });

        Ok(HttpHandle {
            request,
            shared,
            cancel: cx.cancel,
            task: Mutex::new(task),
        })
    }
}

/// Serve a read below a request handle.
fn read_handle(handle: Arc<HttpHandle>, sub: Path) -> DetachedFuture<Option<Record>> {
    Box::pin(async move {
        // outstanding/{id}/request[/...]
        if !sub.is_empty() && &sub[0] == "request" {
            let value = to_value(handle.request())
                .map_err(|e| Error::encode(structfs_core_store::Format::JSON, e.to_string()))?;
            return Ok(value
                .get(&sub.slice(1, sub.len()))
                .cloned()
                .map(Record::parsed));
        }

        // outstanding/{id}[/state|/error] — the status snapshot, navigable
        // so every key it lists reads back (its `request`/`response` links
        // resolve through the branches around this one).
        if sub.is_empty() || &sub[0] != "response" {
            let value = to_value(&handle.status())
                .map_err(|e| Error::encode(structfs_core_store::Format::JSON, e.to_string()))?;
            // `error` is a status field even while absent (not failed).
            if sub.is_empty() || matches!(&sub[0], "state" | "error") {
                return Ok(value.get(&sub).cloned().map(Record::parsed));
            }
            return Err(Error::invalid_argument(format!(
                "Unknown sub-path '{}'. Use 'request', 'response', 'response/wait', or a status field.",
                &sub[0]
            )));
        }

        // outstanding/{id}/response/wait[/...] — parked read: no
        // sleep-polling, and release cancels it (the read fails, the
        // caller unwinds).
        let nav_start = if sub.len() > 1 && &sub[1] == "wait" {
            handle
                .shared
                .gate
                .wait_until_cancellable(&handle.cancel, || handle.is_settled().then_some(()))
                .await
                .map_err(|c| c.into_error("handle released while waiting"))?;
            2
        } else {
            1
        };

        let state = handle.shared.lock();
        if let Some(ref response) = state.response {
            let value = to_value(response)
                .map_err(|e| Error::encode(structfs_core_store::Format::JSON, e.to_string()))?;
            drop(state);
            return Ok(value
                .get(&sub.slice(nav_start, sub.len()))
                .cloned()
                .map(Record::parsed));
        }
        if let Some(ref failure) = state.failure {
            return Err(failure.to_error());
        }
        // Non-blocking read of a pending response.
        Ok(None)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::mock::MockExecutor;
    use std::time::Duration;
    use structfs_core_store::{path, DetachedReader, DetachedWriter};
    use structfs_service::handles::HandleStore;

    fn pending_store() -> HandleStore<HttpBrokerProtocol<MockExecutor>> {
        HandleStore::new(HttpBrokerProtocol {
            execution: Execution::Never,
        })
    }

    fn executing_store(executor: MockExecutor) -> HandleStore<HttpBrokerProtocol<MockExecutor>> {
        HandleStore::new(HttpBrokerProtocol {
            execution: Execution::Pooled(Pool::new(executor, tokio::runtime::Handle::current(), 2)),
        })
    }

    fn request_value() -> Value {
        to_value(&HttpRequest::get("https://api.test/thing")).unwrap()
    }

    #[tokio::test]
    async fn broker_protocol_passes_handle_conformance() {
        let mut store = pending_store();
        structfs_service::handles::conformance::check_handle_conventions(
            &mut store,
            request_value(),
        )
        .await;
    }

    #[tokio::test]
    async fn parked_wait_is_cancelled_by_release() {
        let mut store = pending_store();
        let handle = store
            .write_detached(&path!(""), Record::parsed(request_value()))
            .await
            .unwrap();

        // Park a response/wait on the never-completing request.
        let mut reader = store.clone();
        let wait_path = handle.join(&path!("response/wait"));
        let parked = tokio::spawn(async move { reader.read_detached(&wait_path).await });
        tokio::task::yield_now().await;

        // Release the handle: the parked read fails with Cancelled
        // instead of sleep-polling a deleted entry forever.
        store
            .write_detached(&handle, Record::parsed(Value::Null))
            .await
            .unwrap();
        let err = tokio::time::timeout(Duration::from_secs(5), parked)
            .await
            .expect("parked wait never resolved")
            .unwrap()
            .unwrap_err();
        assert!(err.is_cancelled());
    }

    #[tokio::test]
    async fn pending_response_reads_absent_without_blocking() {
        let mut store = pending_store();
        let handle = store
            .write_detached(&path!(""), Record::parsed(request_value()))
            .await
            .unwrap();

        let response = store
            .read_detached(&handle.join(&path!("response")))
            .await
            .unwrap();
        assert!(response.is_none());

        // Status is pending.
        let status = store.read_detached(&handle).await.unwrap().unwrap();
        let status: RequestStatus = from_value(status.as_value().unwrap().clone()).unwrap();
        assert!(!status.is_failed());
    }

    #[tokio::test]
    async fn executed_requests_go_through_the_executor_seam() {
        let executor = MockExecutor::new().with_response(
            "https://api.test/thing",
            MockExecutor::success_response(serde_json::json!({"ok": true})),
        );
        let mut store = executing_store(executor.clone());
        let handle = store
            .write_detached(&path!(""), Record::parsed(request_value()))
            .await
            .unwrap();

        let record = store
            .read_detached(&handle.join(&path!("response/wait")))
            .await
            .unwrap()
            .unwrap();
        let response: HttpResponse = from_value(record.as_value().unwrap().clone()).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, serde_json::json!({"ok": true}));

        assert_eq!(executor.recorded_requests().len(), 1);
    }

    #[tokio::test]
    async fn executor_failures_surface_as_typed_errors() {
        let mut store = executing_store(MockExecutor::new().fail_with("Connection refused"));
        let handle = store
            .write_detached(&path!(""), Record::parsed(request_value()))
            .await
            .unwrap();

        let error = store
            .read_detached(&handle.join(&path!("response/wait")))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Connection refused"), "{error}");

        // The status snapshot reports the same failure.
        let record = store.read_detached(&handle).await.unwrap().unwrap();
        let status: RequestStatus = from_value(record.as_value().unwrap().clone()).unwrap();
        assert!(status.is_failed());
        assert!(status.error.unwrap().contains("Connection refused"));
    }

    #[tokio::test]
    async fn missing_response_fields_read_as_absent() {
        let executor = MockExecutor::new().with_response(
            "https://api.test/thing",
            MockExecutor::success_response(serde_json::json!({"a": 1})),
        );
        let mut store = executing_store(executor);
        let handle = store
            .write_detached(&path!(""), Record::parsed(request_value()))
            .await
            .unwrap();

        store
            .read_detached(&handle.join(&path!("response/wait")))
            .await
            .unwrap();
        let missing = store
            .read_detached(&handle.join(&path!("response/body/nope")))
            .await
            .unwrap();
        assert!(missing.is_none());
    }
}
