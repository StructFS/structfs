//! The `structfs` import module of the core-wasm binding: per-instance
//! host state, guest-memory transfer, reply delivery, and the `read` /
//! `write` import bodies, written once and instantiated for the
//! synchronous and the asynchronous linker.

use structfs_core_store::{
    AsyncReader, AsyncWriter, Codec, Error as StoreError, Format, Path, Reader, Record, Writer,
};
use structfs_service::handles::CancelToken;
use wasmtime::{Caller, Engine, Extern, Linker, TypedFunc};

use crate::error::{Result, RuntimeError};
use crate::protocol::{status, ErrorKind};
use crate::{ExecutionMeter, ExecutionPolicy};

/// UTF-8 diagnostics remain readable to old guests. Updated SDKs recognize the
/// versioned JSON envelope only for codec errors; other errors remain plain text.
fn host_diagnostic(error: &StoreError) -> String {
    match error.codec_diagnostic() {
        Some(codec) => {
            serde_json::json!({"structfs_error": 1, "message": error.to_string(), "codec": codec})
                .to_string()
        }
        None => error.to_string(),
    }
}

/// Host transfer budget, independent of the guest's linear-memory size.
const MAX_TRANSFER_BYTES: usize = 64 * 1024 * 1024;

/// Per-instance host state: the block's namespace plus its codec.
pub(super) struct CoreState<S, C> {
    pub(super) store: S,
    pub(super) codec: C,
    pub(super) format: Format,
    pub(super) limits: wasmtime::StoreLimits,
    /// The run's meter and its initial fuel, for samples at imports.
    pub(super) meter: Option<(ExecutionMeter, u64)>,
    pub(super) memory: Option<wasmtime::Memory>,
    /// Checked at every import: a cancelled or expired run dispatches
    /// nothing further.
    pub(super) execution: Option<(ExecutionPolicy, CancelToken)>,
}

/// What an import answers: a status and the payload for the ret record
/// (`None` zeroes it).
struct Reply {
    status: i32,
    payload: Option<Vec<u8>>,
}

impl Reply {
    fn ok(payload: Vec<u8>) -> Self {
        Self {
            status: status::OK,
            payload: Some(payload),
        }
    }

    fn error(error: &StoreError) -> Self {
        Self {
            status: ErrorKind::of(error).status(),
            payload: Some(host_diagnostic(error).into_bytes()),
        }
    }

    fn invalid_path(message: String) -> Self {
        Self {
            status: status::INVALID_PATH,
            payload: Some(message.into_bytes()),
        }
    }

    fn read<C: Codec>(
        codec: &C,
        format: &Format,
        result: std::result::Result<Option<Record>, StoreError>,
    ) -> Self {
        match result.and_then(|found| {
            found
                .map(|record| record.into_bytes(codec, format))
                .transpose()
        }) {
            Ok(Some(bytes)) => Reply::ok(bytes.to_vec()),
            Ok(None) => Reply {
                status: status::ABSENT,
                payload: None,
            },
            Err(error) => Reply::error(&error),
        }
    }

    fn written(result: std::result::Result<Path, StoreError>) -> Self {
        match result {
            Ok(path) => Reply::ok(path.to_string().into_bytes()),
            Err(error) => Reply::error(&error),
        }
    }
}

fn check_host<S, C>(caller: &Caller<'_, CoreState<S, C>>) -> wasmtime::Result<()> {
    if let Some((policy, cancel)) = &caller.data().execution {
        policy
            .ensure_active(cancel)
            .map_err(|e| wasmtime::Error::msg(e.to_string()))?;
    }
    Ok(())
}

fn sample_caller<S, C>(caller: &mut Caller<'_, CoreState<S, C>>) {
    if let Some((meter, initial)) = caller.data().meter.clone() {
        if let Some(memory) = caller.get_export("memory").and_then(|e| e.into_memory()) {
            meter.sample_wasm(
                initial.saturating_sub(caller.get_fuel().unwrap_or(initial)),
                memory.data_size(&*caller),
            );
        }
    }
}

pub(super) fn checked_range(
    ptr: usize,
    len: usize,
    memory_len: usize,
) -> wasmtime::Result<std::ops::Range<usize>> {
    if len > MAX_TRANSFER_BYTES {
        return Err(wasmtime::Error::msg("guest transfer exceeds 64 MiB limit"));
    }
    let end = ptr
        .checked_add(len)
        .filter(|end| *end <= memory_len)
        .ok_or_else(|| wasmtime::Error::msg("guest memory range out of bounds"))?;
    Ok(ptr..end)
}

