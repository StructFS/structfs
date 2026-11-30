use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// HTTP method for requests.
///
/// Covers every method [`http::Method`] names as a constant. Extension
/// methods are not representable — [`Method::try_from`] rejects them rather
/// than silently substituting `GET`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "UPPERCASE")]
#[non_exhaustive]
pub enum Method {
    #[default]
    GET,
    POST,
    PUT,
    DELETE,
    PATCH,
    HEAD,
    OPTIONS,
    CONNECT,
    TRACE,
}

impl From<Method> for http::Method {
    fn from(method: Method) -> Self {
        match method {
            Method::GET => http::Method::GET,
            Method::POST => http::Method::POST,
            Method::PUT => http::Method::PUT,
            Method::DELETE => http::Method::DELETE,
            Method::PATCH => http::Method::PATCH,
            Method::HEAD => http::Method::HEAD,
            Method::OPTIONS => http::Method::OPTIONS,
            Method::CONNECT => http::Method::CONNECT,
            Method::TRACE => http::Method::TRACE,
        }
    }
}

impl TryFrom<http::Method> for Method {
    type Error = crate::Error;

    /// Convert a [`http::Method`], rejecting extension methods.
    ///
    /// Returns [`crate::Error::InvalidMethod`] for anything outside the
    /// nine methods this enum names; silently mapping unknown verbs to
    /// `GET` would turn a typo into a different request.
    fn try_from(method: http::Method) -> Result<Self, Self::Error> {
        Ok(match method {
            http::Method::GET => Method::GET,
            http::Method::POST => Method::POST,
            http::Method::PUT => Method::PUT,
            http::Method::DELETE => Method::DELETE,
            http::Method::PATCH => Method::PATCH,
            http::Method::HEAD => Method::HEAD,
            http::Method::OPTIONS => Method::OPTIONS,
            http::Method::CONNECT => Method::CONNECT,
            http::Method::TRACE => Method::TRACE,
            other => {
                return Err(crate::Error::InvalidMethod {
                    method: other.to_string(),
                })
            }
        })
    }
}

/// A full HTTP request specification
///
/// Write this struct to an HttpStore to execute the request.
/// The response will be available at the returned path.
///
/// Deserialization is strict (`deny_unknown_fields`): a map that is *not* a
/// request — `{"name": "Bob"}`, say — fails to parse instead of quietly
/// becoming `GET ""`. Stores that accept either a request or an arbitrary
/// body (see `HttpClientStore`) rely on that to tell the two apart.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct HttpRequest {
    /// HTTP method (GET, POST, PUT, DELETE, etc.)
    #[serde(default)]
    pub method: Method,

    /// URL path (appended to base URL if using HttpClientStore)
    /// Can be a full URL if using standalone
    #[serde(default)]
    pub path: String,

    /// Query parameters
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub query: HashMap<String, String>,

    /// Request headers
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub headers: HashMap<String, String>,

    /// Request body (will be JSON-serialized)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<serde_json::Value>,
}

impl HttpRequest {
    /// A request with an explicit method and path.
    ///
    /// The constructor to use from outside this crate: [`HttpRequest`] is
    /// `#[non_exhaustive]`, so struct literals and `..Default::default()`
    /// are not available to downstream callers.
    pub fn new(method: Method, path: impl Into<String>) -> Self {
        Self {
            method,
            path: path.into(),
            ..Default::default()
        }
    }

    /// The request's absolute URL, validated for sending.
    ///
    /// `path` must be an absolute `http` or `https` URL by the time a
    /// request reaches an executor (`HttpClientStore` resolves relative
    /// paths against its base URL first; the brokers have no base). Errors:
    ///
    /// - [`crate::Error::UrlParse`] when `path` is not a URL at all —
    ///   `"not a url"`, or a relative `"/x"`;
    /// - [`crate::Error::InvalidUrl`] for any scheme other than http/https
    ///   (`ftp://…`, `file://…`).
    ///
    /// Both map to `InvalidArgument` at the store boundary.
    pub fn url(&self) -> Result<url::Url, crate::Error> {
        let url = url::Url::parse(&self.path)?;
        match url.scheme() {
            "http" | "https" => Ok(url),
            other => Err(crate::Error::InvalidUrl {
                message: format!(
                    "unsupported scheme '{other}' in '{}'; only http and https are allowed",
                    self.path
                ),
            }),
        }
    }

