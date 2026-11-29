//! The single-threaded event loop's primitives: the unified mailbox, watches
//! and non-parking byte I/O
//! ([spec 09](https://github.com/StructFS/structfs/blob/main/isotope/spec/09-posix-closure.md),
//! *The Unified Mailbox* and *Watches*;
//! [spec 15](https://github.com/StructFS/structfs/blob/main/isotope/spec/15-network.md)).
//!
//! A block that multiplexes many sources on one wasm thread arms a watch
//! on each source's readiness path ([`arm`]), parks on its mailbox alone
//! ([`next_event`]), and on each wakeup reads what is ready without parking
//! ([`read_bytes`] until it answers `None`) — `poll(2)` without threads.
//! Watches are one-shot: re-arm after each `ready` event.
//!
//! Everything here is a thin wrapper over [`sdk::read_value`] and
//! [`sdk::write_value`]: the codec is the one the block's manifest
//! declares, and it must carry bytes (the tagged JSON, CBOR or FlexBuffers
//! profiles; plain JSON rejects them).

use std::collections::BTreeMap;

use structfs_serde_store::{Value, ValueCodec};

use crate::sdk::{self, ValueError};

/// The mailbox every event arrives on.
pub const MAILBOX: &str = "iso/server/requests";

/// A served operation: a server-protocol request (spec 07).
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Request {
    /// `read` or `write`.
    pub op: String,
    /// The path relative to the block's own store.
    pub path: String,
    /// A write's payload (Null for a read).
    pub data: Value,
    /// Where the response goes ([`respond`]).
    pub respond_to: String,
}

/// One mailbox event.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Event {
    /// Shutdown was requested: the parked read unblocked with Null. Finish
    /// up and write `iso/shutdown/complete`.
    Shutdown,
    /// A request to serve.
    Request(Request),
    /// A watch fired: `path` became ready, or — with `error`, the spec 07
    /// error map — its read failed (`not_found` when it names nothing) and
    /// the watch is gone. Either way the watch is spent.
    Ready {
        tag: Value,
        path: String,
        error: Option<Value>,
    },
    /// A timer registered at `iso/timers` fired.
    Timer { tag: Value },
    /// A runtime signal.
    Signal { name: String, data: Value },
    /// An event with an op this SDK does not know; ignore it.
    Unknown(Value),
}

fn text(map: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    match map.get(key) {
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    }
}

impl Event {
    /// Decode a mailbox event (a Null — or absent — read is shutdown).
    pub fn from_value(value: Option<Value>) -> Result<Self, ValueError> {
        let map = match value {
            None | Some(Value::Null) => return Ok(Event::Shutdown),
            Some(Value::Map(map)) => map,
            Some(other) => {
                return Err(ValueError::Protocol(format!(
                    "mailbox event is not a map: {other:?}"
                )))
            }
        };
        let field = |key: &str| map.get(key).cloned().unwrap_or(Value::Null);
        Ok(match text(&map, "op").as_deref() {
            Some(op @ ("read" | "write")) => Event::Request(Request {
                op: op.to_string(),
                path: text(&map, "path").unwrap_or_default(),
                data: field("data"),
                respond_to: text(&map, "respond_to").ok_or_else(|| {
                    ValueError::Protocol("mailbox request without respond_to".into())
                })?,
            }),
            Some("ready") => Event::Ready {
                tag: field("tag"),
                path: text(&map, "path").unwrap_or_default(),
                error: map.get("error").cloned(),
            },
            Some("timer") => Event::Timer { tag: field("tag") },
            Some("signal") => Event::Signal {
                name: text(&map, "signal").unwrap_or_default(),
                data: field("data"),
            },
            _ => Event::Unknown(Value::Map(map)),
        })
    }
}

/// Park on the mailbox until the next event.
pub fn next_event(codec: &ValueCodec) -> Result<Event, ValueError> {
    Event::from_value(sdk::read_value(MAILBOX, codec)?)
}

