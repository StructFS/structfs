//! Direct HTTP client store: read is GET, write is POST.

use collection_literals::btree;

use structfs_core_store::{Error, NoCodec, Path, PathComponent, Reader, Record, Value, Writer};
use structfs_serde_store::to_value;

use crate::broker_common::DOCS_PATH;
use crate::executor::{BlockingHttpExecutor, BlockingReqwestExecutor, DEFAULT_TIMEOUT};
use crate::types::{
    has_escaping_segment, is_below, HttpRequest, HttpResponse, Method, RedirectPolicy,
};

/// Generate documentation for the HTTP client store.
fn http_client_docs() -> Value {
    Value::Map(btree! {
        "title".into() => Value::String("HTTP Client Store".into()),
        "description".into() => Value::String("Direct HTTP client with a base URL. Read = GET, Write = POST, Write null = DELETE. Requests stay below the base URL.".into()),
        "paths".into() => Value::Map(btree! {
            "read /<path>".into() => Value::String("GET request to base_url/<path>; a JSON body reads as its value, any other body as a string. Each component names one URL segment: spell a name such as items.json by its PathComponent::encode form".into()),
            "write /<path> <json>".into() => Value::String("POST request to base_url/<path>".into()),
            "write /<path> null".into() => Value::String("DELETE request to base_url/<path> (a 404 counts as deleted)".into()),
            "write / <HttpRequest>".into() => Value::String("Execute arbitrary request".into()),
            "write / <other json>".into() => Value::String("POST the value as the body of base_url; a map with a `method` or `path` key is treated as an HttpRequest instead".into()),
        }),
        "example".into() => Value::Array(vec![
            Value::String("# Mount at /api with base URL".into()),
            Value::String("write /ctx/mounts/api {\"type\": \"http\", \"url\": \"https://api.example.com\"}".into()),
            Value::String("read /api/users  # GET https://api.example.com/users".into()),
            Value::String("write /api/users {\"name\": \"Alice\"}  # POST with body".into()),
        ]),
    })
}

/// HTTP client store for direct requests.
///
/// Maps read/write operations to GET/POST requests against a base URL.
/// Generic over the HTTP executor to allow mocking in tests.
///
/// # Root writes
///
/// `write /` accepts *either* a full [`HttpRequest`] or an arbitrary value
/// to POST as the body, told apart structurally:
///
/// - A map with a `method` or `path` key **is a request**. It must then
///   parse as an [`HttpRequest`] (strictly: unknown fields, a lowercase or
///   unknown method, or a wrongly typed field are all rejected) or the write
///   fails with `InvalidArgument` — a typo'd request is never POSTed as a
///   body. A missing `method` defaults to `GET`, so `{"path": "x"}` is
///   `GET <base>/x`.
/// - Anything else is POSTed to the base URL as the body: `{"name": "Bob"}`,
///   scalars, arrays, and the empty map `{}` (which POSTs `{}`).
///
/// To POST a body that itself has a `method` or `path` field to the base
/// URL, wrap it in an explicit request:
/// `{"method": "POST", "body": {"path": "/a", "name": "x"}}`.
///
/// Previously every map parsed as a request, so `{"name": "Bob"}` silently
/// sent `GET <base>`.
///
/// Writing `Null` to a path sends `DELETE` (the Null-as-deletion
/// convention); a `404` answer counts as already deleted.
///
/// # Path components
///
/// Each store path component addresses one URL segment by name, under the
/// key-addressing rule: a name that is not a plain component
/// (`items.json`, `my-resource`) is spelled `PathComponent::encode(name)`
/// in the store path and sent as the decoded name, percent-encoded as one
/// segment. A component that is the encoding of no name is
/// `InvalidArgument`, as is a name of `.` or `..` or one holding a
/// separator (it would not stay one segment).
///
/// ```
/// use structfs_core_store::{Path, PathComponent};
///
/// // GET <base>/files/items.json
/// let path = Path::parse("files").unwrap().child(PathComponent::encode("items.json"));
/// # let _ = path;
/// ```
///
/// # Confinement to the base URL
///
/// The base URL names a directory: `https://api.test/v1` and
/// `https://api.test/v1/` both resolve `users` to `https://api.test/v1/users`.
/// Every request — a store path or the `path` of a root-written request —
/// is resolved *below* it, and default headers (an `Authorization` token,
/// say) are only ever sent there. A request path that would leave it is
/// refused with `InvalidArgument` before anything is sent:
///
/// - an absolute URL (`https://other.test/x`, or even one on the base's own
///   origin — paths are relative);
/// - a scheme-relative one (`//other.test/x`, `\\other.test`);
/// - any `.` or `..` segment, percent-encoded spellings (`%2e%2e`)
///   included, and any segment holding an encoded slash (`%2f`, `%5c`).
///
/// - any control character (URL parsing would silently drop a tab, so
///   `.\t.` would become `..`).
///
/// A single leading `/` is allowed and means the base itself (`/users`
/// is `users`).
///
/// Headers are confined too: a `Host` or `:authority` header, or a
/// hop-by-hop header (`Connection`, `Keep-Alive`, `Proxy-Connection`, `TE`,
/// `Trailer`, `Transfer-Encoding`, `Upgrade`), is refused with
/// `InvalidArgument`, whether it comes with the request or from
/// [`HttpClientStore::with_default_header`] (a forbidden default header
/// fails every request).
///
/// Redirects are confined by the executor: [`HttpClientStore::new`]
/// installs [`RedirectPolicy::below`] for the base URL, so a redirect that
/// would leave it — to another origin, or elsewhere on the same one — is
/// not followed, and the 3xx comes back as a status error. An executor
/// passed to [`HttpClientStore::with_executor`] brings its own policy.
///
/// [`HttpClientStore::with_any_origin`] opts into absolute and escaping
/// URLs, resolved by ordinary URL rules, and lifts the header checks;
/// default headers are then attached only to requests that still land
/// below the base URL, and the redirect policy still refuses to carry a
/// request from below the base to anywhere outside it.
///
/// # Runtime constraint
///
/// The default executor builds a blocking reqwest client, which **panics
/// when constructed inside a Tokio runtime**. Build this store on an
/// ordinary thread, or supply your own executor with
/// [`HttpClientStore::with_executor`].
///
/// # Examples
///
/// ```no_run
/// use structfs_core_store::{path, Reader};
/// use structfs_http::HttpClientStore;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let mut client = HttpClientStore::new("https://api.example.com")?;
///
/// // GET https://api.example.com/users/123
/// let record = client.read(&path!("users/123"))?;
/// # Ok(())
/// # }
/// ```
pub struct HttpClientStore<E: BlockingHttpExecutor = BlockingReqwestExecutor> {
    executor: E,
    /// http(s), no query or fragment, path ending in `/`.
    base_url: url::Url,
    default_headers: std::collections::HashMap<String, String>,
    any_origin: bool,
}