    /// Validate the request and lower it to transport-neutral parts.
    ///
    /// The one request builder every executor shares, so the blocking and
    /// streaming paths validate the same things at the same time (when the
    /// executor is called, before any I/O) and fail with the same errors:
    /// URL errors as [`HttpRequest::url`], [`crate::Error::InvalidHeaderName`]
    /// / [`crate::Error::InvalidHeaderValue`] for headers, and
    /// [`crate::Error::DuplicateHeader`] for two names that differ only in
    /// case (header names are case-insensitive). Query parameters
    /// are appended to the URL; a JSON body is serialized and, unless the
    /// request names its own, `Content-Type: application/json` is set.
    #[cfg(any(feature = "blocking", feature = "streaming"))]
    pub(crate) fn prepare(&self) -> Result<PreparedRequest, crate::Error> {
        use http::header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE};

        let mut url = self.url()?;
        if !self.query.is_empty() {
            url.query_pairs_mut().extend_pairs(&self.query);
        }

        let mut headers = HeaderMap::with_capacity(self.headers.len() + 1);
        for (name, value) in &self.headers {
            let header = HeaderName::try_from(name.as_str())?;
            // Names that differ only in case are one header; letting
            // HashMap order pick the survivor would make it random.
            if headers.contains_key(&header) {
                return Err(crate::Error::DuplicateHeader {
                    name: header.as_str().to_owned(),
                });
            }
            headers.insert(header, HeaderValue::try_from(value.as_str())?);
        }

        let body = match &self.body {
            Some(body) => {
                let bytes = serde_json::to_vec(body)?;
                if !headers.contains_key(CONTENT_TYPE) {
                    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                }
                Some(bytes)
            }
            None => None,
        };

        Ok(PreparedRequest {
            method: self.method.clone().into(),
            url,
            headers,
            body,
        })
    }

    pub fn get(path: impl Into<String>) -> Self {
        Self {
            method: Method::GET,
            path: path.into(),
            ..Default::default()
        }
    }

    pub fn post(path: impl Into<String>) -> Self {
        Self {
            method: Method::POST,
            path: path.into(),
            ..Default::default()
        }
    }

    pub fn put(path: impl Into<String>) -> Self {
        Self {
            method: Method::PUT,
            path: path.into(),
            ..Default::default()
        }
    }

    pub fn delete(path: impl Into<String>) -> Self {
        Self {
            method: Method::DELETE,
            path: path.into(),
            ..Default::default()
        }
    }

    pub fn with_body(mut self, body: impl Serialize) -> Result<Self, serde_json::Error> {
        self.body = Some(serde_json::to_value(body)?);
        Ok(self)
    }

    pub fn with_json_body(mut self, body: serde_json::Value) -> Self {
        self.body = Some(body);
        self
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    pub fn with_query(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.query.insert(name.into(), value.into());
        self
    }
}

/// A validated request lowered to transport-neutral parts; see
/// [`HttpRequest::prepare`].
#[cfg(any(feature = "blocking", feature = "streaming"))]
pub(crate) struct PreparedRequest {
    pub(crate) method: http::Method,
    /// The absolute http(s) URL, query parameters included.
    pub(crate) url: url::Url,
    pub(crate) headers: http::HeaderMap,
    /// The serialized JSON body, if any.
    pub(crate) body: Option<Vec<u8>>,
}

/// HTTP response from a request
///
/// The body is held once: as parsed JSON in [`HttpResponse::body`] when it
/// is JSON, otherwise as text in [`HttpResponse::body_text`].
/// [`HttpResponse::text`] gives the text either way.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[non_exhaustive]
pub struct HttpResponse {
    /// HTTP status code
    pub status: u16,

    /// Status text (e.g., "OK", "Not Found")
    pub status_text: String,

    /// Response headers.
    ///
    /// A single-valued map: a header repeated in the response
    /// (`Set-Cookie`, `Via`, …) collapses to the **last** value received,
    /// and values that are not valid UTF-8 are dropped.
    pub headers: HashMap<String, String>,

    /// Response body as JSON value.
    ///
    /// Null when the body was empty or not valid JSON; the text is then in
    /// [`HttpResponse::body_text`].
    pub body: serde_json::Value,

    /// The raw body as text, present only when it is **not** JSON
    /// (including an empty body, which reads as `""`). A JSON body is not
    /// duplicated here; [`HttpResponse::text`] renders it on demand.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_text: Option<String>,
}

