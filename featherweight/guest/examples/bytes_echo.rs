//! A lean guest: the console's input echoed to its output, byte for byte,
//! with the SDK's default features off — no serde, no codec. The bytes
//! cross as they are (`sdk::read_bytes`, `sdk::write_bytes`; spec 11,
//! *Byte payloads*) while the block declares plain `application/json`, and
//! the one structured write, arming a watch, is static JSON text.
//!
//! It drains `iso/console/rx/{max}` until nothing is left, then arms a
//! watch on `iso/console/ready` and parks on its mailbox; output refused
//! for room (`overloaded`) waits on `iso/console/tx/ready`. The console's
//! end (an empty read) or the shutdown event (`null`) ends the run.
//!
//! ```bash
//! cargo build -p featherweight-guest --example bytes_echo --no-default-features \
//!     --target wasm32-unknown-unknown --release
//! ```

use featherweight_guest::sdk::{self, status, HostError, RawRead};

const MANIFEST: &str =
    r#"{"name":"bytes-echo","version":"0.1.0","serialization":"application/json"}"#;

/// The most one read takes.
const RX: &str = "iso/console/rx/4096";
const TX: &str = "iso/console/tx";

/// Guest export: the manifest (spec 01).
///
/// # Safety
///
/// `ret` must point to a valid, writable ret record; the host guarantees
/// this per the binding contract (spec 11).
#[no_mangle]
pub unsafe extern "C" fn manifest(ret: *mut sdk::Ret) -> i32 {
    (*ret).ptr = MANIFEST.as_ptr() as u32;
    (*ret).len = MANIFEST.len() as u32;
    0
}

/// Arm a one-shot watch on `path` and park until the mailbox wakes the
/// block: `false` when what woke it is the shutdown (`null`).
fn wait_on(watch: &[u8]) -> Result<bool, HostError> {
    sdk::write_typed("iso/watches", watch)?;
    Ok(sdk::read_typed("iso/server/requests")?.as_deref() != Some(b"null"))
}

/// Write `bytes` to the console whole, waiting for room while it is
/// refused: `false` if the shutdown came first.
fn send(bytes: &[u8]) -> Result<bool, HostError> {
    loop {
        match sdk::write_bytes(TX, bytes) {
            Ok(_) => return Ok(true),
            Err(error) if error.status == status::OVERLOADED => {
                if !wait_on(br#"{"path":"iso/console/tx/ready","tag":"tx"}"#)? {
                    return Ok(false);
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn echo() -> Result<(), HostError> {
    loop {
        match sdk::read_bytes(RX)? {
            // The console's end.
            Some(RawRead::Bytes(bytes)) if bytes.is_empty() => return Ok(()),
            Some(RawRead::Bytes(bytes)) => {
                if !send(&bytes)? {
                    return Ok(());
                }
            }
            // Nothing yet.
            None => {
                if !wait_on(br#"{"path":"iso/console/ready","tag":"rx"}"#)? {
                    return Ok(());
                }
            }
            // `rx` answers a byte string or nothing.
            Some(RawRead::Encoded(_) | RawRead::Tagged(_)) => {
                return Err(HostError::from_diagnostic(
                    status::OTHER,
                    format!("{RX} answered a value that is not a byte string"),
                ))
            }
        }
    }
}

/// Guest export: the block's main.
#[no_mangle]
pub extern "C" fn run() -> i32 {
    match echo() {
        Ok(()) => sdk::write_typed("iso/shutdown/complete", b"{}").map_or(1, |_| 0),
        Err(error) => {
            // The diagnostic, as bytes, on the console's error stream.
            let _ = sdk::write_bytes("iso/console/err", error.message.as_bytes());
            1
        }
    }
}