fn guest_memory<S, C>(
    caller: &mut Caller<'_, CoreState<S, C>>,
) -> wasmtime::Result<wasmtime::Memory> {
    caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .ok_or_else(|| wasmtime::Error::msg("guest exports no memory"))
}

fn guest_alloc<S, C>(
    caller: &mut Caller<'_, CoreState<S, C>>,
) -> wasmtime::Result<TypedFunc<i32, i32>> {
    caller
        .get_export("block_alloc")
        .and_then(Extern::into_func)
        .ok_or_else(|| wasmtime::Error::msg("guest exports no block_alloc"))?
        .typed(&mut *caller)
}

/// Read guest memory into a Vec.
fn read_guest<S, C>(
    caller: &mut Caller<'_, CoreState<S, C>>,
    ptr: i32,
    len: i32,
) -> wasmtime::Result<Vec<u8>> {
    let memory = guest_memory(caller)?;
    let range = checked_range(
        ptr as u32 as usize,
        len as u32 as usize,
        memory.data_size(&*caller),
    )?;
    Ok(memory.data(&*caller)[range].to_vec())
}

/// The path argument of an import: a guest-contract violation traps; an
/// invalid path is an answer (status -7).
fn guest_path<S, C>(
    caller: &mut Caller<'_, CoreState<S, C>>,
    ptr: i32,
    len: i32,
) -> wasmtime::Result<std::result::Result<Path, String>> {
    let bytes = read_guest(caller, ptr, len)?;
    Ok(std::str::from_utf8(&bytes)
        .map_err(|e| format!("path is not UTF-8: {e}"))
        .and_then(|text| Path::parse(text).map_err(|e| e.to_string())))
}

fn ret_record(ptr: u32, len: u32) -> [u8; 8] {
    let mut record = [0u8; 8];
    record[..4].copy_from_slice(&ptr.to_le_bytes());
    record[4..].copy_from_slice(&len.to_le_bytes());
    record
}

/// Deliver a reply: allocate via the guest's `block_alloc` (`$call` is
/// `call` or `call_async`, the latter with `await`), copy the payload, and
/// store `{ptr, len}` at the ret pointer. Violations of the guest contract
/// trap. Evaluates to the reply's status.
macro_rules! deliver {
    ($caller:ident, $ret_ptr:expr, $reply:expr, $call:ident $(, $aw:ident)?) => {{
        let reply: Reply = $reply;
        let memory = guest_memory(&mut $caller)?;
        let ret_ptr = $ret_ptr as u32 as usize;
        checked_range(ret_ptr, 8, memory.data_size(&$caller))?;
        let payload = reply.payload.unwrap_or_default();
        if payload.len() > MAX_TRANSFER_BYTES {
            return Err(wasmtime::Error::msg("guest transfer exceeds 64 MiB limit"));
        }
        let ptr = if payload.is_empty() {
            0u32
        } else {
            let alloc = guest_alloc(&mut $caller)?;
            let ptr = alloc.$call(&mut $caller, payload.len() as i32)$(.$aw)??;
            memory.write(&mut $caller, ptr as u32 as usize, &payload)?;
            ptr as u32
        };
        memory.write(&mut $caller, ret_ptr, &ret_record(ptr, payload.len() as u32))?;
        Ok(reply.status)
    }};
}

/// The body of the `structfs.read` import, shared by both linkers.
macro_rules! read_import {
    ($caller:ident, $path_ptr:ident, $path_len:ident, $ret_ptr:ident,
     $read:ident, $call:ident $(, $aw:ident)?) => {{
        sample_caller(&mut $caller);
        check_host(&$caller)?;
        let reply = match guest_path(&mut $caller, $path_ptr, $path_len)? {
            Err(message) => Reply::invalid_path(message),
            Ok(path) => {
                let result = $caller.data_mut().store.$read(&path)$(.$aw)?;
                let state = $caller.data();
                Reply::read(&state.codec, &state.format, result)
            }
        };
        deliver!($caller, $ret_ptr, reply, $call $(, $aw)?)
    }};
}

