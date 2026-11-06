# structfs-http

HTTP stores for StructFS.

## Stores

### HttpBrokerStore

Synchronous HTTP broker - write queues a request, read from handle executes it:

```rust
use structfs_http::{HttpBrokerStore, HttpRequest};
use structfs_core_store::{Reader, Writer, Record, path};
use structfs_serde_store::to_value;

let mut broker = HttpBrokerStore::with_default_timeout()?;

// Queue a request
let request = HttpRequest::get("https://api.example.com/users/1")
    .with_header("Authorization", "Bearer token");
let handle = broker.write(&path!(""), Record::parsed(to_value(&request)?))?;
// handle = "outstanding/0"

// Execute by reading
let record = broker.read(&handle)?.unwrap();
```

### BackgroundHttpBrokerStore

HTTP broker whose requests execute on background threads. The store itself
is synchronous — it implements `Reader`/`Writer`, not the async traits —
which is why it is named *background* rather than *async*:

```rust
use structfs_http::BackgroundHttpBrokerStore;

let mut broker = BackgroundHttpBrokerStore::with_default_timeout()?;

// Queue request (starts executing immediately)
let handle = broker.write(&path!(""), Record::parsed(to_value(&request)?))?;

// Check status
let status = broker.read(&handle)?;

// Get response when ready, or park until it is
let response = broker.read(&handle.join(&path!("response")))?;
let response = broker.read(&handle.join(&path!("response/wait")))?;
```

### Limits

Both brokers are bounded by `BrokerLimits`:

| Limit | Default | Past it |
|-------|---------|---------|
| `max_handles` | 256 live handles | queuing is `Overloaded` until a handle is released |
| `max_in_flight` (background broker) | 16 executing requests | further requests wait for a slot, without a thread |

```rust
use structfs_http::{BrokerLimits, HttpBrokerStore, BackgroundHttpBrokerStore};

let limits = BrokerLimits::default().with_max_handles(64).with_max_in_flight(4);
let sync = HttpBrokerStore::with_limits(executor, limits);
let background = BackgroundHttpBrokerStore::with_limits(executor, timeout, limits)?;
```

