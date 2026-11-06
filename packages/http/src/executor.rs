//! The blocking HTTP execution seam.
//!
//! Every blocking store in this crate — [`crate::HttpBrokerStore`],
//! [`crate::BackgroundHttpBrokerStore`], [`crate::HttpClientStore`] — sends
//! its requests through a [`BlockingHttpExecutor`]. One seam means one place
//! that builds a client, one place that maps transport failures onto typed
//! errors, and one thing to substitute in tests (the crate-internal
//! `MockExecutor`, or any implementation of your own).
//!
//! The async counterpart is `streaming::AsyncHttpExecutor`, behind the
//! `streaming` feature.

use std::io::Read;
use std::time::Duration;

use reqwest::blocking::Client;

use crate::types::{HttpRequest, HttpResponse, RedirectPolicy};
use crate::Error;

/// The default cap on a buffered response body: 16 MiB, the same default
/// as a single `structfs-sys` file read.
pub const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Trait for executing HTTP requests, blocking the calling thread.
///
/// Implementations can use real HTTP clients or mock responses for testing.
///
/// Errors are [`crate::Error`] so that the typed mapping documented on
/// [`crate::error`] applies uniformly — a timeout reaches a store caller as
/// `DeadlineExceeded`, not as a string.
pub trait BlockingHttpExecutor: Send + Sync {
    /// Execute an HTTP request and return the response.
    ///
    /// A non-2xx *response* is still `Ok`: whether a status is a failure is
    /// the calling store's decision. `Err` means the exchange did not
    /// produce a response at all.
    fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, Error>;
}

/// Production HTTP executor using reqwest.
///
/// Holds a single [`reqwest::blocking::Client`] and reuses it for every
/// request, so connection pooling and TLS session reuse actually happen.
///
/// # Runtime constraint
///
/// Constructing a blocking reqwest client **panics when called from inside
/// a Tokio runtime** (it starts its own background runtime). Build
/// `BlockingReqwestExecutor` on an ordinary thread — or on a
/// `spawn_blocking` thread — never inside an `async fn` driven by a
/// runtime. The same applies transitively to every store that defaults to
/// this executor.
///
/// # Body limit
///
/// A response body is buffered up to [`BlockingReqwestExecutor::max_body_bytes`]
/// ([`DEFAULT_MAX_BODY_BYTES`] unless changed with
/// [`BlockingReqwestExecutor::with_max_body_bytes`]). The limit is enforced
/// while reading — a `Content-Length` over it fails before any body byte is
/// read, and a body without one stops at the first byte past it — with
/// [`Error::BodyTooLarge`], which reaches store callers as `ResourceLimit`.
///
/// # Redirects
///
/// Redirects follow an explicit [`RedirectPolicy`]:
/// [`RedirectPolicy::same_origin`] unless built with
/// [`BlockingReqwestExecutor::with_redirect_policy`]. reqwest's own default
/// would follow up to ten redirects anywhere, stripping only a few
/// well-known credential headers, so a custom header (`X-Api-Key`) would
/// travel to whatever host a server names. A redirect the policy refuses is
/// not followed and its 3xx response is returned.
pub struct BlockingReqwestExecutor {
    client: Client,
    max_body_bytes: usize,
}

/// The timeout the `with_default_timeout` constructors use: 30 seconds.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

impl BlockingReqwestExecutor {
    /// Create a new executor with the given timeout, following only
    /// same-origin redirects.
    ///
    /// # Panics
    ///
    /// Panics if called from within a Tokio runtime; see the type docs.
    pub fn new(timeout: Duration) -> Result<Self, Error> {
        Self::with_redirect_policy(timeout, RedirectPolicy::same_origin())
    }

    /// Create a new executor with the given timeout and redirect policy.
    ///
    /// # Panics
    ///
    /// Panics if called from within a Tokio runtime; see the type docs.
    pub fn with_redirect_policy(timeout: Duration, policy: RedirectPolicy) -> Result<Self, Error> {
        let client = Client::builder()
            .timeout(timeout)
            .redirect(policy.to_reqwest())
            .build()
            .map_err(|e| Error::ClientBuild {
                message: e.to_string(),
            })?;

        Ok(Self {
            client,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
        })
    }

    /// Cap buffered response bodies at `max_body_bytes`.
    #[must_use]
    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = max_body_bytes;
        self
    }

    /// The largest response body this executor buffers.
    pub fn max_body_bytes(&self) -> usize {
        self.max_body_bytes
    }

    /// Create with default timeout of 30 seconds.
    ///
    /// # Panics
    ///
    /// Panics if called from within a Tokio runtime; see the type docs.
    pub fn with_default_timeout() -> Result<Self, Error> {
        Self::new(DEFAULT_TIMEOUT)
    }
}

