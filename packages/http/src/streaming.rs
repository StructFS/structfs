//! Incremental native HTTP. No per-response producer task or whole-body buffer.
//!
//! The counterpart to the blocking `BlockingHttpExecutor` seam (the
//! `blocking` feature): [`AsyncHttpExecutor`] hands back status and headers as soon as they
//! arrive, with the body still on the wire behind a pull-based
//! [`ByteStream`].
//!
//! No `reqwest` or `http` type appears in a public signature here: the
//! response is described with the same `u16` status and `HashMap` headers as
//! [`crate::HttpResponse`], so the streaming and buffered paths read alike
//! and neither pins a transport crate into this crate's API. Transport
//! failures are mapped through [`crate::Error`] so the typed error table in
//! [`crate::error`] applies — a timeout arrives as `DeadlineExceeded`.

use std::collections::HashMap;
use std::{future::Future, pin::Pin, time::Duration};

use structfs_core_store::{DetachedFuture, Error};

use crate::{HttpRequest, RedirectPolicy};

pub type ChunkFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Option<bytes::Bytes>, Error>> + Send + 'a>>;

/// Pull-based body. Dropping it abandons the response transport; no application
/// network task remains to join. Implementations must document additional work.
pub trait ByteStream: Send {
    fn next_chunk(&mut self) -> ChunkFuture<'_>;
}

/// A response whose head has arrived and whose body has not.
///
/// `status` and `headers` mirror [`crate::HttpResponse`]; header values that
/// are not valid UTF-8 are dropped, as they are there.
///
/// Headers are a single-valued map: a header repeated in the response
/// (`Set-Cookie`, `Via`, …) collapses to the **last** value received.
#[non_exhaustive]
pub struct StreamingResponse {
    /// HTTP status code.
    pub status: u16,
    /// Response headers, lowercased as the transport delivered them.
    pub headers: HashMap<String, String>,
    /// The body, still being received.
    pub body: Box<dyn ByteStream>,
}

