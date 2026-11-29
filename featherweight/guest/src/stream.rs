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
//!   `iso/console/tx/room`): send at most that, and wait on
//!   `ready/write` (`iso/console/tx/ready`) when it is 0.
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

/// Send as much of `bytes` to `tx` as fits: the whole when it does,
/// otherwise at most the room `room_path` reads (never more, so the write
/// never refuses). Returns how many bytes went; fewer than all means wait
/// for write readiness.
pub fn send(
    tx: &str,
    room_path: &str,
    bytes: &[u8],
    codec: &ValueCodec,
) -> Result<usize, ValueError> {
    if bytes.is_empty() {
        return Ok(0);
    }
    let room = room(room_path, codec)?;
    let count = room.min(bytes.len());
    if count > 0 {
        write(tx, &bytes[..count], codec)?;
    }
    Ok(count)
}