/// Arm a one-shot watch on `path` (a blocking, non-consuming read the
/// store declares watchable, such as `services/network/tcp/ready/wait`,
/// `iso/console/ready` or `iso/time/after/{ms}`): its `ready` event, tagged
/// `tag`, arrives on the mailbox. Returns the watch's path
/// (`iso/watches/{id}`), for [`cancel`].
pub fn arm(path: &str, tag: &str, codec: &ValueCodec) -> Result<String, ValueError> {
    let request = Value::Map(BTreeMap::from([
        ("path".to_string(), Value::from(path)),
        ("tag".to_string(), Value::from(tag)),
    ]));
    sdk::write_value("iso/watches", &request, codec)
}

/// Cancel a watch [`arm`] returned (idempotent; a firing watch may already
/// have delivered its event).
pub fn cancel(watch: &str, codec: &ValueCodec) -> Result<(), ValueError> {
    sdk::write_value(watch, &Value::Null, codec).map(drop)
}

/// A non-parking byte read (`rx/{max}` of a connection or the console):
/// `Some(bytes)`, empty at EOF, or `None` when nothing is there yet.
pub fn read_bytes(path: &str, codec: &ValueCodec) -> Result<Option<Vec<u8>>, ValueError> {
    match sdk::read_value(path, codec)? {
        None => Ok(None),
        Some(Value::Bytes(bytes)) => Ok(Some(bytes)),
        Some(other) => Err(ValueError::Protocol(format!(
            "{path}: expected bytes, read {other:?}"
        ))),
    }
}

/// Write `bytes` as Bytes (a connection's `tx`, the console's `tx`/`err`).
pub fn write_bytes(path: &str, bytes: &[u8], codec: &ValueCodec) -> Result<String, ValueError> {
    sdk::write_value(path, &Value::Bytes(bytes.to_vec()), codec)
}

/// Answer a request: a read's value (`None`: absent), or a write's
/// acknowledgement (pass `None`).
pub fn respond(
    request: &Request,
    value: Option<Value>,
    codec: &ValueCodec,
) -> Result<(), ValueError> {
    let mut response = BTreeMap::from([("result".to_string(), Value::from("ok"))]);
    if request.op == "read" {
        response.insert("present".into(), Value::Bool(value.is_some()));
        if let Some(value) = value {
            response.insert("value".into(), value);
        }
    } else {
        response.insert("path".into(), Value::from(request.path.as_str()));
    }
    sdk::write_value(&request.respond_to, &Value::Map(response), codec).map(drop)
}

/// The spec 07 error `type` a spec 11 status (an [`sdk::status`] code)
/// travels as in a response: `PERMISSION_DENIED` is `forbidden`,
/// `OVERLOADED` `unavailable`, `DEADLINE_EXCEEDED` `timeout`; a code
/// without a type of its own is `store_error`.
pub fn wire_type(status: i32) -> &'static str {
    use crate::sdk::status::*;
    match status {
        NOT_FOUND => "not_found",
        PERMISSION_DENIED => "forbidden",
        CONFLICT => "conflict",
        OVERLOADED => "unavailable",
        DEADLINE_EXCEEDED => "timeout",
        CANCELLED => "cancelled",
        INVALID_PATH => "invalid_path",
        RESOURCE_LIMIT => "resource_limit",
        INVALID_ARGUMENT => "invalid_argument",
        _ => "store_error",
    }
}