impl BlockingHttpExecutor for BlockingReqwestExecutor {
    fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, Error> {
        // Validate before reqwest sees it: a malformed or non-http(s) URL or
        // a bad header is the caller's mistake (InvalidArgument), not a
        // transport failure. The same builder serves the streaming executor.
        let prepared = request.prepare()?;

        let mut builder = self
            .client
            .request(prepared.method, prepared.url)
            .headers(prepared.headers);
        if let Some(body) = prepared.body {
            builder = builder.body(body);
        }

        let response = builder.send()?;

        let status = response.status().as_u16();
        let status_text = response
            .status()
            .canonical_reason()
            .unwrap_or("Unknown")
            .to_string();

        let mut resp_headers = std::collections::HashMap::new();
        for (name, value) in response.headers() {
            if let Ok(v) = value.to_str() {
                resp_headers.insert(name.to_string(), v.to_string());
            }
        }

        let content_length = response.content_length();
        let raw = read_body_limited(response, content_length, self.max_body_bytes)?;

        Ok(HttpResponse::new(status)
            .with_status_text(status_text)
            .with_headers(resp_headers)
            .with_raw_body(raw))
    }
}

/// Read a body of at most `limit` bytes, failing as soon as it is known to
/// be larger: up front from a declared `content_length`, otherwise at the
/// first byte past the limit. Never reads more than `limit + 1` bytes.
pub(crate) fn read_body_limited(
    body: impl Read,
    content_length: Option<u64>,
    limit: usize,
) -> Result<Vec<u8>, Error> {
    let limit_u64 = u64::try_from(limit).unwrap_or(u64::MAX);
    if content_length.is_some_and(|declared| declared > limit_u64) {
        return Err(Error::BodyTooLarge { limit });
    }
    // The declared length is within the limit here, so trusting it for the
    // initial allocation is bounded.
    let capacity = content_length.map_or(0, |n| usize::try_from(n).unwrap_or(0));
    let mut bytes = Vec::with_capacity(capacity);
    body.take(limit_u64.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(body_read_error)?;
    if bytes.len() > limit {
        return Err(Error::BodyTooLarge { limit });
    }
    Ok(bytes)
}

/// Map a failure reading the body: reqwest's own errors (a body timeout,
/// say) keep their typed mapping; a bare I/O timeout is `DeadlineExceeded`.
fn body_read_error(error: std::io::Error) -> Error {
    if error
        .get_ref()
        .is_some_and(|inner| inner.is::<reqwest::Error>())
    {
        if let Some(Ok(inner)) = error
            .into_inner()
            .map(|inner| inner.downcast::<reqwest::Error>())
        {
            return Error::Http(*inner);
        }
        return Error::Other {
            message: "HTTP body read failed".into(),
        };
    }
    if error.kind() == std::io::ErrorKind::TimedOut {
        return Error::Store(structfs_core_store::Error::deadline_exceeded(format!(
            "HTTP body read timed out: {error}"
        )));
    }
    Error::Other {
        message: format!("HTTP body read failed: {error}"),
    }
}

/// Mock HTTP executor for testing.
///
/// Returns predefined responses based on request matching.
#[cfg(test)]
pub mod mock {
    use super::*;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    /// A mock HTTP executor that returns predefined responses.
    #[derive(Clone, Default)]
    pub struct MockExecutor {
        /// Responses keyed by request path.
        responses: Arc<Mutex<HashMap<String, HttpResponse>>>,
        /// Default response when no match found.
        default_response: Arc<Mutex<Option<HttpResponse>>>,
        /// Recorded requests for verification.
        recorded_requests: Arc<Mutex<Vec<HttpRequest>>>,
        /// Whether to fail all requests.
        fail_all: Arc<Mutex<bool>>,
        /// Custom error message when failing.
        error_message: Arc<Mutex<Option<String>>>,
    }

    impl MockExecutor {
        /// Create a new mock executor.
        pub fn new() -> Self {
            Self::default()
        }

        /// Add a response for a specific path.
        pub fn with_response(self, path: impl Into<String>, response: HttpResponse) -> Self {
            self.responses.lock().unwrap().insert(path.into(), response);
            self
        }

        /// Set a default response when no path matches.
        pub fn with_default_response(self, response: HttpResponse) -> Self {
            *self.default_response.lock().unwrap() = Some(response);
            self
        }

        /// Configure to fail all requests with an error.
        pub fn fail_with(self, message: impl Into<String>) -> Self {
            *self.fail_all.lock().unwrap() = true;
            *self.error_message.lock().unwrap() = Some(message.into());
            self
        }

        /// Get all recorded requests.
        pub fn recorded_requests(&self) -> Vec<HttpRequest> {
            self.recorded_requests.lock().unwrap().clone()
        }

        /// Clear recorded requests.
        pub fn clear_recorded(&self) {
            self.recorded_requests.lock().unwrap().clear();
        }

        /// Create a simple success response.
        pub fn success_response(body: serde_json::Value) -> HttpResponse {
            HttpResponse::new(200).with_json_body(body)
        }

        /// Create a simple error response.
        pub fn error_response(status: u16, message: &str) -> HttpResponse {
            HttpResponse::new(status)
                .with_status_text(message)
                .with_json_body(serde_json::json!({"error": message}))
        }

        /// Create a 404 Not Found response.
        pub fn not_found() -> HttpResponse {
            Self::error_response(404, "Not Found")
        }
    }

    impl BlockingHttpExecutor for MockExecutor {
        fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, Error> {
            // Record the request
            self.recorded_requests.lock().unwrap().push(request.clone());

            // Check if we should fail
            if *self.fail_all.lock().unwrap() {
                let msg = self
                    .error_message
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| "Mock failure".to_string());
                return Err(Error::Other { message: msg });
            }

            // Look for a matching response
            let responses = self.responses.lock().unwrap();
            if let Some(response) = responses.get(&request.path) {
                return Ok(response.clone());
            }

            // Use default response if available
            if let Some(ref response) = *self.default_response.lock().unwrap() {
                return Ok(response.clone());
            }

            // No match - return 404
            Ok(Self::not_found())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mock::MockExecutor;
    use super::*;
    use crate::types::Method;

    #[test]
    fn mock_executor_returns_configured_response() {
        let response =
            HttpResponse::new(200).with_json_body(serde_json::json!({"result": "success"}));

        let executor = MockExecutor::new().with_response("/test", response.clone());

        let request = HttpRequest::get("/test");
        let result = executor.execute(&request).unwrap();

        assert_eq!(result.status, 200);
        assert_eq!(result.body, serde_json::json!({"result": "success"}));
    }

    #[test]
    fn mock_executor_returns_default_response() {
        let default = MockExecutor::success_response(serde_json::json!({"default": true}));
        let executor = MockExecutor::new().with_default_response(default);

        let request = HttpRequest::get("/any-path");
        let result = executor.execute(&request).unwrap();

        assert_eq!(result.status, 200);
        assert_eq!(result.body, serde_json::json!({"default": true}));
    }

    #[test]
    fn mock_executor_returns_404_when_no_match() {
        let executor = MockExecutor::new();
        let request = HttpRequest::get("/unknown");
        let result = executor.execute(&request).unwrap();

        assert_eq!(result.status, 404);
    }

    #[test]
    fn mock_executor_fails_when_configured() {
        let executor = MockExecutor::new().fail_with("Network error");
        let request = HttpRequest::get("/any");
        let result = executor.execute(&request);

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().to_string(), "Network error");
    }

    #[test]
    fn mock_executor_records_requests() {
        let executor = MockExecutor::new()
            .with_default_response(MockExecutor::success_response(serde_json::Value::Null));

        executor.execute(&HttpRequest::get("/first")).unwrap();
        executor.execute(&HttpRequest::post("/second")).unwrap();
        executor.execute(&HttpRequest::delete("/third")).unwrap();

        let recorded = executor.recorded_requests();
        assert_eq!(recorded.len(), 3);
        assert_eq!(recorded[0].path, "/first");
        assert_eq!(recorded[0].method, Method::GET);
        assert_eq!(recorded[1].path, "/second");
        assert_eq!(recorded[1].method, Method::POST);
        assert_eq!(recorded[2].path, "/third");
        assert_eq!(recorded[2].method, Method::DELETE);
    }

    #[test]
    fn mock_executor_clear_recorded() {
        let executor = MockExecutor::new()
            .with_default_response(MockExecutor::success_response(serde_json::Value::Null));

        executor.execute(&HttpRequest::get("/test")).unwrap();
        assert_eq!(executor.recorded_requests().len(), 1);

        executor.clear_recorded();
        assert!(executor.recorded_requests().is_empty());
    }

    #[test]
    fn mock_executor_success_response_helper() {
        let response = MockExecutor::success_response(serde_json::json!({"key": "value"}));
        assert_eq!(response.status, 200);
        assert_eq!(response.status_text, "OK");
        assert_eq!(response.body, serde_json::json!({"key": "value"}));
    }

    #[test]
    fn mock_executor_error_response_helper() {
        let response = MockExecutor::error_response(500, "Internal Error");
        assert_eq!(response.status, 500);
        assert_eq!(response.status_text, "Internal Error");
    }

    #[test]
    fn mock_executor_not_found_helper() {
        let response = MockExecutor::not_found();
        assert_eq!(response.status, 404);
    }

    #[test]
    fn mock_executor_with_headers_in_request() {
        let executor = MockExecutor::new()
            .with_default_response(MockExecutor::success_response(serde_json::Value::Null));

        let request = HttpRequest::get("/api").with_header("Authorization", "Bearer token");

        executor.execute(&request).unwrap();

        let recorded = executor.recorded_requests();
        assert_eq!(
            recorded[0].headers.get("Authorization"),
            Some(&"Bearer token".to_string())
        );
    }

    #[test]
    fn mock_executor_with_query_params() {
        let executor = MockExecutor::new()
            .with_default_response(MockExecutor::success_response(serde_json::Value::Null));

        let request = HttpRequest::get("/search")
            .with_query("q", "test")
            .with_query("page", "1");

        executor.execute(&request).unwrap();

        let recorded = executor.recorded_requests();
        assert_eq!(recorded[0].query.get("q"), Some(&"test".to_string()));
        assert_eq!(recorded[0].query.get("page"), Some(&"1".to_string()));
    }

    #[test]
    fn mock_executor_with_body() {
        let executor = MockExecutor::new()
            .with_default_response(MockExecutor::success_response(serde_json::Value::Null));

        let request =
            HttpRequest::post("/data").with_json_body(serde_json::json!({"name": "test"}));

        executor.execute(&request).unwrap();

        let recorded = executor.recorded_requests();
        assert_eq!(recorded[0].body, Some(serde_json::json!({"name": "test"})));
    }

    #[test]
    fn mock_executor_multiple_responses() {
        let executor = MockExecutor::new()
            .with_response(
                "/users",
                MockExecutor::success_response(serde_json::json!({"users": []})),
            )
            .with_response(
                "/posts",
                MockExecutor::success_response(serde_json::json!({"posts": []})),
            );

        let users = executor.execute(&HttpRequest::get("/users")).unwrap();
        let posts = executor.execute(&HttpRequest::get("/posts")).unwrap();

        assert_eq!(users.body, serde_json::json!({"users": []}));
        assert_eq!(posts.body, serde_json::json!({"posts": []}));
    }

    #[test]
    fn reqwest_executor_creation() {
        let executor = BlockingReqwestExecutor::with_default_timeout();
        assert!(executor.is_ok());
    }

    #[test]
    fn reqwest_executor_custom_timeout() {
        let executor = BlockingReqwestExecutor::new(Duration::from_secs(10));
        assert!(executor.is_ok());
    }

    #[test]
    fn the_body_limit_defaults_to_16_mib_and_is_configurable() {
        let executor = BlockingReqwestExecutor::with_default_timeout().unwrap();
        assert_eq!(executor.max_body_bytes(), 16 * 1024 * 1024);
        assert_eq!(executor.with_max_body_bytes(10).max_body_bytes(), 10);
    }

    fn is_too_large(result: Result<Vec<u8>, Error>) -> bool {
        matches!(result, Err(Error::BodyTooLarge { limit: 4 }))
    }

    #[test]
    fn a_body_within_the_limit_is_read_whole() {
        let body = read_body_limited(&b"abcd"[..], None, 4).unwrap();
        assert_eq!(body, b"abcd");
        let body = read_body_limited(&b"abcd"[..], Some(4), 4).unwrap();
        assert_eq!(body, b"abcd");
    }

    #[test]
    fn an_oversized_body_fails_while_reading() {
        assert!(is_too_large(read_body_limited(&b"abcde"[..], None, 4)));
        // An endless body still fails promptly: reading stops one byte past
        // the limit instead of buffering everything first.
        assert!(is_too_large(read_body_limited(
            std::io::repeat(b'x'),
            None,
            4
        )));
    }

    #[test]
    fn a_declared_oversized_body_fails_before_reading() {
        struct Untouchable;
        impl Read for Untouchable {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                panic!("the body must not be read");
            }
        }
        assert!(is_too_large(read_body_limited(Untouchable, Some(5), 4)));
    }

    #[test]
    fn body_read_failures_keep_a_typed_shape() {
        let timeout = body_read_error(std::io::Error::new(std::io::ErrorKind::TimedOut, "slow"));
        let core: structfs_core_store::Error = timeout.into();
        assert!(
            matches!(core, structfs_core_store::Error::DeadlineExceeded { .. }),
            "{core:?}"
        );
        let other = body_read_error(std::io::Error::other("reset"));
        assert!(other.to_string().contains("reset"), "{other}");
    }

    #[test]
    fn malformed_headers_fail_before_any_io() {
        let executor = BlockingReqwestExecutor::with_default_timeout().unwrap();
        let error = executor
            .execute(&HttpRequest::get("https://unreachable.invalid/").with_header("bad name", "v"))
            .unwrap_err();
        assert!(matches!(error, Error::InvalidHeaderName(_)), "{error}");
        let core: structfs_core_store::Error = error.into();
        assert!(matches!(
            core,
            structfs_core_store::Error::InvalidArgument { .. }
        ));
    }
}
