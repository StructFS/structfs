//! Consuming byte streams without parking: a network connection
//! ([spec 15](https://github.com/StructFS/structfs/blob/main/isotope/spec/15-network.md))
//! and the console
//! ([spec 09](https://github.com/StructFS/structfs/blob/main/isotope/spec/09-posix-closure.md),
//! *Console*) share one shape.
//!
//! - [`read`] `rx/{max}`: `Some(bytes)`, empty at EOF, `None` for nothing
//!   yet — read until `None`, then wait on the stream's readiness.
//! - [`write()`] `tx`: the whole chunk, or `OVERLOADED` and nothing moved.
//! - [`room`] reads what a `tx` takes now (`{conn}/room`,
//!   `iso/console/tx/room`).
//! - [`send`] puts the two together: the whole chunk, or — refused — at
//!   most the room, answering how much went; wait on `ready/write`
//!   (`iso/console/tx/ready`) for the rest.
//!
//! The codec must carry bytes: declare tagged Value JSON, CBOR or
//! FlexBuffers, not plain JSON.

use structfs_serde_store::{Value, ValueCodec};

use crate::sdk::{self, ValueError};

/// Take at most what `path` (an `rx/{max}`) holds, without parking.
pub fn read(path: &str, codec: &ValueCodec) -> Result<Option<Vec<u8>>, ValueError> {
    match sdk::read_value(path, codec)? {
        None => Ok(None),
        Some(Value::Bytes(bytes)) => Ok(Some(bytes)),
        Some(other) => Err(ValueError::Protocol(format!(
            "{path}: expected bytes, read {other:?}"
        ))),
    }
}

/// Write `bytes` as Bytes to `path` (a `tx`, `iso/console/err`).
pub fn write(path: &str, bytes: &[u8], codec: &ValueCodec) -> Result<String, ValueError> {
    sdk::write_value(path, &Value::Bytes(bytes.to_vec()), codec)
}

/// The count `path` (a `room`) reads: what a write takes now.
pub fn room(path: &str, codec: &ValueCodec) -> Result<usize, ValueError> {
    match sdk::read_value(path, codec)? {
        Some(Value::Integer(n)) => Ok(n.max(0) as usize),
        Some(Value::Unsigned(n)) => Ok(usize::try_from(n).unwrap_or(usize::MAX)),
        other => Err(ValueError::Protocol(format!(
            "{path}: expected a byte count, read {other:?}"
        ))),
    }
}

/// Send as much of `bytes` to `tx` as fits: the whole chunk first (one
/// write, the common case); refused — `OVERLOADED`, or `INVALID_ARGUMENT`
/// for a chunk past the stream's largest write — it reads `room_path` and
/// sends at most that. Returns how many bytes went: fewer than all (0
/// when the room is gone, or was taken by someone else meanwhile) means
/// wait for write readiness and send the rest. Any other failure is
/// returned.
pub fn send(
    tx: &str,
    room_path: &str,
    bytes: &[u8],
    codec: &ValueCodec,
) -> Result<usize, ValueError> {
    use crate::sdk::status::{INVALID_ARGUMENT, OVERLOADED};
    if bytes.is_empty() {
        return Ok(0);
    }
    let refused = match write(tx, bytes, codec) {
        Ok(_) => return Ok(bytes.len()),
        Err(error) if matches!(error.host_status(), Some(OVERLOADED | INVALID_ARGUMENT)) => error,
        Err(error) => return Err(error),
    };
    let count = room(room_path, codec)?.min(bytes.len());
    if count == 0 {
        return Ok(0);
    }
    if count == bytes.len() {
        // Room for all of it now: a refusal of its size was not about
        // size; an overload was a moment ago.
        return match refused.host_status() {
            Some(OVERLOADED) => Ok(0),
            _ => Err(refused),
        };
    }
    match write(tx, &bytes[..count], codec) {
        Ok(_) => Ok(count),
        Err(error) if error.host_status() == Some(OVERLOADED) => Ok(0),
        Err(error) => Err(error),
    }
}
