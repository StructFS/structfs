//! Watches: `poll(2)` over every store a block holds
//! ([spec 09](https://github.com/StructFS/structfs/blob/main/isotope/spec/09-posix-closure.md),
//! *Watches*).
//!
//! [`arm`] a one-shot watch on a blocking, non-consuming path — a
//! network's `tcp/ready/wait` or a connection's `ready/read`,
//! `iso/console/ready`, `iso/console/tx/ready`, `iso/time/after/{ms}` — and
//! its `ready` event, carrying the tag it was armed with, arrives on the
//! [`mailbox`](crate::mailbox). A watch fires once: re-arm after its event,
//! and not blindly after one that carries an `error` (the target failed;
//! re-arming may fail the same way at once).

use std::collections::BTreeMap;

use structfs_serde_store::{Value, ValueCodec};

use crate::sdk::{self, ValueError};

/// Where watches are armed.
pub const WATCHES: &str = "iso/watches";

/// Arm a watch on `path` tagged `tag` (any value; the event's
/// [`Event::Ready`](crate::mailbox::Event::Ready) `tag` is it). Returns the
/// watch's path (`iso/watches/{id}`), for [`cancel`].
pub fn arm(path: &str, tag: &Value, codec: &ValueCodec) -> Result<String, ValueError> {
    let request = Value::Map(BTreeMap::from([
        ("path".to_string(), Value::from(path)),
        ("tag".to_string(), tag.clone()),
    ]));
    sdk::write_value(WATCHES, &request, codec)
}

/// Cancel a watch [`arm`] returned (idempotent; a firing watch may already
/// have delivered its event).
pub fn cancel(watch: &str, codec: &ValueCodec) -> Result<(), ValueError> {
    sdk::write_value(watch, &Value::Null, codec).map(drop)
}
