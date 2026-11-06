//! The background HTTP broker: write queues a request that starts at once.

use std::time::Duration;

use structfs_core_store::{
    DetachedReader, DetachedWriter, Error, Path, PathComponent, Reader, Record, Writer,
};
use structfs_service::handles::{HandleConfig, HandleStore};

use crate::broker_common::{
    read_surface, BrokerKind, BrokerLimits, HandleMeta, RequestId, OUTSTANDING_PREFIX,
};
use crate::executor::{BlockingHttpExecutor, BlockingReqwestExecutor};
use crate::handle_broker::{Execution, HttpBrokerProtocol, Pool};

/// HTTP broker whose requests execute on background threads.
///
/// A **synchronous** facade over a [`HandleStore`] running
/// `HttpBrokerProtocol`: the `outstanding/{id}` scaffolding — id minting,
/// the no-overwrite rule, Null-write release with cancellation, listing —
/// comes from `structfs_service::handles`. Requests execute on background threads;
/// `response/wait` is a parked read (no sleep-polling) that deleting the
/// handle cancels.
///
/// The name says *background*, not *async*, because the store itself is
/// synchronous: it implements [`Reader`]/[`Writer`], not the async traits.
/// The async counterpart is `streaming::AsyncHttpExecutor` (the
/// `streaming` feature).
///
/// ## Path Structure
///
/// | Path | Operation | Result |
/// |------|-----------|--------|
/// | `write /` | Queue request | Returns `outstanding/{id}` |
/// | `read /outstanding` | List handles | Returns `{items: [references]}` |
/// | `read /outstanding/{id}` | Check status | Returns `RequestStatus` |
/// | `read /outstanding/{id}/request` | View queued request | Returns original request |
/// | `read /outstanding/{id}/response` | Get response (non-blocking) | Returns response, or absent if pending |
/// | `read /outstanding/{id}/response/wait` | Get response (blocking) | Blocks until response ready |
/// | `write /outstanding/{id} null` | Delete handle | Removes handle |
///
/// # Runtime constraints
///
/// This store **owns a small Tokio runtime** and drives the detached handle
/// store on it with `block_on`. It must therefore not be called from inside
/// another Tokio runtime — call it from ordinary or blocking threads, which
/// is where sync stores run. The default executor additionally builds a
/// blocking reqwest client, which panics if *constructed* inside a runtime.
///
/// # Limits
///
/// [`BrokerLimits`] bounds the broker explicitly (see
/// [`BackgroundHttpBrokerStore::with_limits`]): at most `max_handles` live
/// handles (256 by default; queuing another is `Overloaded`), and at most
/// `max_in_flight` requests executing at once (16 by default) on the owned
/// runtime's blocking pool — further requests wait for a slot without a
/// thread. Releasing a handle abandons its request: one still waiting never
/// runs, and one already executing finishes in the background (bounded by
/// the executor's timeout) with its result discarded; the release itself
/// returns at once. Dropping the broker likewise does not wait for
/// executing requests.
///
/// # Examples
///
/// ```no_run
/// use structfs_core_store::{path, Reader, Record, Writer};
/// use structfs_http::{BackgroundHttpBrokerStore, HttpRequest};
/// use structfs_serde_store::to_value;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let mut broker = BackgroundHttpBrokerStore::with_default_timeout()?;
///
/// // Queuing starts the request immediately.
/// let request = HttpRequest::get("https://example.com");
/// let handle = broker.write(&path!(""), Record::parsed(to_value(&request)?))?;
///
/// // Poll the status, or park until the response is ready.
/// let status = broker.read(&handle)?;
/// let response = broker.read(&handle.join(&path!("response/wait")))?;
/// # Ok(())
/// # }
/// ```
pub struct BackgroundHttpBrokerStore<E: BlockingHttpExecutor + 'static = BlockingReqwestExecutor> {
    /// Always `Some` until `drop`, which shuts it down without waiting for
    /// abandoned blocking calls.
    runtime: Option<tokio::runtime::Runtime>,
    store: HandleStore<HttpBrokerProtocol<E>>,
    timeout: Duration,
    limits: BrokerLimits,
}

impl BackgroundHttpBrokerStore<BlockingReqwestExecutor> {
    /// Create a new background HTTP broker with the given request timeout.
    ///
    /// # Panics
    ///
    /// Panics if called from within a Tokio runtime; see the type docs.
    pub fn new(timeout: Duration) -> Result<Self, crate::Error> {
        Self::with_executor(BlockingReqwestExecutor::new(timeout)?, timeout)
    }