impl HttpResponse {
    /// The field names of the serialized form, in declaration order.
    ///
    /// The sync broker serves a handle's response at `outstanding/{id}` and
    /// navigates these names beneath it; a test pins the list to the serde
    /// output so a new field cannot be missed.
    #[cfg(feature = "blocking")]
    pub(crate) const FIELDS: &'static [&'static str] =
        &["status", "status_text", "headers", "body", "body_text"];

    /// A response with the given status and the canonical reason phrase.
    ///
    /// The constructor to use from outside this crate: [`HttpResponse`] is
    /// `#[non_exhaustive]`, so struct literals are not available to
    /// downstream callers. Combine with the `with_*` builders.
    pub fn new(status: u16) -> Self {
        let status_text = http::StatusCode::from_u16(status)
            .ok()
            .and_then(|code| code.canonical_reason())
            .unwrap_or("Unknown")
            .to_string();
        Self {
            status,
            status_text,
            ..Default::default()
        }
    }

    /// Override the status text (reason phrase).
    #[must_use]
    pub fn with_status_text(mut self, status_text: impl Into<String>) -> Self {
        self.status_text = status_text.into();
        self
    }

    /// Add a response header.
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), value.into());
        self
    }

    /// Replace the whole header map.
    #[must_use]
    pub fn with_headers(mut self, headers: HashMap<String, String>) -> Self {
        self.headers = headers;
        self
    }

    /// Set the parsed JSON body. The text is not stored a second time;
    /// [`HttpResponse::text`] renders it.
    #[must_use]
    pub fn with_json_body(mut self, body: serde_json::Value) -> Self {
        self.body_text = None;
        self.body = body;
        self
    }

    /// Set the raw body text without touching the parsed body.
    #[must_use]
    pub fn with_body_text(mut self, body_text: impl Into<String>) -> Self {
        self.body_text = Some(body_text.into());
        self
    }

    /// Set the body from the bytes received: parsed into
    /// [`HttpResponse::body`] when they are JSON, otherwise kept as
    /// (lossily UTF-8 decoded) text in [`HttpResponse::body_text`] with
    /// `body` Null. Either way the body is held once.
    #[must_use]
    pub fn with_raw_body(mut self, raw: Vec<u8>) -> Self {
        match serde_json::from_slice(&raw) {
            Ok(body) => {
                self.body = body;
                self.body_text = None;
            }
            Err(_) => {
                self.body = serde_json::Value::Null;
                self.body_text = Some(match String::from_utf8(raw) {
                    Ok(text) => text,
                    Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
                });
            }
        }
        self
    }

    /// The body as text: [`HttpResponse::body_text`] when present, else the
    /// JSON rendering of [`HttpResponse::body`].
    pub fn text(&self) -> std::borrow::Cow<'_, str> {
        match &self.body_text {
            Some(text) => std::borrow::Cow::Borrowed(text),
            None => std::borrow::Cow::Owned(self.body.to_string()),
        }
    }

    /// Check if the response status indicates success (2xx)
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    /// Check if the response status indicates a client error (4xx)
    pub fn is_client_error(&self) -> bool {
        (400..500).contains(&self.status)
    }

    /// Check if the response status indicates a server error (5xx)
    pub fn is_server_error(&self) -> bool {
        (500..600).contains(&self.status)
    }

    /// Try to deserialize the body into a specific type
    pub fn json<T: for<'de> Deserialize<'de>>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_value(self.body.clone())
    }
}