impl StreamingResponse {
    /// Explicitly buffer a bounded body (for example a 64 KiB error response).
    /// On overflow or transport failure no further chunk is pulled, and the
    /// body is dropped as the call returns.
    pub async fn read_limited(mut self, max_bytes: usize) -> Result<Vec<u8>, Error> {
        let mut bytes = Vec::new();
        while let Some(chunk) = self.body.next_chunk().await? {
            if chunk.len() > max_bytes.saturating_sub(bytes.len()) {
                return Err(Error::resource_limit("HTTP body exceeds byte limit"));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

/// The async execution seam: status and headers first, body on demand.
pub trait AsyncHttpExecutor: Send + Sync {
    fn execute(&self, request: HttpRequest) -> DetachedFuture<StreamingResponse>;
}

/// Production async executor over one pooled `reqwest::Client`.
///
/// Requests are validated by the same builder the blocking executor uses,
/// at the same time — when [`AsyncHttpExecutor::execute`] is called, before
/// the returned future does any I/O — with the same errors.
///
/// A streamed body is unbounded by default, because streams (server-sent
/// events, say) are long-lived; cap the total with
/// [`AsyncReqwestExecutor::with_max_body_bytes`], or buffer a bounded body
/// with [`StreamingResponse::read_limited`].
///
/// Redirects follow an explicit [`RedirectPolicy`], as for the blocking
/// executor: same-origin only unless built with
/// [`AsyncReqwestExecutor::with_redirect_policy`]; a refused redirect's 3xx
/// is the response.
#[derive(Clone)]
pub struct AsyncReqwestExecutor {
    client: reqwest::Client,
    max_body_bytes: Option<usize>,
}

impl AsyncReqwestExecutor {
    /// Timeout covers response headers and body consumption. Follows only
    /// same-origin redirects.
    pub fn new(timeout: Duration) -> Result<Self, Error> {
        Self::with_redirect_policy(timeout, RedirectPolicy::same_origin())
    }

    /// As [`new`](Self::new), with the given redirect policy.
    pub fn with_redirect_policy(timeout: Duration, policy: RedirectPolicy) -> Result<Self, Error> {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(policy.to_reqwest())
            .build()
            .map_err(transport)?;
        Ok(Self {
            client,
            max_body_bytes: None,
        })
    }

    /// Cap every response body at `max_body_bytes` in total. A declared
    /// `Content-Length` over the cap fails the request when its head
    /// arrives; otherwise the chunk that crosses it fails with
    /// `ResourceLimit`, and no further chunk is pulled.
    #[must_use]
    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = Some(max_body_bytes);
        self
    }
}

fn body_too_large(limit: usize) -> Error {
    crate::Error::BodyTooLarge { limit }.into()
}

/// Map a transport failure through the crate's typed error table.
fn transport(error: reqwest::Error) -> Error {
    crate::Error::Http(error).into()
}

/// The body of a `reqwest` response, as a [`ByteStream`].
///
/// Private so that `reqwest::Response` never reaches a public signature.
struct ReqwestBody(reqwest::Response);

impl ByteStream for ReqwestBody {
    fn next_chunk(&mut self) -> ChunkFuture<'_> {
        Box::pin(async { self.0.chunk().await.map_err(transport) })
    }
}

/// A body that fails once more than `remaining` further bytes arrive.
struct LimitedBody {
    inner: Box<dyn ByteStream>,
    limit: usize,
    remaining: usize,
}

impl ByteStream for LimitedBody {
    fn next_chunk(&mut self) -> ChunkFuture<'_> {
        Box::pin(async move {
            let chunk = self.inner.next_chunk().await?;
            if let Some(chunk) = &chunk {
                self.remaining = self
                    .remaining
                    .checked_sub(chunk.len())
                    .ok_or_else(|| body_too_large(self.limit))?;
            }
            Ok(chunk)
        })
    }
}

impl AsyncHttpExecutor for AsyncReqwestExecutor {
    fn execute(&self, request: HttpRequest) -> DetachedFuture<StreamingResponse> {
        // Validate now, as the blocking executor does: malformed URLs and
        // headers are InvalidArgument, not transport failures.
        let prepared = match request.prepare() {
            Ok(prepared) => prepared,
            Err(error) => {
                let error = Error::from(error);
                return Box::pin(async move { Err(error) });
            }
        };
        let client = self.client.clone();
        let limit = self.max_body_bytes;
        Box::pin(async move {
            let mut builder = client
                .request(prepared.method, prepared.url)
                .headers(prepared.headers);
            if let Some(body) = prepared.body {
                builder = builder.body(body);
            }
            let response = builder.send().await.map_err(transport)?;
            streaming_response(response, limit)
        })
    }
}

/// Describe a response whose head has arrived, leaving its body on the
/// transport. Header values that are not valid UTF-8 are dropped; a
/// repeated header keeps its last value. With a `limit`, a declared
/// oversized body fails here and an undeclared one fails as it streams.
fn streaming_response(
    response: reqwest::Response,
    limit: Option<usize>,
) -> Result<StreamingResponse, Error> {
    if let Some(limit) = limit {
        let limit_u64 = u64::try_from(limit).unwrap_or(u64::MAX);
        if response
            .content_length()
            .is_some_and(|declared| declared > limit_u64)
        {
            return Err(body_too_large(limit));
        }
    }
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|v| (name.to_string(), v.to_string()))
        })
        .collect();
    let body: Box<dyn ByteStream> = Box::new(ReqwestBody(response));
    Ok(StreamingResponse {
        status,
        headers,
        body: match limit {
            Some(limit) => Box::new(LimitedBody {
                inner: body,
                limit,
                remaining: limit,
            }),
            None => body,
        },
    })
}

#[cfg(test)]
mod tests {
    //! The response path without a socket: `reqwest::Response` is built
    //! from an in-memory `http::Response`, and `ByteStream` fakes stand in
    //! for a body arriving in chunks. The real-socket tests in
    //! `tests/streaming.rs` still prove head-before-body and disconnect.

    use super::*;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use bytes::Bytes;

    fn reqwest_response(response: http::Response<&'static str>) -> reqwest::Response {
        reqwest::Response::from(response)
    }

    /// The head of an in-memory response, with no body limit.
    fn unlimited(response: http::Response<&'static str>) -> StreamingResponse {
        streaming_response(reqwest_response(response), None).unwrap()
    }