    /// Create with default timeout of 30 seconds.
    ///
    /// # Panics
    ///
    /// Panics if called from within a Tokio runtime; see the type docs.
    pub fn with_default_timeout() -> Result<Self, crate::Error> {
        Self::new(Duration::from_secs(30))
    }
}

impl<E: BlockingHttpExecutor + 'static> BackgroundHttpBrokerStore<E> {
    /// Create a background broker over a custom executor.
    ///
    /// `timeout` is recorded for [`BackgroundHttpBrokerStore::timeout`];
    /// enforcing it is the executor's job.
    pub fn with_executor(executor: E, timeout: Duration) -> Result<Self, crate::Error> {
        Self::with_limits(executor, timeout, BrokerLimits::default())
    }

    /// Create a background broker over a custom executor with explicit
    /// limits; see the type docs.
    pub fn with_limits(
        executor: E,
        timeout: Duration,
        limits: BrokerLimits,
    ) -> Result<Self, crate::Error> {
        let max_in_flight = limits.max_in_flight.max(1);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(max_in_flight)
            .enable_all()
            .build()
            .map_err(|e| crate::Error::Runtime {
                message: e.to_string(),
            })?;
        let protocol = HttpBrokerProtocol {
            execution: Execution::Pooled(Pool::new(
                executor,
                runtime.handle().clone(),
                max_in_flight,
            )),
        };
        let config = HandleConfig::default()
            .with_handles(limits.max_handles)
            .with_max_handles(limits.max_handles);
        Ok(Self {
            runtime: Some(runtime),
            store: HandleStore::with_config(protocol, config),
            timeout,
            limits,
        })
    }

    /// The per-request timeout this broker was created with.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    /// The limits this broker enforces.
    pub fn limits(&self) -> BrokerLimits {
        self.limits
    }

    /// Drive a detached-store operation to completion on the owned runtime.
    fn block_on<T>(&self, fut: impl std::future::Future<Output = T>) -> T {
        self.runtime
            .as_ref()
            .expect("the runtime lives until drop")
            .block_on(fut)
    }

    fn handle_meta(&self, id: RequestId) -> Option<HandleMeta> {
        let handle = self.store.get_handle(id)?;
        let status = handle.status();
        Some(HandleMeta {
            status: if status.is_complete() {
                "complete"
            } else if status.is_failed() {
                "failed"
            } else {
                "pending"
            },
            method: format!("{:?}", handle.request().method),
            url: handle.request().path.clone(),
        })
    }

    /// Whether a path addresses a handle: `outstanding/{numeric id}/...`.
    fn is_handle_path(path: &Path) -> bool {
        path.len() >= 2
            && &path[0] == OUTSTANDING_PREFIX
            && PathComponent::id_of(&path[1]).is_some()
    }
}

impl<E: BlockingHttpExecutor + 'static> Reader for BackgroundHttpBrokerStore<E> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        // Everything but a handle's own paths: root, docs, queue, meta and
        // the outstanding listing.
        let ids = self.store.handle_ids();
        if let Some(result) = read_surface(BrokerKind::Background, from, &ids, |id| {
            self.handle_meta(id)
        }) {
            return result;
        }

        // Handle paths delegate to the handle store. Released or unknown
        // handles read as absent (the handle-protocol rule), and
        // response/wait parks on a gate instead of sleep-polling.
        let mut store = self.store.clone();
        self.block_on(store.read_detached(from))
    }
}

impl<E: BlockingHttpExecutor + 'static> Writer for BackgroundHttpBrokerStore<E> {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        // Queue (root write), delete (Null to outstanding/{id}), the
        // no-overwrite conflict rule and NotFound for unknown handles are all
        // handle-store scaffolding, matching the sync broker.
        if to.is_empty() || Self::is_handle_path(to) {
            let mut store = self.store.clone();
            return self.block_on(store.write_detached(to, data));
        }

        Err(Error::invalid_argument(format!(
            "Invalid write path '{}'. Write to root to queue a request, or write null to outstanding/{{id}} to delete.",
            to
        )))
    }
}

impl<E: BlockingHttpExecutor + 'static> Drop for BackgroundHttpBrokerStore<E> {
    fn drop(&mut self) {
        // Dropping a runtime waits for its running blocking calls; an
        // abandoned request may take up to the executor's timeout, and the
        // broker must not hold its owner hostage to it.
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(test)]
#[path = "background_broker_tests.rs"]
mod tests;
