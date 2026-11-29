//! The unified mailbox
//! ([spec 09](https://github.com/StructFS/structfs/blob/main/isotope/spec/09-posix-closure.md),
//! *The Unified Mailbox*; [spec 07](https://github.com/StructFS/structfs/blob/main/isotope/spec/07-server-protocol.md)).
//!
//! Everything asynchronous reaches a block here: requests to serve, the
//! `ready` events of its [`watch`](crate::watch)es, timers, signals and
//! shutdown. A single-threaded block drains [`pending`] while it has
//! runnable work and parks on [`next_event`] only when it is idle — the
//! shape of a kernel's scheduler: run what is runnable, sleep when nothing
//! is. Every event is an input (spec 12): a replay hands back the recorded
//! events in their recorded order, empty drains included.
//!
//! Thin wrappers over [`sdk::read_value`] and [`sdk::write_value`]: the
//! codec is the one the block's manifest declares.

use std::collections::BTreeMap;

use structfs_serde_store::{Value, ValueCodec};

use crate::sdk::{self, ValueError};

/// The mailbox every event arrives on (a read parks).
pub const MAILBOX: &str = "iso/server/requests";

/// What is queued on the mailbox, taken without parking.
pub const PENDING: &str = "iso/server/requests/pending";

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
    /// Where the response goes ([`respond_read`], [`respond_write`],
    /// [`respond_error`]).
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
    /// error map — its read failed (`not_found` when it names nothing).
    /// Either way the watch is spent. `tag` is the one it was armed with.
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

    /// A `ready` or `timer` event's tag, when it is a string.
    pub fn tag(&self) -> Option<&str> {
        match self {
            Event::Ready {
                tag: Value::String(tag),
                ..
            }
            | Event::Timer {
                tag: Value::String(tag),
            } => Some(tag),
            _ => None,
        }
    }
}

/// Park on the mailbox until the next event.
pub fn next_event(codec: &ValueCodec) -> Result<Event, ValueError> {
    Event::from_value(sdk::read_value(MAILBOX, codec)?)
}

/// Take every queued event without parking (empty when none is). Shutdown
/// is never among them: a block learns of it from [`next_event`] when it
/// parks, or from [`shutdown_requested`] in its drain rounds.
pub fn pending(codec: &ValueCodec) -> Result<Vec<Event>, ValueError> {
    match sdk::read_value(PENDING, codec)? {
        None => Ok(Vec::new()),
        Some(Value::Array(events)) => events
            .into_iter()
            .map(|event| Event::from_value(Some(event)))
            .collect(),
        Some(other) => Err(ValueError::Protocol(format!(
            "{PENDING}: expected an array of events, read {other:?}"
        ))),
    }
}

/// Whether shutdown was requested (`iso/shutdown/requested`), without
/// parking. [`pending`] never carries the shutdown — only a parked
/// [`next_event`] returns it — so a block that keeps finding runnable
/// work asks this each round, or it would miss the request.
pub fn shutdown_requested(codec: &ValueCodec) -> Result<bool, ValueError> {
    Ok(sdk::read_value(SHUTDOWN_REQUESTED, codec)? == Some(Value::Bool(true)))
}

/// Where a block reads whether shutdown was requested.
pub const SHUTDOWN_REQUESTED: &str = "iso/shutdown/requested";

/// Answer a read request: its value, or `None` for absent.
pub fn respond_read(
    request: &Request,
    value: Option<Value>,
    codec: &ValueCodec,
) -> Result<(), ValueError> {
    let mut response = BTreeMap::from([
        ("result".to_string(), Value::from("ok")),
        ("present".to_string(), Value::Bool(value.is_some())),
    ]);
    if let Some(value) = value {
        response.insert("value".into(), value);
    }
    sdk::write_value(&request.respond_to, &Value::Map(response), codec).map(drop)
}

/// Answer a write request with the path the write resolved to, relative to
/// the block's store — the written path itself, or the handle a submit
/// opened (`outstanding/42`).
pub fn respond_write(request: &Request, path: &str, codec: &ValueCodec) -> Result<(), ValueError> {
    let response = Value::Map(BTreeMap::from([
        ("result".to_string(), Value::from("ok")),
        ("path".to_string(), Value::from(path)),
    ]));
    sdk::write_value(&request.respond_to, &response, codec).map(drop)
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
/// sent as its [`wire_type`]), so the caller sees that typed error. A
/// `NOT_FOUND` names the request's path, as the caller's typed error
/// carries it.
pub fn respond_error(
    request: &Request,
    status: i32,
    message: &str,
    codec: &ValueCodec,
) -> Result<(), ValueError> {
    use crate::sdk::status::{DEADLINE_EXCEEDED, NOT_FOUND, OVERLOADED};
    let mut error = BTreeMap::from([
        ("type".to_string(), Value::from(wire_type(status))),
        ("message".to_string(), Value::from(message)),
        (
            "retryable".to_string(),
            Value::Bool(matches!(status, OVERLOADED | DEADLINE_EXCEEDED)),
        ),
    ]);
    if status == NOT_FOUND {
        error.insert("path".to_string(), Value::from(request.path.as_str()));
    }
    let response = Value::Map(BTreeMap::from([
        ("result".to_string(), Value::from("error")),
        ("error".to_string(), Value::Map(error)),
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
        let ready = Event::from_value(map([
            ("op", Value::from("ready")),
            ("tag", Value::from("net")),
            ("path", Value::from("services/network/tcp/ready/wait")),
        ]))
        .unwrap();
        assert_eq!(
            ready,
            Event::Ready {
                tag: Value::from("net"),
                path: "services/network/tcp/ready/wait".into(),
                error: None
            }
        );
        assert_eq!(ready.tag(), Some("net"));
        assert!(matches!(
            Event::from_value(map([
                ("op", Value::from("ready")),
                ("tag", Value::from(7i64)),
                ("error", map([("type", Value::from("not_found"))]).unwrap()),
            ]))
            .unwrap(),
            Event::Ready {
                error: Some(_),
                tag: Value::Integer(7),
                ..
            }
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
        let timer = Event::from_value(map([
            ("op", Value::from("timer")),
            ("tag", Value::from("t")),
        ]))
        .unwrap();
        assert_eq!(timer.tag(), Some("t"));
        let signal = Event::from_value(map([
            ("op", Value::from("signal")),
            ("signal", Value::from("usr1")),
        ]))
        .unwrap();
        assert!(matches!(&signal, Event::Signal { name, .. } if name == "usr1"));
        assert_eq!(signal.tag(), None);
        assert!(matches!(
            Event::from_value(map([("op", Value::from("novel"))])).unwrap(),
            Event::Unknown(_)
        ));
        assert!(Event::from_value(Some(Value::from(3i64))).is_err());
    }
}