/// The body of the `structfs.write` import, shared by both linkers.
macro_rules! write_import {
    ($caller:ident, $path_ptr:ident, $path_len:ident, $data_ptr:ident, $data_len:ident,
     $ret_ptr:ident, $write:ident, $call:ident $(, $aw:ident)?) => {{
        sample_caller(&mut $caller);
        check_host(&$caller)?;
        let reply = match guest_path(&mut $caller, $path_ptr, $path_len)? {
            Err(message) => Reply::invalid_path(message),
            Ok(path) => {
                let data = read_guest(&mut $caller, $data_ptr, $data_len)?;
                let state = $caller.data_mut();
                // Stores receive Values; the boundary carries bytes.
                match state.codec.decode(&bytes::Bytes::from(data), &state.format) {
                    Err(error) => Reply::error(&error),
                    Ok(value) => Reply::written(
                        state.store.$write(&path, Record::parsed(value))$(.$aw)?,
                    ),
                }
            }
        };
        deliver!($caller, $ret_ptr, reply, $call $(, $aw)?)
    }};
}

pub(super) fn sync_linker<S, C>(engine: &Engine) -> Result<Linker<CoreState<S, C>>>
where
    S: Reader + Writer + Send + 'static,
    C: Codec + Send + Sync + 'static,
{
    let mut linker: Linker<CoreState<S, C>> = Linker::new(engine);
    linker
        .func_wrap(
            "structfs",
            "read",
            |mut caller: Caller<'_, CoreState<S, C>>,
             path_ptr: i32,
             path_len: i32,
             ret_ptr: i32|
             -> wasmtime::Result<i32> {
                read_import!(caller, path_ptr, path_len, ret_ptr, read, call)
            },
        )
        .map_err(|e| RuntimeError::wasm("linker", e))?;
    linker
        .func_wrap(
            "structfs",
            "write",
            |mut caller: Caller<'_, CoreState<S, C>>,
             path_ptr: i32,
             path_len: i32,
             data_ptr: i32,
             data_len: i32,
             ret_ptr: i32|
             -> wasmtime::Result<i32> {
                write_import!(caller, path_ptr, path_len, data_ptr, data_len, ret_ptr, write, call)
            },
        )
        .map_err(|e| RuntimeError::wasm("linker", e))?;
    Ok(linker)
}

pub(super) fn async_linker<S, C>(engine: &Engine) -> Result<Linker<CoreState<S, C>>>
where
    S: AsyncReader + AsyncWriter + Send + 'static,
    C: Codec + Send + Sync + 'static,
{
    let mut linker: Linker<CoreState<S, C>> = Linker::new(engine);
    linker
        .func_wrap_async(
            "structfs",
            "read",
            |mut caller: Caller<'_, CoreState<S, C>>,
             (path_ptr, path_len, ret_ptr): (i32, i32, i32)| {
                Box::new(async move {
                    read_import!(caller, path_ptr, path_len, ret_ptr, read_async, call_async, await)
                })
            },
        )
        .map_err(|e| RuntimeError::wasm("linker", e))?;
    linker
        .func_wrap_async(
            "structfs",
            "write",
            |mut caller: Caller<'_, CoreState<S, C>>,
             (path_ptr, path_len, data_ptr, data_len, ret_ptr): (i32, i32, i32, i32, i32)| {
                Box::new(async move {
                    write_import!(
                        caller, path_ptr, path_len, data_ptr, data_len, ret_ptr, write_async,
                        call_async, await
                    )
                })
            },
        )
        .map_err(|e| RuntimeError::wasm("linker", e))?;
    Ok(linker)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_ranges_are_bounded_before_copying() {
        assert!(checked_range(usize::MAX, 1, usize::MAX).is_err());
        assert!(checked_range(0, MAX_TRANSFER_BYTES + 1, usize::MAX).is_err());
        assert!(checked_range(65535, 2, 65536).is_err());
        assert_eq!(checked_range(65536, 0, 65536).unwrap(), 65536..65536);
    }

    #[test]
    fn ret_records_are_little_endian_pairs() {
        assert_eq!(ret_record(1, 0x0203), [1, 0, 0, 0, 3, 2, 0, 0]);
    }

    #[test]
    fn plain_errors_stay_text_in_diagnostics() {
        let error = StoreError::overloaded("busy");
        assert_eq!(host_diagnostic(&error), error.to_string());
        let reply = Reply::error(&error);
        assert_eq!(reply.status, ErrorKind::of(&error).status());
    }
}