/// Answer a request with an error of `status` (an [`sdk::status`] code,
/// sent as its [`wire_type`]), so the caller sees that typed error.
pub fn respond_error(
    request: &Request,
    status: i32,
    message: &str,
    codec: &ValueCodec,
) -> Result<(), ValueError> {
    use crate::sdk::status::{DEADLINE_EXCEEDED, OVERLOADED};
    let error = Value::Map(BTreeMap::from([
        ("type".to_string(), Value::from(wire_type(status))),
        ("message".to_string(), Value::from(message)),
        (
            "retryable".to_string(),
            Value::Bool(matches!(status, OVERLOADED | DEADLINE_EXCEEDED)),
        ),
    ]));
    let response = Value::Map(BTreeMap::from([
        ("result".to_string(), Value::from("error")),
        ("error".to_string(), error),
    ]));
    sdk::write_value(&request.respond_to, &response, codec).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map<const N: usize>(entries: [(&str, Value); N]) -> Option<Value> {
        Some(Value::Map(
            entries
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        ))
    }

    /// The spec 07 types the reference runtime parses
    /// (`ErrorKind::from_wire`), one per status.
    #[test]
    fn statuses_travel_as_their_spec_07_types() {
        use crate::sdk::status::*;
        let types: Vec<&str> = [
            NOT_FOUND,
            PERMISSION_DENIED,
            CONFLICT,
            OVERLOADED,
            DEADLINE_EXCEEDED,
            CANCELLED,
            INVALID_PATH,
            RESOURCE_LIMIT,
            OTHER,
            INVALID_ARGUMENT,
        ]
        .into_iter()
        .map(wire_type)
        .collect();
        assert_eq!(
            types,
            [
                "not_found",
                "forbidden",
                "conflict",
                "unavailable",
                "timeout",
                "cancelled",
                "invalid_path",
                "resource_limit",
                "store_error",
                "invalid_argument"
            ]
        );
    }

    #[test]
    fn value_errors_keep_the_host_status() {
        let refused = ValueError::Host(sdk::HostError::from_diagnostic(-2, "no".into()));
        assert_eq!(refused.host_status(), Some(sdk::status::PERMISSION_DENIED));
        assert_eq!(refused.to_string(), "StructFS status -2: no");
        let local = ValueError::Protocol("odd".into());
        assert_eq!(local.host_status(), None);
        assert_eq!(local.to_string(), "protocol: odd");
    }

    #[test]
    fn events_decode_by_op() {
        assert_eq!(Event::from_value(None).unwrap(), Event::Shutdown);
        assert_eq!(
            Event::from_value(Some(Value::Null)).unwrap(),
            Event::Shutdown
        );
        assert_eq!(
            Event::from_value(map([
                ("op", Value::from("ready")),
                ("tag", Value::from("net")),
                ("path", Value::from("services/network/tcp/ready/wait")),
            ]))
            .unwrap(),
            Event::Ready {
                tag: Value::from("net"),
                path: "services/network/tcp/ready/wait".into(),
                error: None
            }
        );
        assert!(matches!(
            Event::from_value(map([
                ("op", Value::from("ready")),
                ("tag", Value::from("x")),
                ("error", map([("type", Value::from("not_found"))]).unwrap()),
            ]))
            .unwrap(),
            Event::Ready { error: Some(_), .. }
        ));
        let Event::Request(request) = Event::from_value(map([
            ("op", Value::from("read")),
            ("path", Value::from("stats")),
            ("respond_to", Value::from("iso/server/responses/1")),
        ]))
        .unwrap() else {
            panic!("a request")
        };
        assert_eq!(
            (request.op.as_str(), request.path.as_str()),
            ("read", "stats")
        );
        // A request must say where its answer goes.
        assert!(Event::from_value(map([("op", Value::from("write"))])).is_err());
        assert_eq!(
            Event::from_value(map([
                ("op", Value::from("timer")),
                ("tag", Value::from("t"))
            ]))
            .unwrap(),
            Event::Timer {
                tag: Value::from("t")
            }
        );
        assert!(matches!(
            Event::from_value(map([("op", Value::from("signal")), ("signal", Value::from("usr1"))]))
                .unwrap(),
            Event::Signal { name, .. } if name == "usr1"
        ));
        assert!(matches!(
            Event::from_value(map([("op", Value::from("novel"))])).unwrap(),
            Event::Unknown(_)
        ));
        assert!(Event::from_value(Some(Value::from(3i64))).is_err());
    }
}