Background requests run on the broker's own runtime's blocking pool.
Releasing a handle (`write outstanding/{id} null`) abandons its request and
returns at once: a request still waiting for a slot never runs, and one
already executing finishes in the background (its blocking call cannot be
interrupted; the executor's timeout bounds it) with its result discarded.
Dropping the broker does not wait for executing requests either. An
executor that panics fails its request (`state: failed`, the panic message
as `error`) instead of leaving it pending.

The brokers are unconfined — a request names any URL — and add no headers
of their own; their default executor follows only same-origin redirects
(`RedirectPolicy::same_origin`), so a request's own headers are never
replayed to a host it did not name.

### The broker surface

Both brokers serve the same read-consistent tree: every key a node lists
reads back at its own path, and every link resolves.

| Path | Reads as |
|------|----------|
| (root, empty path) | Links to `outstanding`, `queue`, `meta`, `docs` |
| `docs[/...]` | The broker's documentation, navigable (`docs/title`) |
| `queue[/...]` | The queue action's schema, the same node as `meta/queue` |
| `outstanding[/items/...]` | `{items: [links]}`; listing keys navigate (`outstanding/items/0`) |
| `meta` | Links to `meta/queue` and `meta/outstanding` |
| `meta/outstanding/{id}` | `state` inline, a data link for `request`, and links to the `response`, `wait` (background only) and `delete` entries below it |
| `meta/outstanding/{id}/{entry}` | `state`, the `request` link, a description of how to read `response`/`wait`, and the `delete` action schema |

Handles are part of the same tree. On the sync broker `outstanding/{id}` is
the response, and its fields navigate beneath it (`outstanding/{id}/status`,
`outstanding/{id}/body/...`, like `outstanding/{id}/response/...`); the
first such read executes the request and every later one serves the cached
outcome, while an unknown sub-path is `InvalidArgument` before anything is
sent. On the background broker `outstanding/{id}` is the status snapshot,
whose `state` and `error` fields read back and whose links resolve.

A name under `outstanding` or `meta/outstanding` that is neither a listing
key nor an id in canonical decimal spelling (`abc`, `05`) is
`InvalidArgument`; an unknown id reads as absent. `meta` never links to
`response` data directly: it reads absent while a background request is
pending, and reading it on the sync broker executes the request.

### HttpClientStore

HTTP client with a fixed base URL:

```rust
use structfs_http::HttpClientStore;

let mut client = HttpClientStore::new("https://api.example.com")?;

// GET /users/123
let record = client.read(&path!("users/123"))?;

// POST a value as the body. At the root, a map with a `method` or `path`
// key is instead a request spec, executed as written — and rejected with
// InvalidArgument if it does not parse (a typo is never POSTed). Any other
// value, including `{}`, is POSTed to the base URL. To POST a body that has
// its own `method` or `path` field, wrap it:
// {"method": "POST", "body": {"path": "/a", "name": "x"}}.
client.write(&path!("users"), Record::parsed(to_value(&data)?))?;

// DELETE /users/123 (Null is deletion; a 404 counts as deleted)
client.write(&path!("users/123"), Record::parsed(Value::Null))?;
```

The base URL names a directory: `https://api.example.com/v1` and
`https://api.example.com/v1/` both resolve `users` to `/v1/users`. Every
request stays below it, so default headers (`with_default_header`, e.g. an
`Authorization` token) never leave it. A request path that would — an
absolute URL (even on the same origin), a scheme-relative `//host` or
`\\host`, a `.`/`..` segment in any spelling (`%2e%2e`), or a segment with
an encoded `/` or `\` (`%2f`, `%5c`) — is `InvalidArgument` before anything
is sent. A single leading `/` means the base (`/users` is `users`). A base
URL that is not http(s), or carries a query or fragment, is refused.

Control characters in a path (URL parsing would drop a tab, turning `.\t.`
into `..`) are refused too. So are a `Host` or `:authority` header and the
hop-by-hop headers (`Connection`, `Keep-Alive`, `Proxy-Connection`, `TE`,
`Trailer`, `Transfer-Encoding`, `Upgrade`), from a request or from
`with_default_header` (a forbidden default fails every request).

Redirects are confined as well: `HttpClientStore::new` builds its executor
with `RedirectPolicy::below(base)`, so a redirect that would leave the base
— to another origin, or elsewhere on the same one — is not followed and its
3xx is reported as a status error. (reqwest's default would follow ten hops
anywhere, stripping only `Authorization`/`Cookie`-style headers, so a custom
`X-Api-Key` default would follow.) A store built `with_executor` uses that
executor's policy.

`with_any_origin()` opts into absolute and escaping URLs, resolved by
ordinary URL rules, and lifts the header checks; default headers are then
attached only to requests that still land below the base URL, and a request
that starts below the base is never redirected out of it.

## The execution seam

Every blocking store sends its requests through one trait:

```rust
pub trait BlockingHttpExecutor: Send + Sync {
    fn execute(&self, request: &HttpRequest) -> Result<HttpResponse, Error>;
}
```

`BlockingReqwestExecutor` is the production implementation and reuses a
single pooled client. Pass your own to `with_executor` to test without a
network or to supply a different transport. The async, streaming counterpart
is `streaming::AsyncHttpExecutor`. Both reqwest executors build requests
with one shared builder, so they validate the same things (URL, header
names and values) at the same time — when `execute` is called, before any
I/O — and fail with the same `InvalidArgument` errors.

`BlockingReqwestExecutor` buffers at most `executor::DEFAULT_MAX_BODY_BYTES`
(16 MiB) of response body; change it with `with_max_body_bytes`. The limit
is enforced while reading — a `Content-Length` over it fails before the body
is read, and an undeclared body stops one byte past it — as `ResourceLimit`
(`Error::BodyTooLarge`).

Both reqwest executors take an explicit `RedirectPolicy` (`none`,
`same_origin` — the default — or `below(base)`, each with at most
`DEFAULT_MAX_HOPS` = 10 hops): `BlockingReqwestExecutor::with_redirect_policy`
and `AsyncReqwestExecutor::with_redirect_policy`. A redirect the policy
refuses is not an error; its 3xx is the response. `RedirectPolicy::allows`
is the pure decision, testable without a server.

## Runtime constraints

- Building a blocking reqwest client **panics inside a Tokio runtime**.
  Construct `HttpBrokerStore`, `HttpClientStore` and the default
  `BackgroundHttpBrokerStore` off the runtime, or supply your own executor.
- `BackgroundHttpBrokerStore` **owns a small Tokio runtime** and drives its
  handle store with `block_on`, so it must not be called from inside another
  runtime either. Call it from ordinary or blocking threads.

## Errors

HTTP failures reach store callers as typed `structfs_core_store::Error`
variants rather than strings: timeouts are `DeadlineExceeded`; a connection
the peer *refused or reset* is `Overloaded` (retryable); 401/403 are
`PermissionDenied`; malformed, relative or non-http(s) URLs and bad methods
are `InvalidArgument`; and a 404 on a write is `NotFound` for the store path.
Other connect failures — DNS resolution, TLS handshake, certificate errors —
are not treated as transient and stay `Store` with their message. A 404 on a
*read* is `Ok(None)`, per the `Reader::read` contract. The full table is on
the `error` module. Status-to-error mapping applies only to `HttpClientStore`;
the brokers return non-2xx responses as ordinary `Ok` `HttpResponse` values.

Response headers (on `HttpResponse` and `StreamingResponse`) are a
single-valued map: a repeated header such as `Set-Cookie` collapses to the
last value received.

## Types

### HttpRequest

```rust
pub struct HttpRequest {
    pub method: Method,           // GET, POST, PUT, DELETE, CONNECT, TRACE, …
    pub path: String,             // URL or path
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Option<serde_json::Value>,
}

// Builder pattern (the type is #[non_exhaustive]: build, don't struct-literal)
let req = HttpRequest::post("https://api.example.com/data")
    .with_header("Content-Type", "application/json")
    .with_query("version", "2")
    .with_body(&data)?;
```

### HttpResponse

```rust
pub struct HttpResponse {
    pub status: u16,
    pub status_text: String,
    pub headers: HashMap<String, String>,
    pub body: serde_json::Value,         // the body, when it is JSON (else Null)
    pub body_text: Option<String>,       // the body, only when it is not JSON
}

let response = HttpResponse::new(201)          // canonical reason phrase
    .with_header("Location", "/users/1")
    .with_json_body(serde_json::json!({"id": 1}));

// The body is held once; `text()` renders it either way.
assert_eq!(response.text(), r#"{"id":1}"#);

// Helper methods
response.is_success();      // 2xx
response.is_client_error(); // 4xx
response.is_server_error(); // 5xx
```

## Features

- `blocking` (default): the three stores above plus
  `BlockingReqwestExecutor`, over reqwest's blocking client.
- `streaming`: `streaming::AsyncReqwestExecutor` — an incremental,
  pull-based response body (see "Incremental responses" below).

## Portable types

`default-features = false` exposes HTTP request/response/status types and portable
errors. The default `blocking` feature adds native HTTP stores,
`BlockingReqwestExecutor`, and native executor dependencies. Keep it behind
target-specific dependencies in browser-shared code. See the
[platform matrix](../../docs/platforms.md).

## Incremental responses

Enable `streaming` for `streaming::AsyncReqwestExecutor`. It implements
`AsyncHttpExecutor`, returning status/headers before a pull-based `ByteStream`.
No `reqwest` or `http` type appears in a public signature: `StreamingResponse`
reports the same `u16` status and `HashMap` headers as `HttpResponse`.
Dropping the response abandons the body; `read_limited` explicitly buffers at most
a configured byte count, useful for bounded error responses. Streamed bodies are
unbounded by default (streams are long-lived); `with_max_body_bytes` caps the
total, failing a declared oversized body at the head and an undeclared one at
the chunk that crosses the cap (`ResourceLimit`). Query parameters, headers,
method and optional JSON body are forwarded.

`sse::SseFramer` is independently available without native HTTP. It handles chunk
and UTF-8 boundaries, multiline data, CRLF/LF/CR and comments with a configured
frame limit, and skips a UTF-8 byte order mark at the very start of the stream
(even split across chunks). EOF emits pending data. Errors are terminal but completed frames
before a later error remain in output order. It has no provider dialect or
reconnection policy. Budget output queues separately from per-frame retention.
