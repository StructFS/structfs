//! Pieces shared by the two HTTP brokers.
//!
//! [`crate::HttpBrokerStore`] and [`crate::BackgroundHttpBrokerStore`] serve
//! the same surface — a root of references, a `docs` lens, a `meta` lens and
//! an `outstanding/{id}` collection — over different execution models. The
//! surface lives here once; each broker supplies only its handle ids and a
//! per-handle [`HandleMeta`] snapshot.

use collection_literals::btree;

use structfs_core_store::{Error, Path, PathComponent, Record, Reference, Value};

pub(crate) const OUTSTANDING_PREFIX: &str = "outstanding";
pub(crate) const DOCS_PATH: &str = "docs";
const META_PATH: &str = "meta";
const QUEUE_PATH: &str = "queue";

pub(crate) type RequestId = u64;

/// Bounds on a broker's resource use.
///
/// `#[non_exhaustive]`: start from [`BrokerLimits::default`] and narrow it
/// with the `with_*` setters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BrokerLimits {
    /// Live handles at once. A queue write past this fails with
    /// `Overloaded` until a handle is released. Default: 256.
    pub max_handles: usize,
    /// Requests executing at once (the background broker; the blocking
    /// broker executes on the reading thread). Further requests queue
    /// without a thread until a slot frees. Default: 16.
    pub max_in_flight: usize,
}

impl BrokerLimits {
    /// The default live-handle cap.
    pub const DEFAULT_MAX_HANDLES: usize = 256;
    /// The default concurrent-execution cap.
    pub const DEFAULT_MAX_IN_FLIGHT: usize = 16;

    /// Cap live handles at `max_handles`.
    #[must_use]
    pub fn with_max_handles(mut self, max_handles: usize) -> Self {
        self.max_handles = max_handles;
        self
    }

    /// Cap concurrently executing requests at `max_in_flight` (at least 1).
    #[must_use]
    pub fn with_max_in_flight(mut self, max_in_flight: usize) -> Self {
        self.max_in_flight = max_in_flight.max(1);
        self
    }
}

impl Default for BrokerLimits {
    fn default() -> Self {
        Self {
            max_handles: Self::DEFAULT_MAX_HANDLES,
            max_in_flight: Self::DEFAULT_MAX_IN_FLIGHT,
        }
    }
}

/// Handle path for an outstanding request: `outstanding/{id}`.
pub(crate) fn outstanding_path(request_id: RequestId) -> Path {
    Path::from_components(vec![OUTSTANDING_PREFIX.to_string(), request_id.to_string()])
}

/// Which broker a shared builder is serving.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BrokerKind {
    /// Executes on read, blocking the caller.
    Blocking,
    /// Executes on a background thread; adds the `response/wait` lens.
    Background,
}

impl BrokerKind {
    fn is_background(self) -> bool {
        self == BrokerKind::Background
    }
}

/// A failure remembered on a handle so repeated reads stay idempotent.
///
/// [`structfs_core_store::Error`] is not `Clone` (it can wrap an
/// `io::Error`), so a broker cannot simply keep the error it got. It keeps
/// the *typed shape* plus the message instead and rebuilds an equivalent
/// error on every read — a timeout stays `DeadlineExceeded` on the second
/// read as much as the first.
#[derive(Clone)]
pub(crate) struct CachedFailure {
    kind: FailureKind,
    message: String,
}

#[derive(Clone, Copy)]
enum FailureKind {
    Store,
    DeadlineExceeded,
    Overloaded,
    PermissionDenied,
    InvalidArgument,
    Conflict,
    ResourceLimit,
    Cancelled,
    Decode,
}