impl HttpClientStore<BlockingReqwestExecutor> {
    /// Create a new HTTP client store with the given base URL.
    ///
    /// # Panics
    ///
    /// Panics if called from within a Tokio runtime; see the type docs.
    ///
    /// The executor follows redirects only below the base URL
    /// ([`RedirectPolicy::below`]); any other 3xx is returned as the
    /// response, which a read or write reports as a status error.
    pub fn new(base_url: &str) -> Result<Self, crate::Error> {
        let base = parse_base(base_url)?;
        let executor = BlockingReqwestExecutor::with_redirect_policy(
            DEFAULT_TIMEOUT,
            RedirectPolicy::below(base.clone()),
        )?;
        Ok(Self {
            executor,
            base_url: base,
            default_headers: std::collections::HashMap::new(),
            any_origin: false,
        })
    }
}

/// Parse and normalize a base URL: http(s) only, no query or fragment, and
/// a path that names a directory (a trailing `/` is added if missing).
fn parse_base(base_url: &str) -> Result<url::Url, crate::Error> {
    let mut url = url::Url::parse(base_url)?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(crate::Error::InvalidUrl {
            message: format!("base URL '{base_url}' must be http or https"),
        });
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(crate::Error::InvalidUrl {
            message: format!("base URL '{base_url}' must not carry a query or fragment"),
        });
    }
    if !url.path().ends_with('/') {
        let directory = format!("{}/", url.path());
        url.set_path(&directory);
    }
    Ok(url)
}

/// A refused request path, as `InvalidArgument` at the store boundary.
fn escapes(path: &str, why: &str) -> crate::Error {
    crate::Error::InvalidUrl {
        message: format!(
            "request path '{path}' {why}; requests must stay below the base URL \
             (see HttpClientStore::with_any_origin)"
        ),
    }
}