/// Percent-decode `segment` once, as bytes (malformed escapes stay literal).
fn percent_decode(segment: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(segment.len());
    let hex = |b: u8| (b as char).to_digit(16);
    let mut i = 0;
    while i < segment.len() {
        if segment[i] == b'%' && i + 2 < segment.len() {
            if let (Some(hi), Some(lo)) = (hex(segment[i + 1]), hex(segment[i + 2])) {
                // Two hex digits: at most 0xff.
                decoded.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        decoded.push(segment[i]);
        i += 1;
    }
    decoded
}

/// How many times a segment is percent-decoded when looking for escapes, so
/// double-encoded spellings (`%252e%252e`) are caught for servers that
/// decode more than once.
const DECODE_ROUNDS: usize = 3;

/// Whether a relative path has a segment that could leave the directory it
/// is resolved in, at any of a few rounds of percent-decoding: `.`/`..`
/// (also with servlet-style `;params`, `..;x`), an
/// encoded `/` or `\`, a control byte, or bytes that are not UTF-8
/// (overlong encodings such as `%c0%ae`). Only the path part (before any
/// `?` or `#`) is inspected.
pub(crate) fn has_escaping_segment(path: &str) -> bool {
    let end = path.find(['?', '#']).unwrap_or(path.len());
    path[..end].split(['/', '\\']).any(|segment| {
        let mut current = segment.as_bytes().to_vec();
        for _ in 0..DECODE_ROUNDS {
            let decoded = percent_decode(&current);
            // Servlet containers (Tomcat, Spring) drop `;params` from a
            // segment before resolving it, so `..;x` is `..` to them.
            let name = decoded.split(|&b| b == b';').next().unwrap_or_default();
            if name == b"."
                || name == b".."
                || decoded
                    .iter()
                    .any(|&b| matches!(b, b'/' | b'\\') || b.is_ascii_control())
                || std::str::from_utf8(&decoded).is_err()
            {
                return true;
            }
            if decoded == current {
                break;
            }
            current = decoded;
        }
        false
    })
}

/// Whether two URLs share scheme, credentials, host and port.
fn same_origin(a: &url::Url, b: &url::Url) -> bool {
    a.scheme() == b.scheme()
        && a.username() == b.username()
        && a.password() == b.password()
        && a.host_str() == b.host_str()
        && a.port_or_known_default() == b.port_or_known_default()
}

/// Whether `url` lies below `base` (whose path ends in `/`): the same
/// origin, a path under the base path, and no segment there that a server
/// could decode into an escape.
pub(crate) fn is_below(base: &url::Url, url: &url::Url) -> bool {
    same_origin(base, url)
        && url
            .path()
            .strip_prefix(base.path())
            .is_some_and(|rest| !has_escaping_segment(rest))
}

/// Which HTTP redirects a reqwest executor follows.
///
/// A redirect replays the request — headers included — at the new
/// location, so following one is a decision about where the request's
/// headers may go. Every executor in this crate makes it explicitly:
///
/// - [`RedirectPolicy::same_origin`] (the default for
///   `BlockingReqwestExecutor` and the streaming `AsyncReqwestExecutor`):
///   follow a redirect only while it stays on the original request's
///   scheme, host, port and credentials.
/// - [`RedirectPolicy::below`] (what `HttpClientStore::new` installs): follow
///   only redirects that land below a base URL, so a confined client never
///   sends its default headers outside it. A request that did not start
///   below the base (possible only with `with_any_origin`) may still follow
///   redirects on its own origin.
/// - [`RedirectPolicy::none`]: never follow.
///
/// A refused redirect is not an error: the 3xx response is returned as is.
/// At most [`RedirectPolicy::DEFAULT_MAX_HOPS`] redirects are followed
/// unless changed with [`RedirectPolicy::with_max_hops`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedirectPolicy {
    scope: RedirectScope,
    max_hops: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RedirectScope {
    None,
    SameOrigin,
    Below(url::Url),
}

impl RedirectPolicy {
    /// The default redirect chain length, matching reqwest's.
    pub const DEFAULT_MAX_HOPS: usize = 10;

    /// Never follow redirects; 3xx responses are returned as they are.
    pub fn none() -> Self {
        Self {
            scope: RedirectScope::None,
            max_hops: 0,
        }
    }

    /// Follow redirects that stay on the original request's origin.
    pub fn same_origin() -> Self {
        Self {
            scope: RedirectScope::SameOrigin,
            max_hops: Self::DEFAULT_MAX_HOPS,
        }
    }

    /// Follow redirects that land below `base` (treated as a directory: a
    /// missing trailing `/` is added), or that stay on the origin of a
    /// request which did not start below it.
    pub fn below(mut base: url::Url) -> Self {
        if !base.path().ends_with('/') {
            let directory = format!("{}/", base.path());
            base.set_path(&directory);
        }
        Self {
            scope: RedirectScope::Below(base),
            max_hops: Self::DEFAULT_MAX_HOPS,
        }
    }

    /// Follow at most `max_hops` redirects in one chain.
    #[must_use]
    pub fn with_max_hops(mut self, max_hops: usize) -> Self {
        self.max_hops = max_hops;
        self
    }

    /// Whether to follow a redirect to `next`, given the URLs already
    /// requested in this chain (`chain[0]` is the original request).
    ///
    /// Pure, so the decision is testable without a server.
    pub fn allows(&self, chain: &[url::Url], next: &url::Url) -> bool {
        let Some(original) = chain.first() else {
            return false;
        };
        if chain.len() > self.max_hops {
            return false;
        }
        match &self.scope {
            RedirectScope::None => false,
            RedirectScope::SameOrigin => same_origin(original, next),
            RedirectScope::Below(base) => {
                is_below(base, next) || (!is_below(base, original) && same_origin(original, next))
            }
        }
    }

    /// The equivalent reqwest policy.
    #[cfg(any(feature = "blocking", feature = "streaming"))]
    pub(crate) fn to_reqwest(&self) -> reqwest::redirect::Policy {
        if self.scope == RedirectScope::None {
            return reqwest::redirect::Policy::none();
        }
        let policy = self.clone();
        reqwest::redirect::Policy::custom(move |attempt| {
            if policy.allows(attempt.previous(), attempt.url()) {
                attempt.follow()
            } else {
                attempt.stop()
            }
        })
    }
}

impl Default for RedirectPolicy {
    fn default() -> Self {
        Self::same_origin()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> url::Url {
        url::Url::parse(s).unwrap()
    }

    #[test]
    fn same_origin_redirects_stay_on_the_original_origin() {
        let policy = RedirectPolicy::same_origin();
        let chain = [url("https://api.test/a")];
        assert!(policy.allows(&chain, &url("https://api.test/b")));
        assert!(policy.allows(&chain, &url("https://api.test:443/b")));
        for off in [
            "https://evil.test/b",
            "http://api.test/b",
            "https://api.test:8443/b",
            "https://user@api.test/b",
        ] {
            assert!(!policy.allows(&chain, &url(off)), "{off}");
        }
    }

    #[test]
    fn below_redirects_stay_below_the_base() {
        let policy = RedirectPolicy::below(url("https://api.test/v1"));
        let chain = [url("https://api.test/v1/users")];
        assert!(policy.allows(&chain, &url("https://api.test/v1/users/")));
        assert!(policy.allows(&chain, &url("https://api.test/v1/other")));
        for off in [
            "https://api.test/admin",
            "https://api.test/v1x",
            "https://api.test/v1/%2e%2e/admin",
            "https://api.test/v1/a%2f..%2fadmin",
            "https://api.test/v1/..;/admin",
            "https://api.test/v1/%2e%2e;/admin",
            "https://evil.test/v1/users",
            "http://api.test/v1/users",
        ] {
            assert!(!policy.allows(&chain, &url(off)), "{off}");
        }

        // A request that started outside the base (with_any_origin) may
        // follow redirects on its own origin, but not to a third one.
        let foreign = [url("https://other.test/x")];
        assert!(policy.allows(&foreign, &url("https://other.test/y")));
        assert!(!policy.allows(&foreign, &url("https://third.test/y")));
        assert!(policy.allows(&foreign, &url("https://api.test/v1/x")));
    }

    #[test]
    fn relative_locations_resolve_then_stay_below_the_base() {
        let policy = RedirectPolicy::below(url("https://api.test/v1"));
        let chain = [url("https://api.test/v1/users/7")];
        for (location, allowed) in [
            ("8", true),
            ("../other", true),
            ("../../admin", false),
            ("../../v1/x", true),
            ("%2e%2e/%2e%2e/admin", false),
            (".%2e/.%2E/admin", false),
            ("/v1/%2e%2e/admin", false),
            ("/v1/a/..%2fadmin", false),
            ("/v1/%252e%252e/admin", false),
            ("/v1/..;/admin", false),
            ("/v1/%2e%2e;/admin", false),
            ("//evil.test/v1/x", false),
            ("\\\\evil.test/v1/x", false),
            ("/v1/x?next=../../admin", true),
            ("/v1/x#../../admin", true),
            ("http://api.test/v1/x", false),
            ("https://api.test:8443/v1/x", false),
            ("https://api.test:443/v1/x", true),
            ("https://user:pw@api.test/v1/x", false),
            ("https://API.TEST/v1/x", true),
            ("https://api.test./v1/x", false),
            ("/V1/x", false),
            ("/v1", false),
            ("/v1/", true),
        ] {
            let next = chain[0].join(location).unwrap();
            assert_eq!(
                policy.allows(&chain, &next),
                allowed,
                "{location} -> {next}"
            );
        }
    }

    #[test]
    fn redirect_chains_are_bounded_and_none_follows_nothing() {
        let policy = RedirectPolicy::same_origin().with_max_hops(2);
        let next = url("https://api.test/n");
        let hop = url("https://api.test/h");
        assert!(policy.allows(std::slice::from_ref(&hop), &next));
        assert!(policy.allows(&[hop.clone(), hop.clone()], &next));
        assert!(!policy.allows(&[hop.clone(), hop.clone(), hop.clone()], &next));
        assert!(!policy.allows(&[], &next));
        assert_eq!(RedirectPolicy::default(), RedirectPolicy::same_origin());

        assert!(!RedirectPolicy::none().allows(&[hop], &next));
    }

    #[test]
    fn escaping_segments_are_found_in_every_spelling() {
        for escaping in [
            "..",
            "a/../b",
            ".%2e",
            "%2E%2e",
            "%252e%252e",
            "a%2fb",
            "a%5Cb",
            "a%252fb",
            "%c0%ae%c0%ae",
            "x/.%00.",
            "a\tb",
            "..;",
            "..;/admin",
            "%2e%2e;/admin",
            "a/.;x/b",
            "..%3b/admin",
        ] {
            assert!(has_escaping_segment(escaping), "{escaping}");
        }
        for fine in ["a;b", "..x;y", ";..", "v;1/x"] {
            assert!(!has_escaping_segment(fine), "{fine}");
        }
        for fine in ["a/b", "a%20b", "%E2%82%AC", "x?../..", "x#/../.."] {
            assert!(!has_escaping_segment(fine), "{fine}");
        }
    }

    /// `HttpResponse::FIELDS` is exactly the serialized field set of a
    /// fully populated response, and no field shadows a handle sub-path.
    #[cfg(feature = "blocking")]
    #[test]
    fn response_fields_match_the_serde_output() {
        let full = HttpResponse::new(200)
            .with_header("x", "y")
            .with_json_body(serde_json::json!({"a": 1}))
            .with_body_text("text");
        let serde_json::Value::Object(serialized) = serde_json::to_value(&full).unwrap() else {
            panic!("a response serializes as an object");
        };
        let mut serialized: Vec<&str> = serialized.keys().map(String::as_str).collect();
        let mut fields = HttpResponse::FIELDS.to_vec();
        serialized.sort_unstable();
        fields.sort_unstable();
        assert_eq!(serialized, fields);
        for handle_sub_path in ["request", "response", "wait"] {
            assert!(!HttpResponse::FIELDS.contains(&handle_sub_path));
        }
    }

    #[test]
    fn method_default_is_get() {
        let method = Method::default();
        assert_eq!(method, Method::GET);
    }

    #[test]
    fn method_to_http_method() {
        assert_eq!(http::Method::from(Method::GET), http::Method::GET);
        assert_eq!(http::Method::from(Method::POST), http::Method::POST);
        assert_eq!(http::Method::from(Method::PUT), http::Method::PUT);
        assert_eq!(http::Method::from(Method::DELETE), http::Method::DELETE);
        assert_eq!(http::Method::from(Method::PATCH), http::Method::PATCH);
        assert_eq!(http::Method::from(Method::HEAD), http::Method::HEAD);
        assert_eq!(http::Method::from(Method::OPTIONS), http::Method::OPTIONS);
        assert_eq!(http::Method::from(Method::CONNECT), http::Method::CONNECT);
        assert_eq!(http::Method::from(Method::TRACE), http::Method::TRACE);
    }

    #[test]
    fn http_method_to_method() {
        for method in [
            http::Method::GET,
            http::Method::POST,
            http::Method::PUT,
            http::Method::DELETE,
            http::Method::PATCH,
            http::Method::HEAD,
            http::Method::OPTIONS,
            http::Method::CONNECT,
            http::Method::TRACE,
        ] {
            let converted = Method::try_from(method.clone()).unwrap();
            assert_eq!(http::Method::from(converted), method);
        }
    }

    #[test]
    fn extension_methods_are_rejected_not_mapped_to_get() {
        let extension = http::Method::from_bytes(b"PURGE").unwrap();
        let error = Method::try_from(extension).unwrap_err();
        assert!(error.to_string().contains("PURGE"), "{error}");
    }

    #[test]
    fn request_urls_must_be_absolute_http_or_https() {
        assert!(HttpRequest::get("https://api.test/x").url().is_ok());
        assert!(HttpRequest::get("http://api.test/x").url().is_ok());

        for bad in ["not a url", "/x"] {
            let error = HttpRequest::get(bad).url().unwrap_err();
            assert!(matches!(error, crate::Error::UrlParse(_)), "{bad}: {error}");
        }
        for bad in ["ftp://api.test/f", "file:///etc/passwd"] {
            let error = HttpRequest::get(bad).url().unwrap_err();
            assert!(
                matches!(error, crate::Error::InvalidUrl { .. }),
                "{bad}: {error}"
            );
        }
    }

    #[test]
    fn http_request_new_sets_method_and_path() {
        let req = HttpRequest::new(Method::PATCH, "/items/1");
        assert_eq!(req.method, Method::PATCH);
        assert_eq!(req.path, "/items/1");
    }

    #[test]
    fn http_request_get() {
        let req = HttpRequest::get("/users");
        assert_eq!(req.method, Method::GET);
        assert_eq!(req.path, "/users");
    }

    #[test]
    fn http_request_post() {
        let req = HttpRequest::post("/users");
        assert_eq!(req.method, Method::POST);
        assert_eq!(req.path, "/users");
    }

    #[test]
    fn http_request_put() {
        let req = HttpRequest::put("/users/1");
        assert_eq!(req.method, Method::PUT);
        assert_eq!(req.path, "/users/1");
    }

    #[test]
    fn http_request_delete() {
        let req = HttpRequest::delete("/users/1");
        assert_eq!(req.method, Method::DELETE);
        assert_eq!(req.path, "/users/1");
    }

    #[test]
    fn http_request_with_body() {
        #[derive(Serialize)]
        struct User {
            name: String,
        }
        let req = HttpRequest::post("/users")
            .with_body(User {
                name: "Alice".to_string(),
            })
            .unwrap();
        assert_eq!(req.body, Some(serde_json::json!({"name": "Alice"})));
    }

    #[test]
    fn http_request_with_json_body() {
        let req = HttpRequest::post("/data").with_json_body(serde_json::json!({"key": "value"}));
        assert_eq!(req.body, Some(serde_json::json!({"key": "value"})));
    }

    #[test]
    fn http_request_with_header() {
        let req = HttpRequest::get("/api").with_header("Authorization", "Bearer token123");
        assert_eq!(
            req.headers.get("Authorization"),
            Some(&"Bearer token123".to_string())
        );
    }

    #[test]
    fn http_request_with_query() {
        let req = HttpRequest::get("/search")
            .with_query("q", "test")
            .with_query("page", "1");
        assert_eq!(req.query.get("q"), Some(&"test".to_string()));
        assert_eq!(req.query.get("page"), Some(&"1".to_string()));
    }

    #[test]
    fn http_request_default() {
        let req = HttpRequest::default();
        assert_eq!(req.method, Method::GET);
        assert_eq!(req.path, "");
        assert!(req.query.is_empty());
        assert!(req.headers.is_empty());
        assert!(req.body.is_none());
    }

    #[test]
    fn http_response_is_success() {
        let resp = HttpResponse {
            status: 200,
            status_text: "OK".to_string(),
            headers: HashMap::new(),
            body: serde_json::Value::Null,
            body_text: None,
        };
        assert!(resp.is_success());
        assert!(!resp.is_client_error());
        assert!(!resp.is_server_error());
    }

    #[test]
    fn http_response_is_client_error() {
        let resp = HttpResponse {
            status: 404,
            status_text: "Not Found".to_string(),
            headers: HashMap::new(),
            body: serde_json::Value::Null,
            body_text: None,
        };
        assert!(!resp.is_success());
        assert!(resp.is_client_error());
        assert!(!resp.is_server_error());
    }

    #[test]
    fn http_response_is_server_error() {
        let resp = HttpResponse {
            status: 500,
            status_text: "Internal Server Error".to_string(),
            headers: HashMap::new(),
            body: serde_json::Value::Null,
            body_text: None,
        };
        assert!(!resp.is_success());
        assert!(!resp.is_client_error());
        assert!(resp.is_server_error());
    }

    #[test]
    fn http_response_json() {
        #[derive(Deserialize, Debug, PartialEq)]
        struct User {
            name: String,
            age: u32,
        }
        let resp = HttpResponse {
            status: 200,
            status_text: "OK".to_string(),
            headers: HashMap::new(),
            body: serde_json::json!({"name": "Alice", "age": 30}),
            body_text: None,
        };
        let user: User = resp.json().unwrap();
        assert_eq!(
            user,
            User {
                name: "Alice".to_string(),
                age: 30
            }
        );
    }

    #[test]
    fn http_response_json_error() {
        let resp = HttpResponse::new(200).with_json_body(serde_json::json!("not an object"));
        assert!(resp.json::<HashMap<String, String>>().is_err());
    }

    #[test]
    fn method_serde_roundtrip() {
        let method = Method::POST;
        let json = serde_json::to_string(&method).unwrap();
        assert_eq!(json, "\"POST\"");
        let parsed: Method = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, Method::POST);
    }

    #[test]
    fn http_request_serde_roundtrip() {
        let req = HttpRequest::post("/api")
            .with_header("Content-Type", "application/json")
            .with_query("version", "2")
            .with_json_body(serde_json::json!({"data": 123}));

        let json = serde_json::to_string(&req).unwrap();
        let parsed: HttpRequest = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed.method, Method::POST);
        assert_eq!(parsed.path, "/api");
        assert_eq!(
            parsed.headers.get("Content-Type"),
            Some(&"application/json".to_string())
        );
        assert_eq!(parsed.query.get("version"), Some(&"2".to_string()));
        assert_eq!(parsed.body, Some(serde_json::json!({"data": 123})));
    }

    #[test]
    fn http_request_rejects_unknown_fields() {
        // The bug this guards: with every field defaulted and unknown keys
        // accepted, *any* map parsed as a request and `{"name": "Bob"}`
        // silently became `GET ""`.
        let err = serde_json::from_str::<HttpRequest>(r#"{"name":"Bob"}"#).unwrap_err();
        assert!(err.to_string().contains("name"), "{err}");

        let request: HttpRequest = serde_json::from_str(r#"{"method":"GET","path":"/x"}"#).unwrap();
        assert_eq!(request.method, Method::GET);
        assert_eq!(request.path, "/x");
    }

    #[test]
    fn http_response_new_uses_canonical_reason() {
        let ok = HttpResponse::new(200);
        assert_eq!(ok.status, 200);
        assert_eq!(ok.status_text, "OK");
        assert!(ok.body.is_null());
        assert!(ok.body_text.is_none());

        assert_eq!(HttpResponse::new(299).status_text, "Unknown");
    }

    #[test]
    fn http_response_builders() {
        let response = HttpResponse::new(201)
            .with_status_text("Created")
            .with_header("Location", "/users/1")
            .with_json_body(serde_json::json!({"id": 1}));

        assert_eq!(response.status_text, "Created");
        assert_eq!(
            response.headers.get("Location"),
            Some(&"/users/1".to_string())
        );
        assert_eq!(response.body, serde_json::json!({"id": 1}));
        // A JSON body is held once; the text is rendered on demand.
        assert!(response.body_text.is_none());
        assert_eq!(response.text(), r#"{"id":1}"#);

        let text_only = HttpResponse::new(200).with_body_text("plain");
        assert!(text_only.body.is_null());
        assert_eq!(text_only.body_text.as_deref(), Some("plain"));
        assert_eq!(text_only.text(), "plain");
    }

    #[test]
    fn a_raw_body_is_held_once() {
        let json = HttpResponse::new(200).with_raw_body(br#"{"a": 1}"#.to_vec());
        assert_eq!(json.body, serde_json::json!({"a": 1}));
        assert!(json.body_text.is_none());

        let text = HttpResponse::new(200).with_raw_body(b"plain text".to_vec());
        assert!(text.body.is_null());
        assert_eq!(text.body_text.as_deref(), Some("plain text"));

        let empty = HttpResponse::new(204).with_raw_body(Vec::new());
        assert!(empty.body.is_null());
        assert_eq!(empty.body_text.as_deref(), Some(""));

        let binary = HttpResponse::new(200).with_raw_body(vec![b'a', 0xff]);
        assert_eq!(binary.body_text.as_deref(), Some("a\u{fffd}"));
    }

    #[cfg(any(feature = "blocking", feature = "streaming"))]
    #[test]
    fn prepare_lowers_query_headers_and_body() {
        let prepared = HttpRequest::post("https://api.test/x")
            .with_query("q", "a b")
            .with_header("X-Custom", "1")
            .with_json_body(serde_json::json!({"k": 1}))
            .prepare()
            .unwrap();
        assert_eq!(prepared.method, http::Method::POST);
        assert_eq!(prepared.url.as_str(), "https://api.test/x?q=a+b");
        assert_eq!(prepared.headers["x-custom"], "1");
        assert_eq!(prepared.headers["content-type"], "application/json");
        assert_eq!(prepared.body.as_deref(), Some(&br#"{"k":1}"#[..]));

        // An explicit content type is kept; no query adds no `?`.
        let prepared = HttpRequest::put("https://api.test/x")
            .with_header("Content-Type", "application/merge-patch+json")
            .with_json_body(serde_json::json!({}))
            .prepare()
            .unwrap();
        assert_eq!(prepared.url.as_str(), "https://api.test/x");
        assert_eq!(
            prepared.headers["content-type"],
            "application/merge-patch+json"
        );

        let error = HttpRequest::get("https://api.test/x")
            .with_header("bad name", "v")
            .prepare()
            .err()
            .unwrap();
        assert!(
            matches!(error, crate::Error::InvalidHeaderName(_)),
            "{error}"
        );
        let error = HttpRequest::get("https://api.test/x")
            .with_header("X", "bad\nvalue")
            .prepare()
            .err()
            .unwrap();
        assert!(
            matches!(error, crate::Error::InvalidHeaderValue(_)),
            "{error}"
        );
        assert!(HttpRequest::get("/relative").prepare().is_err());
    }

    #[cfg(any(feature = "blocking", feature = "streaming"))]
    #[test]
    fn prepare_refuses_header_names_that_differ_only_in_case() {
        let error = HttpRequest::get("https://api.test/x")
            .with_header("authorization", "Bearer a")
            .with_header("Authorization", "Bearer b")
            .prepare()
            .err()
            .unwrap();
        assert!(
            matches!(&error, crate::Error::DuplicateHeader { name } if name == "authorization"),
            "{error}"
        );
        let core: structfs_core_store::Error = error.into();
        assert!(
            matches!(core, structfs_core_store::Error::InvalidArgument { .. }),
            "{core}"
        );
    }
}