impl CachedFailure {
    /// Convert an executor failure once, remembering its typed shape.
    pub(crate) fn new(error: crate::Error) -> Self {
        let core = Error::from(error);
        let message = core.to_string();
        let kind = match core {
            Error::DeadlineExceeded { .. } => FailureKind::DeadlineExceeded,
            Error::Overloaded { .. } => FailureKind::Overloaded,
            Error::PermissionDenied { .. } => FailureKind::PermissionDenied,
            Error::InvalidArgument { .. } => FailureKind::InvalidArgument,
            Error::Conflict { .. } => FailureKind::Conflict,
            Error::ResourceLimit { .. } => FailureKind::ResourceLimit,
            Error::Cancelled { .. } => FailureKind::Cancelled,
            Error::Codec {
                operation: structfs_core_store::CodecOperation::Decode,
                ..
            } => FailureKind::Decode,
            // `NotFound` carries a store path the HTTP layer does not have,
            // and every remaining variant has no closer typed equivalent.
            _ => FailureKind::Store,
        };
        Self { kind, message }
    }

    /// The failure message, for `RequestStatus::failed`.
    pub(crate) fn message(&self) -> &str {
        &self.message
    }

    /// Rebuild an equivalent typed error.
    pub(crate) fn to_error(&self) -> Error {
        let message = format!("HTTP request failed: {}", self.message);
        match self.kind {
            FailureKind::DeadlineExceeded => Error::deadline_exceeded(message),
            FailureKind::Overloaded => Error::overloaded(message),
            FailureKind::PermissionDenied => Error::permission_denied(message),
            FailureKind::InvalidArgument => Error::invalid_argument(message),
            FailureKind::Conflict => Error::conflict(message),
            FailureKind::ResourceLimit => Error::resource_limit(message),
            FailureKind::Cancelled => Error::Cancelled { message },
            FailureKind::Decode => Error::decode(structfs_core_store::Format::JSON, message),
            FailureKind::Store => Error::store("http_broker", "read", message),
        }
    }
}

/// Documentation for a broker store.
pub(crate) fn broker_docs(kind: BrokerKind) -> Value {
    let mut paths = btree! {
        "write /".into() => Value::String("Queue request, returns outstanding/{id}".into()),
        "read /outstanding".into() => Value::String("List queued requests as {items: [references]}".into()),
        "read /outstanding/{id}/request".into() => Value::String("View the queued request".into()),
        "write /outstanding/{id} null".into() => Value::String("Delete the handle".into()),
    };

    let (title, description, example): (&str, &str, Vec<&str>) = if kind.is_background() {
        paths.insert(
            "read /outstanding/{id}".into(),
            Value::String("Get request status (pending/complete/failed)".into()),
        );
        paths.insert(
            "read /outstanding/{id}/response".into(),
            Value::String("Get response (absent if still pending)".into()),
        );
        paths.insert(
            "read /outstanding/{id}/response/wait".into(),
            Value::String("Block until response ready".into()),
        );
        (
            "Background HTTP Broker",
            "Queue HTTP requests by writing; requests execute on background threads.",
            vec![
                "write / {\"method\": \"GET\", \"path\": \"https://httpbin.org/json\"}",
                "# Returns: outstanding/0 (request starts executing)",
                "read /outstanding/0",
                "# Returns status: {\"state\": \"pending\"} or {\"state\": \"complete\"}",
                "read /outstanding/0/response/wait",
                "# Blocks until complete, returns response",
            ],
        )
    } else {
        paths.insert(
            "read /outstanding/{id}".into(),
            Value::String("Execute request (blocks) and return response".into()),
        );
        paths.insert(
            "read /outstanding/{id}/response/body".into(),
            Value::String("Navigate into response fields".into()),
        );
        (
            "Sync HTTP Broker",
            "Queue HTTP requests by writing, execute on read (blocks until complete).",
            vec![
                "write / {\"method\": \"GET\", \"path\": \"https://httpbin.org/json\"}",
                "# Returns: outstanding/0",
                "read /outstanding/0",
                "# Blocks until complete, returns response",
            ],
        )
    };

    Value::Map(btree! {
        "title".into() => Value::String(title.into()),
        "description".into() => Value::String(description.into()),
        "paths".into() => Value::Map(paths),
        "example".into() => Value::Array(
            example.into_iter().map(|line| Value::String(line.into())).collect(),
        ),
    })
}