/// Headers a confined client refuses, from a request or as defaults: `Host`
/// (and the HTTP/2 `:authority` pseudo-header) would aim the request at
/// another virtual host behind the base, and hop-by-hop headers belong to
/// the transport, not the caller.
const FORBIDDEN_HEADERS: &[&str] = &[
    "host",
    ":authority",
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// Refuse a header a confined client must not send.
fn check_header(name: &str) -> Result<(), crate::Error> {
    if FORBIDDEN_HEADERS
        .iter()
        .any(|forbidden| name.trim().eq_ignore_ascii_case(forbidden))
    {
        return Err(crate::Error::InvalidUrl {
            message: format!(
                "header '{name}' is not allowed on a confined HTTP client: Host and \
                 hop-by-hop headers are set by the transport (see \
                 HttpClientStore::with_any_origin)"
            ),
        });
    }
    Ok(())
}

impl<E: BlockingHttpExecutor> HttpClientStore<E> {
    /// Create a new HTTP client store with a custom executor.
    ///
    /// This is also how tests substitute a mock executor. The base URL is
    /// normalized to a directory; one that is not http(s), or carries a
    /// query or fragment, is refused.
    pub fn with_executor(base_url: &str, executor: E) -> Result<Self, crate::Error> {
        Ok(Self {
            executor,
            base_url: parse_base(base_url)?,
            default_headers: std::collections::HashMap::new(),
            any_origin: false,
        })
    }

    /// Add a default header that will be sent with every request that
    /// lands below the base URL — never to another origin or path.
    ///
    /// Header names ignore case: a later default replaces an earlier one
    /// whose name differs only in case, and a request's own header of the
    /// same name, in any case, takes precedence over the default.
    #[must_use]
    pub fn with_default_header(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> Self {
        let name = name.into();
        self.default_headers
            .retain(|existing, _| !existing.eq_ignore_ascii_case(&name));
        self.default_headers.insert(name, value.into());
        self
    }

    /// Allow request paths that leave the base URL: absolute and
    /// scheme-relative URLs and dot segments, resolved by ordinary URL
    /// rules, and allow `Host` and hop-by-hop headers. Default headers are
    /// still attached only to requests that land below the base URL.
    #[must_use]
    pub fn with_any_origin(mut self) -> Self {
        self.any_origin = true;
        self
    }

    /// The normalized base URL (its path always ends in `/`).
    pub fn base_url(&self) -> &url::Url {
        &self.base_url
    }

    /// Whether `url` lies below the base URL: same scheme, credentials,
    /// host and port, a path under the base path, and no segment there that
    /// a server could decode into an escape.
    fn is_below_base(&self, url: &url::Url) -> bool {
        is_below(&self.base_url, url)
    }

    /// Resolve a request path against the base URL, returning the URL and
    /// whether default headers may go with it.
    fn resolve(&self, path: &str) -> Result<(url::Url, bool), crate::Error> {
        if self.any_origin {
            let url = self.base_url.join(path)?;
            let below = self.is_below_base(&url);
            return Ok((url, below));
        }

        // URL parsing silently drops tabs and newlines (`.\t.` is `..`) and
        // trims control characters; refuse them rather than reason about it.
        if path.chars().any(char::is_control) {
            return Err(escapes(path, "contains a control character"));
        }
        // One leading separator means the base itself.
        let relative = path.strip_prefix(['/', '\\']).unwrap_or(path);
        if relative.starts_with(['/', '\\']) {
            return Err(escapes(path, "is a scheme-relative URL"));
        }
        if url::Url::parse(relative).is_ok_and(|url| matches!(url.scheme(), "http" | "https")) {
            return Err(escapes(path, "is an absolute URL"));
        }
        if has_escaping_segment(relative) {
            return Err(escapes(path, "has a dot segment or an encoded separator"));
        }
        // `./` keeps a first segment such as `a:b` from parsing as a scheme.
        let url = self.base_url.join(&format!("./{relative}"))?;
        if !self.is_below_base(&url) {
            return Err(escapes(path, "resolves outside the base URL"));
        }
        Ok((url, true))
    }

    /// Build a full request: resolve its path below the base URL and add
    /// the default headers (request headers take precedence) if it lands
    /// there.
    fn build_request(&self, mut request: HttpRequest) -> Result<HttpRequest, crate::Error> {
        let (url, below_base) = self.resolve(&request.path)?;
        request.path = url.to_string();

        if !self.any_origin {
            for name in request.headers.keys().chain(self.default_headers.keys()) {
                check_header(name)?;
            }
        }

        if below_base {
            for (name, value) in &self.default_headers {
                // Header names ignore case: a caller's `authorization`
                // overrides a default `Authorization`.
                if !request
                    .headers
                    .keys()
                    .any(|own| own.eq_ignore_ascii_case(name))
                {
                    request.headers.insert(name.clone(), value.clone());
                }
            }
        }

        Ok(request)
    }

    /// Perform a GET request and return the response
    pub fn get(&self, path: &Path) -> Result<HttpResponse, crate::Error> {
        let full_request = self.build_request(HttpRequest::new(Method::GET, url_path(path)?))?;
        self.executor.execute(&full_request)
    }

    /// Execute a request after resolving it against the base URL.
    fn execute(&self, request: HttpRequest) -> Result<HttpResponse, Error> {
        let full_request = self.build_request(request)?;
        Ok(self.executor.execute(&full_request)?)
    }

    /// POST `value` as a JSON body to `path`.
    fn post_value(&self, path: String, value: Value) -> Result<HttpResponse, Error> {
        let json_value = structfs_serde_store::value_to_json(value)?;
        let mut request = HttpRequest::new(Method::POST, path);
        request.body = Some(json_value);
        self.execute(request)
    }
}

/// The URL path a store path addresses, relative to the base URL.
///
/// Each component is the address of one name (`PathComponent::key_of`
/// inverts `PathComponent::encode`), so `items.json` — not a valid
/// component — is reached through its encoded spelling and sent as the
/// segment `items.json`. Each name is percent-encoded as one URL segment;
/// a name that is `.` or `..`, or holds a `/` or `\`, would not stay one
/// segment and is refused when the path is resolved (and here, for the
/// dot names URL encoding would drop).
fn url_path(path: &Path) -> Result<String, crate::Error> {
    let mut names = Vec::with_capacity(path.len());
    for component in path.iter() {
        let name = PathComponent::key_of(component).ok_or_else(|| crate::Error::InvalidUrl {
            message: format!("path component '{component}' is the encoding of no name"),
        })?;
        if name == "." || name == ".." {
            return Err(escapes(&path.to_string(), "has a dot segment"));
        }
        names.push(name);
    }
    let mut url = url::Url::parse("http://segments.invalid/").expect("a valid URL");
    url.path_segments_mut()
        .expect("an http URL has path segments")
        .clear()
        .extend(names.iter().map(|name| name.as_ref()));
    let encoded = url.path();
    Ok(encoded.strip_prefix('/').unwrap_or(encoded).to_owned())
}

/// Whether a root write is a request specification rather than a body.
///
/// The rule is structural and deliberately simple: a map with a `method` or
/// `path` key is a request. Everything else — including the empty map `{}` —
/// is a value to POST.
fn is_request_spec(value: &Value) -> bool {
    matches!(value, Value::Map(map) if map.contains_key("method") || map.contains_key("path"))
}

/// Turn a non-success response into a typed error carrying the store path.
fn status_error(path: &Path, response: HttpResponse) -> Error {
    crate::Error::status_at(
        path.clone(),
        response.status,
        response.status_text.clone(),
        response.text(),
    )
    .into()
}

impl<E: BlockingHttpExecutor> Reader for HttpClientStore<E> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        // docs[/...] navigates the documentation node.
        if !from.is_empty() && &from[0] == DOCS_PATH {
            return Ok(http_client_docs()
                .get(&from.slice(1, from.len()))
                .cloned()
                .map(Record::parsed));
        }

        let response = self.get(from)?;

        // A missing resource is `Ok(None)`, per the `Reader::read` contract.
        if response.status == 404 {
            return Ok(None);
        }

        if !response.is_success() {
            return Err(status_error(from, response));
        }

        // A JSON body reads as its value; any other body (text/plain,
        // HTML) reads as its text, never as Null.
        let value = match response.body_text {
            Some(text) => Value::String(text),
            None => to_value(&response.body)
                .map_err(|e| Error::encode(structfs_core_store::Format::JSON, e.to_string()))?,
        };

        Ok(Some(Record::parsed(value)))
    }
}

impl<E: BlockingHttpExecutor> Writer for HttpClientStore<E> {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        let value = data.into_value(&NoCodec)?;

        // Null deletes, per the store convention; a resource that is
        // already gone is deleted.
        if value == Value::Null {
            let response = self.execute(HttpRequest::new(Method::DELETE, url_path(to)?))?;
            if !response.is_success() && response.status != 404 {
                return Err(status_error(to, response));
            }
            return Ok(to.clone());
        }

        let response = if to.is_empty() {
            if is_request_spec(&value) {
                // It claims to be a request; a malformed one is the
                // caller's mistake, never a body to POST.
                let request: HttpRequest =
                    structfs_serde_store::from_value(value).map_err(|e| {
                        Error::invalid_argument(format!(
                            "root write names `method` or `path` but is not a valid HttpRequest: {e}"
                        ))
                    })?;
                self.execute(request)?
            } else {
                self.post_value(String::new(), value)?
            }
        } else {
            self.post_value(url_path(to)?, value)?
        };

        if !response.is_success() {
            return Err(status_error(to, response));
        }

        Ok(to.clone())
    }
}

#[cfg(test)]
#[path = "client_store_tests.rs"]
mod tests;