    /// A body delivered as fixed chunks, then an optional failure, that
    /// records how many chunks were pulled and whether it was dropped.
    struct FakeBody {
        chunks: VecDeque<Result<Bytes, Error>>,
        pulled: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
    }

    impl FakeBody {
        fn new(
            chunks: Vec<Result<&'static str, Error>>,
        ) -> (Self, Arc<AtomicUsize>, Arc<AtomicBool>) {
            let pulled = Arc::new(AtomicUsize::new(0));
            let dropped = Arc::new(AtomicBool::new(false));
            let body = Self {
                chunks: chunks
                    .into_iter()
                    .map(|chunk| chunk.map(|s| Bytes::from_static(s.as_bytes())))
                    .collect(),
                pulled: pulled.clone(),
                dropped: dropped.clone(),
            };
            (body, pulled, dropped)
        }
    }

    impl ByteStream for FakeBody {
        fn next_chunk(&mut self) -> ChunkFuture<'_> {
            self.pulled.fetch_add(1, Ordering::SeqCst);
            let next = self.chunks.pop_front().transpose();
            Box::pin(async move { next })
        }
    }

    impl Drop for FakeBody {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    fn fake_response(body: FakeBody) -> StreamingResponse {
        StreamingResponse {
            status: 200,
            headers: HashMap::new(),
            body: Box::new(body),
        }
    }

    #[test]
    fn the_head_maps_status_and_headers() {
        let response = http::Response::builder()
            .status(404)
            .header("X-Head", "ready")
            .header("Via", "first")
            .header("Via", "last")
            .header(
                "X-Binary",
                http::HeaderValue::from_bytes(b"\xff\xfe").unwrap(),
            )
            .body("")
            .unwrap();
        let streaming = unlimited(response);

        assert_eq!(streaming.status, 404);
        // Names arrive lowercased from the transport.
        assert_eq!(streaming.headers["x-head"], "ready");
        // A repeated header keeps its last value.
        assert_eq!(streaming.headers["via"], "last");
        // Non-UTF-8 values are dropped, as in `HttpResponse`.
        assert!(!streaming.headers.contains_key("x-binary"));
    }

    #[tokio::test]
    async fn the_transport_body_is_pulled_until_it_ends() {
        let response = http::Response::builder().body("hello body").unwrap();
        let mut streaming = unlimited(response);

        let mut collected = Vec::new();
        while let Some(chunk) = streaming.body.next_chunk().await.unwrap() {
            collected.extend_from_slice(&chunk);
        }
        assert_eq!(collected, b"hello body");
        // A finished body stays finished.
        assert!(streaming.body.next_chunk().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn read_limited_buffers_a_transport_body_within_the_limit() {
        let ok = http::Response::builder().body("abc").unwrap();
        let bytes = unlimited(ok).read_limited(3).await.unwrap();
        assert_eq!(bytes, b"abc");

        let over = http::Response::builder().body("abcdef").unwrap();
        let error = unlimited(over).read_limited(3).await.unwrap_err();
        assert!(matches!(error, Error::ResourceLimit { .. }), "{error:?}");
    }

    // `read_limited` owns the response, so the body is always dropped by the
    // time it returns; what these tests pin is how much it pulls first.

    #[tokio::test]
    async fn read_limited_concatenates_chunks() {
        let (body, pulled, _) = FakeBody::new(vec![Ok("ab"), Ok("cd"), Ok("e")]);
        let bytes = fake_response(body).read_limited(5).await.unwrap();
        assert_eq!(bytes, b"abcde");
        // Three chunks and the end of the body.
        assert_eq!(pulled.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn overflow_stops_pulling() {
        let (body, pulled, _) = FakeBody::new(vec![Ok("abc"), Ok("def"), Ok("never pulled")]);
        let error = fake_response(body).read_limited(4).await.unwrap_err();
        assert!(matches!(error, Error::ResourceLimit { .. }), "{error:?}");
        // The overflowing chunk is the last one pulled; the rest is not
        // drained before the body is abandoned.
        assert_eq!(pulled.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_transport_failure_mid_body_surfaces_and_stops_pulling() {
        let (body, pulled, _) = FakeBody::new(vec![
            Ok("partial"),
            Err(Error::deadline_exceeded("body timed out")),
            Ok("never pulled"),
        ]);
        let error = fake_response(body).read_limited(1024).await.unwrap_err();
        assert!(matches!(error, Error::DeadlineExceeded { .. }), "{error:?}");
        assert_eq!(pulled.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn dropping_the_response_releases_the_body() {
        let (body, pulled, dropped) = FakeBody::new(vec![Ok("unread")]);
        let response = fake_response(body);
        assert!(!dropped.load(Ordering::SeqCst));
        drop(response);
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(pulled.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn transport_errors_map_through_the_typed_table() {
        let failing = |status: u16| {
            let response = http::Response::builder().status(status).body("").unwrap();
            transport(reqwest_response(response).error_for_status().unwrap_err())
        };
        assert!(matches!(failing(503), Error::Overloaded { .. }));
        assert!(matches!(failing(403), Error::PermissionDenied { .. }));
        assert!(matches!(failing(504), Error::DeadlineExceeded { .. }));
        assert!(matches!(failing(500), Error::Store { .. }));
    }

    #[tokio::test]
    async fn a_body_limit_fails_the_chunk_that_crosses_it() {
        let (body, pulled, _) = FakeBody::new(vec![Ok("abc"), Ok("de"), Ok("never pulled")]);
        let mut limited = LimitedBody {
            inner: Box::new(body),
            limit: 4,
            remaining: 4,
        };
        assert_eq!(limited.next_chunk().await.unwrap().unwrap(), "abc");
        let error = limited.next_chunk().await.unwrap_err();
        assert!(matches!(error, Error::ResourceLimit { .. }), "{error:?}");
        assert_eq!(pulled.load(Ordering::SeqCst), 2);

        // Exactly at the limit is fine, and the end passes through.
        let (body, _, _) = FakeBody::new(vec![Ok("ab"), Ok("cd")]);
        let mut limited = LimitedBody {
            inner: Box::new(body),
            limit: 4,
            remaining: 4,
        };
        assert!(limited.next_chunk().await.unwrap().is_some());
        assert!(limited.next_chunk().await.unwrap().is_some());
        assert!(limited.next_chunk().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_body_limit_applies_to_transport_bodies() {
        // Declared too large: refused when the head arrives.
        let declared = http::Response::builder()
            .header("content-length", "6")
            .body("abcdef")
            .unwrap();
        let error = streaming_response(reqwest_response(declared), Some(3))
            .err()
            .expect("a declared oversized body is refused");
        assert!(matches!(error, Error::ResourceLimit { .. }), "{error:?}");

        // Within the limit: streamed as usual.
        let ok = http::Response::builder().body("abc").unwrap();
        let mut streaming = streaming_response(reqwest_response(ok), Some(3)).unwrap();
        let mut collected = Vec::new();
        while let Some(chunk) = streaming.body.next_chunk().await.unwrap() {
            collected.extend_from_slice(&chunk);
        }
        assert_eq!(collected, b"abc");
    }

    #[tokio::test]
    async fn malformed_headers_fail_with_the_blocking_executors_error() {
        let executor = AsyncReqwestExecutor::new(Duration::from_secs(1))
            .unwrap()
            .with_max_body_bytes(1024);
        let error = executor
            .execute(HttpRequest::get("https://unreachable.invalid/").with_header("bad name", "v"))
            .await
            .err()
            .expect("a malformed header is refused");
        assert!(matches!(error, Error::InvalidArgument { .. }), "{error:?}");
        assert!(error.to_string().contains("Invalid header name"), "{error}");
    }

    #[tokio::test]
    async fn malformed_urls_fail_before_any_io() {
        let executor = AsyncReqwestExecutor::new(Duration::from_secs(1)).unwrap();
        for bad in ["not a url", "/relative", "ftp://api.test/file"] {
            let error = executor
                .execute(HttpRequest::get(bad))
                .await
                .err()
                .expect("a malformed URL is refused");
            assert!(
                matches!(error, Error::InvalidArgument { .. }),
                "{bad}: {error:?}"
            );
        }
    }
}