/// The reference map served at a broker's root.
fn root_references() -> Value {
    Value::Map(btree! {
        "outstanding".into() => Reference::with_type(OUTSTANDING_PREFIX, "collection").to_value(),
        "queue".into() => Reference::with_type("meta/queue", "action").to_value(),
        "meta".into() => Reference::with_type(META_PATH, "meta").to_value(),
        "docs".into() => Reference::with_type(DOCS_PATH, "docs").to_value(),
    })
}

/// `{items: [references]}` for a collection of handle ids.
fn listing(ids: &[RequestId], path: impl Fn(RequestId) -> String, type_name: &str) -> Value {
    let items: Vec<Value> = ids
        .iter()
        .map(|id| Reference::with_type(path(*id), type_name).to_value())
        .collect();
    Value::Map(btree! { "items".into() => Value::Array(items) })
}

/// The `type` each live handle is listed as at `outstanding`.
pub(crate) const REQUEST_HANDLE: &str = "request-handle";

/// The listing served at `outstanding`: the handle store's own listing
/// shape, so both brokers serve exactly what a `HandleStore` does.
fn outstanding_listing(ids: &[RequestId]) -> Value {
    structfs_service::handles::outstanding_listing(ids.iter().copied(), REQUEST_HANDLE)
}

/// The first component of `path` as a handle id, if it spells one
/// canonically ([`PathComponent::id_of`]: `05` is a malformed id, not a
/// second address of handle 5).
fn handle_id(path: &Path) -> Option<RequestId> {
    path.iter().next().and_then(PathComponent::id_of)
}

/// Read `rest` beneath an id-keyed collection's `listing`, for a first
/// component that is not an id: [`Value::read_listing`], the rule the sys
/// fs store shares (a listing key such as `items` navigates the listing;
/// any other name is a malformed id, `InvalidArgument`).
fn listing_read(listing: Value, rest: &Path) -> Result<Option<Value>, Error> {
    listing.read_listing(rest, |id| {
        Error::invalid_argument(format!("Invalid handle ID: {id}"))
    })
}

/// Serve every broker path except a live handle's own `outstanding/{id}/...`.
///
/// Each node is built whole and the rest of the path navigated inside it
/// with [`Value::get`], so every key a node lists reads back: the root's
/// links, `docs/...`, `queue` (the queue action reads as its schema, the
/// same node as `meta/queue`), `meta/...` and the `outstanding` listing
/// (`outstanding/items/0`).
///
/// Returns `None` for `outstanding/{numeric id}/...`, which the broker
/// serves itself. `ids` are the live handle ids; `meta_of` answers for one
/// of them.
pub(crate) fn read_surface(
    kind: BrokerKind,
    from: &Path,
    ids: &[RequestId],
    meta_of: impl Fn(RequestId) -> Option<HandleMeta>,
) -> Option<Result<Option<Record>, Error>> {
    let Some(first) = from.iter().next() else {
        return Some(Ok(Some(Record::parsed(root_references()))));
    };
    let rest = from.slice(1, from.len());
    let value = match first {
        DOCS_PATH => Ok(broker_docs(kind).get(&rest).cloned()),
        QUEUE_PATH => Ok(queue_action_descriptor().get(&rest).cloned()),
        META_PATH => read_meta(kind, &rest, ids, meta_of),
        OUTSTANDING_PREFIX => {
            if handle_id(&rest).is_some() {
                return None;
            }
            listing_read(outstanding_listing(ids), &rest)
        }
        _ => Err(Error::invalid_argument(format!(
            "Invalid path '{}'. Expected: docs, queue, meta, outstanding, or outstanding/{{id}}/...",
            from
        ))),
    };
    Some(value.map(|value| value.map(Record::parsed)))
}

/// Action descriptor for queuing a request.
fn queue_action_descriptor() -> Value {
    Value::Map(btree! {
        "type".into() => Value::Map(btree! { "name".into() => Value::String("action".into()) }),
        "method".into() => Value::String("write".into()),
        "target".into() => Reference::new("").to_value(),
        "accepts".into() => Value::Map(btree! {
            "method".into() => Value::Map(btree! {
                "type".into() => Value::Map(btree! { "name".into() => Value::String("string".into()) }),
                "required".into() => Value::Bool(true),
                "values".into() => Value::Array(vec![
                    Value::String("GET".into()),
                    Value::String("POST".into()),
                    Value::String("PUT".into()),
                    Value::String("PATCH".into()),
                    Value::String("DELETE".into()),
                    Value::String("HEAD".into()),
                    Value::String("OPTIONS".into()),
                    Value::String("CONNECT".into()),
                    Value::String("TRACE".into()),
                ]),
            }),
            "path".into() => Value::Map(btree! {
                "type".into() => Value::Map(btree! { "name".into() => Value::String("string".into()) }),
                "required".into() => Value::Bool(true),
            }),
            "headers".into() => Value::Map(btree! {
                "type".into() => Value::Map(btree! { "name".into() => Value::String("map".into()) }),
                "required".into() => Value::Bool(false),
            }),
            "body".into() => Value::Map(btree! {
                "type".into() => Value::Map(btree! { "name".into() => Value::String("string".into()) }),
                "required".into() => Value::Bool(false),
            }),
        }),
        "returns".into() => Value::Map(btree! {
            "type".into() => Value::Map(btree! { "name".into() => Value::String("request-handle".into()) }),
            "collection".into() => Reference::new(OUTSTANDING_PREFIX).to_value(),
        }),
    })
}

/// Action descriptor for deleting a handle.
fn delete_action_descriptor(id: RequestId) -> Value {
    Value::Map(btree! {
        "type".into() => Value::Map(btree! { "name".into() => Value::String("action".into()) }),
        "method".into() => Value::String("write".into()),
        "target".into() => Reference::new(format!("outstanding/{}", id)).to_value(),
        "accepts".into() => Value::String("null".into()),
        "returns".into() => Value::String("void".into()),
    })
}

/// A handle's state as the `meta` lens reports it.
pub(crate) struct HandleMeta {
    /// `"pending"`, `"complete"` or `"failed"`.
    pub status: &'static str,
    /// The request method, rendered for display.
    pub method: String,
    /// The request URL.
    pub url: String,
}

/// The `meta` root: a link to every described node.
fn meta_root() -> Value {
    Value::Map(btree! {
        QUEUE_PATH.into() => Reference::with_type("meta/queue", "action").to_value(),
        OUTSTANDING_PREFIX.into() => Reference::with_type("meta/outstanding", "collection").to_value(),
    })
}

/// A readable-only affordance description, as a handle's full meta node
/// holds it for an entry whose data is not always present.
fn describe(description: String) -> Value {
    Value::Map(btree! {
        "readable".into() => Value::Bool(true),
        "description".into() => Value::String(description),
    })
}

/// A handle's meta node: `(summary, full)`.
///
/// The summary is what `meta/outstanding/{id}` reads as: the live state
/// inline plus a link per entry. `full` holds each entry as served beneath
/// it. `request` stays a data link in both (the queued request is always
/// readable); `response` and `wait` link to their descriptions here rather
/// than to data that reads absent while pending (background) or executes
/// the request (blocking).
fn handle_meta_node(kind: BrokerKind, id: RequestId, meta: HandleMeta) -> (Value, Value) {
    let meta_prefix = format!("meta/outstanding/{id}");
    let data_prefix = format!("{OUTSTANDING_PREFIX}/{id}");
    let state = Value::Map(btree! {
        "status".into() => Value::String(meta.status.to_string()),
        "method".into() => Value::String(meta.method),
        "url".into() => Value::String(meta.url),
    });
    let request = Reference::with_type(format!("{data_prefix}/request"), "http-request").to_value();
    let link = |entry: &str, ty: &str| {
        Reference::with_type(format!("{meta_prefix}/{entry}"), ty).to_value()
    };

    let mut summary = btree! {
        "state".into() => state.clone(),
        "request".into() => request.clone(),
        "response".into() => link("response", "accessor"),
        "delete".into() => link("delete", "action"),
    };
    let response = if kind.is_background() {
        format!(
            "Read {data_prefix}/response: the response once the request completes \
             (absent while pending; the request's error if it failed)"
        )
    } else {
        format!(
            "Read {data_prefix} or {data_prefix}/response: executes the request on the \
             first read (blocking) and returns the cached response or error"
        )
    };
    let mut full = btree! {
        "state".into() => state,
        "request".into() => request,
        "response".into() => describe(response),
        "delete".into() => delete_action_descriptor(id),
    };
    if kind.is_background() {
        summary.insert("wait".into(), link("wait", "accessor"));
        full.insert(
            "wait".into(),
            describe(format!(
                "Read {data_prefix}/response/wait: blocks until the request settles, then \
                 returns the response or its error; releasing the handle cancels the wait"
            )),
        );
    }
    (Value::Map(summary), Value::Map(full))
}

/// Serve `meta/{path}` for either broker.
///
/// Every node is built whole and the rest of the path navigated inside it.
/// An unknown id, and any other well-formed path that names nothing
/// (`meta/unknown`, `meta/queue/x`, `meta/outstanding/0/bogus`), reads as
/// absent. Only a malformed handle id (`meta/outstanding/abc`, where `abc`
/// is not a listing key) is `InvalidArgument`.
fn read_meta(
    kind: BrokerKind,
    path: &Path,
    ids: &[RequestId],
    meta_of: impl Fn(RequestId) -> Option<HandleMeta>,
) -> Result<Option<Value>, Error> {
    let rest = path.slice(1.min(path.len()), path.len());
    match path.iter().next() {
        Some(QUEUE_PATH) => Ok(queue_action_descriptor().get(&rest).cloned()),
        Some(OUTSTANDING_PREFIX) => {
            let Some(id) = handle_id(&rest) else {
                let listing = listing(
                    ids,
                    |id| format!("meta/outstanding/{id}"),
                    "request-handle-meta",
                );
                return listing_read(listing, &rest);
            };
            let Some(meta) = meta_of(id) else {
                return Ok(None);
            };
            let (summary, full) = handle_meta_node(kind, id, meta);
            if rest.len() == 1 {
                return Ok(Some(summary));
            }
            Ok(full.get(&rest.slice(1, rest.len())).cloned())
        }
        _ => Ok(meta_root().get(path).cloned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::path;

    fn meta(status: &'static str) -> HandleMeta {
        HandleMeta {
            status,
            method: "GET".into(),
            url: "https://example.com".into(),
        }
    }

    /// Read `at` through the shared surface with handle 0 live.
    fn surface(kind: BrokerKind, at: &str) -> Result<Option<Value>, Error> {
        read_surface(kind, &Path::parse(at).unwrap(), &[0], |id| {
            (id == 0).then(|| meta("pending"))
        })
        .expect("not a handle path")
        .map(|record| record.map(|r| r.as_value().unwrap().clone()))
    }

    #[test]
    fn handle_paths_are_left_to_the_broker() {
        assert!(
            read_surface(BrokerKind::Blocking, &path!("outstanding/0"), &[0], |_| {
                None
            })
            .is_none()
        );
        assert!(read_surface(
            BrokerKind::Blocking,
            &path!("outstanding/7/request"),
            &[0],
            |_| None
        )
        .is_none());
    }

    #[test]
    fn unknown_handle_reads_as_absent_in_the_meta_lens() {
        assert!(surface(BrokerKind::Blocking, "meta/outstanding/9")
            .unwrap()
            .is_none());
    }

    #[test]
    fn malformed_handle_ids_are_argument_errors() {
        for at in ["meta/outstanding/abc", "outstanding/abc", "outstanding/x1"] {
            let error = surface(BrokerKind::Blocking, at).unwrap_err();
            assert!(matches!(error, Error::InvalidArgument { .. }), "{at}");
            assert!(error.to_string().contains("Invalid handle ID"), "{at}");
        }
    }

    #[test]
    fn listing_keys_navigate_the_listing() {
        for (at, expected) in [
            ("outstanding/items/0/path", "outstanding/0"),
            ("meta/outstanding/items/0/path", "meta/outstanding/0"),
        ] {
            assert_eq!(
                surface(BrokerKind::Blocking, at).unwrap(),
                Some(Value::String(expected.into())),
                "{at}"
            );
        }
        assert_eq!(
            surface(BrokerKind::Blocking, "outstanding/items/5").unwrap(),
            None
        );
    }

    #[test]
    fn only_the_background_broker_advertises_wait() {
        for (kind, expected) in [
            (BrokerKind::Blocking, false),
            (BrokerKind::Background, true),
        ] {
            let Some(Value::Map(map)) = surface(kind, "meta/outstanding/0").unwrap() else {
                panic!("expected map");
            };
            assert_eq!(map.contains_key("wait"), expected);
            assert_eq!(
                surface(kind, "meta/outstanding/0/wait").unwrap().is_some(),
                expected
            );
        }
    }

    #[test]
    fn unknown_well_formed_meta_paths_read_as_absent() {
        for missing in ["meta/unknown", "meta/queue/x", "meta/outstanding/0/bogus"] {
            assert!(
                surface(BrokerKind::Blocking, missing).unwrap().is_none(),
                "{missing}"
            );
        }
    }

    #[test]
    fn docs_and_the_queue_action_navigate() {
        for kind in [BrokerKind::Blocking, BrokerKind::Background] {
            assert_eq!(
                surface(kind, "docs/title").unwrap(),
                broker_docs(kind).get(&path!("title")).cloned()
            );
            assert!(surface(kind, "docs/nope").unwrap().is_none());
            assert_eq!(
                surface(kind, "queue").unwrap(),
                Some(queue_action_descriptor())
            );
            assert_eq!(
                surface(kind, "queue/method").unwrap(),
                Some(Value::String("write".into()))
            );
        }
    }

    #[test]
    fn cached_failures_keep_their_typed_shape() {
        let timeout = CachedFailure::new(crate::Error::Status {
            status: 504,
            status_text: "Gateway Timeout".into(),
            message: "slow".into(),
            path: None,
        });
        assert!(matches!(timeout.to_error(), Error::DeadlineExceeded { .. }));
        // Rebuilding is repeatable: the second read sees the same shape.
        assert!(matches!(timeout.to_error(), Error::DeadlineExceeded { .. }));
        assert!(timeout.message().contains("slow"));

        let denied = CachedFailure::new(crate::Error::status(403, "Forbidden", "nope"));
        assert!(matches!(denied.to_error(), Error::PermissionDenied { .. }));

        let other = CachedFailure::new(crate::Error::Other {
            message: "Connection refused".into(),
        });
        assert!(matches!(other.to_error(), Error::Store { .. }));
        assert!(other.to_error().to_string().contains("Connection refused"));
    }

    #[test]
    fn docs_describe_the_listing_envelope() {
        for kind in [BrokerKind::Blocking, BrokerKind::Background] {
            let Value::Map(docs) = broker_docs(kind) else {
                panic!("expected map");
            };
            let Some(Value::Map(paths)) = docs.get("paths") else {
                panic!("expected paths");
            };
            let listing = paths.get("read /outstanding").unwrap();
            assert_eq!(
                listing,
                &Value::String("List queued requests as {items: [references]}".into())
            );
        }
    }
}
