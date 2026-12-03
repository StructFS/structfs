//! The `structfs` import module of the core-wasm binding: per-instance
//! host state, guest-memory transfer, reply delivery, and the `read` /
//! `write` import bodies (and their byte-payload forms, `read_bytes` /
//! `write_bytes`), written once and added to a synchronous or an
//! asynchronous linker — the runtime's own, or an adapter's
//! ([`add_to_linker`], [`add_to_linker_async`]).

use structfs_core_store::{
    AsyncReader, AsyncWriter, Codec, CodecErrorKind, CodecOperation, Error as StoreError, Format,
    Path, Reader, Record, Value, Writer,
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

/// Whether `error` is an encoder's refusal of a value its format has no
/// form for — what a `TAGGED` answer replaces.
fn uncarried(error: &StoreError) -> bool {
    matches!(
        error,
        StoreError::Codec {
            kind: CodecErrorKind::UnsupportedValue,
            operation: CodecOperation::Encode,
            ..
        }
    )
}

/// Host transfer budget, independent of the guest's linear-memory size.
const MAX_TRANSFER_BYTES: usize = 64 * 1024 * 1024;

/// What one guest instance's `structfs.read` / `structfs.write` imports
/// act on: the block's namespace (or any store), the codec and format
/// that turn the bytes crossing the boundary into the values stores take,
/// and, optionally, the meter sampled and the execution checked at every
/// import.
///
/// Keep it in the Wasmtime store's data and hand [`add_to_linker`] (or
/// [`add_to_linker_async`]) a function that finds it there.
pub struct CoreImports<S, C> {
    pub(super) store: S,
    pub(super) codec: C,
    pub(super) format: Format,
    /// The run's meter and its initial fuel, for samples at imports.
    pub(super) meter: Option<(ExecutionMeter, u64)>,
    /// Fuel consumed under earlier grants ([`CoreImports::refueled`]).
    pub(super) fuel_spent: u64,
    /// Checked at every import: a cancelled or expired run dispatches
    /// nothing further.
    pub(super) execution: Option<(ExecutionPolicy, CancelToken)>,
    /// Where the guest's stamp is kept, read at every import (spec 16, *The
    /// stamp*).
    pub(super) stamp: Option<std::sync::Arc<crate::turn::StampSlot>>,
    /// The guest's counter globals, once looked up.
    pub(super) stamp_global: Option<Counters>,
    /// The memory pages replies were written into since the last capture
    /// took them, when a turn-driven Block's driver tracks them.
    pub(super) host_written: Option<std::collections::BTreeSet<u32>>,
    /// While an observation turn runs (spec 16, *The observation arena*):
    /// its arena, and the bytes the host wrote into it.
    pub(super) observing: Option<Observing>,
}

/// An observation turn's imports: every ret record and every `block_alloc`
/// result must lie inside the arena (an import outside it is refused
/// `permission_denied`, its answer not delivered), and the host's writes
/// are kept by byte range.
pub(crate) struct Observing {
    pub(crate) arena: std::ops::Range<usize>,
    pub(crate) wrote: Vec<std::ops::Range<usize>>,
}

impl Observing {
    pub(crate) fn new(arena: std::ops::Range<usize>) -> Self {
        Self {
            arena,
            wrote: Vec::new(),
        }
    }

    /// Whether `len` bytes at `at` lie inside the arena.
    fn holds(&self, at: usize, len: usize) -> bool {
        at >= self.arena.start && at.saturating_add(len) <= self.arena.end
    }
}

impl<S, C> CoreImports<S, C> {
    /// Imports over `store`, decoding written bytes and encoding read
    /// values with `codec` in `format` (the block's declared
    /// serialization). Unmetered and ungoverned until configured.
    pub fn new(store: S, codec: C, format: Format) -> Self {
        Self {
            store,
            codec,
            format,
            meter: None,
            fuel_spent: 0,
            execution: None,
            stamp: None,
            stamp_global: None,
            host_written: None,
            observing: None,
        }
    }

    /// Note that a reply wrote `len` bytes at `at` (tracked only when a
    /// driver asked for it): by byte range in an observation turn, by page
    /// otherwise.
    pub(super) fn host_wrote(&mut self, at: usize, len: usize) {
        if len == 0 {
            return;
        }
        if let Some(observing) = &mut self.observing {
            observing.wrote.push(at..at + len);
            return;
        }
        let Some(pages) = &mut self.host_written else {
            return;
        };
        let page = crate::archive::PAGE_SIZE;
        for index in at / page..=(at + len - 1) / page {
            pages.insert(index as u32);
        }
    }

    /// Read the guest's exported `turn_stamp` into `slot` at every import,
    /// before the operation is dispatched.
    pub(crate) fn stamped(mut self, slot: Option<std::sync::Arc<crate::turn::StampSlot>>) -> Self {
        self.stamp = slot;
        self
    }

    /// Sample the guest's consumed fuel and linear-memory size into
    /// `meter` at every import. `initial_fuel` is the fuel the Wasmtime
    /// store holds when the run starts: consumed = what earlier grants
    /// used ([`CoreImports::refueled`]) + `initial_fuel` - remaining.
    ///
    /// The engine must consume fuel ([`crate::adapter::configure_engine`]
    /// turns it on): a metered import on an engine without fuel traps
    /// rather than report nothing consumed.
    pub fn metered(mut self, meter: ExecutionMeter, initial_fuel: u64) -> Self {
        self.meter = Some((meter, initial_fuel));
        self.fuel_spent = 0;
        self
    }

    /// A driver that grants fuel per turn calls this when it sets the
    /// store's fuel to `fuel`, with the fuel `remaining` before it did, so
    /// samples keep counting the whole run rather than restarting at each
    /// grant. A no-op when the imports are not metered.
    pub fn refueled(&mut self, remaining: u64, fuel: u64) {
        if let Some((_, grant)) = &mut self.meter {
            self.fuel_spent = self
                .fuel_spent
                .saturating_add(grant.saturating_sub(remaining));
            *grant = fuel;
        }
    }

    /// Check `policy`'s deadline and `cancel` at every import: once
    /// either has passed, the import traps instead of dispatching.
    pub fn governed(mut self, policy: ExecutionPolicy, cancel: CancelToken) -> Self {
        self.execution = Some((policy, cancel));
        self
    }

    /// The store the imports act on.
    pub fn store(&self) -> &S {
        &self.store
    }

    /// The store the imports act on, mutably (between guest calls).
    pub fn store_mut(&mut self) -> &mut S {
        &mut self.store
    }

    /// Give the store back.
    pub fn into_store(self) -> S {
        self.store
    }
}

/// Per-instance host state of the runtime's own runs: the imports plus
/// the store's limiter and the instance's memory, for final accounting.
pub(super) struct CoreState<S, C> {
    pub(super) imports: CoreImports<S, C>,
    pub(super) limits: crate::adapter::BlockLimiter,
    pub(super) memory: Option<wasmtime::Memory>,
}

/// Finds the imports' state in a Wasmtime store's data.
type Get<T, S, C> = fn(&mut T) -> &mut CoreImports<S, C>;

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

    const ABSENT: Self = Self {
        status: status::ABSENT,
        payload: None,
    };

    /// A `read_bytes` answer for a value that is not a byte string: in the
    /// declared serialization, status `NOT_BYTES`; or, where that
    /// serialization cannot carry it (its encoder refuses it,
    /// `unsupported_value`: a byte string or a non-finite float inside it
    /// under plain JSON, a CBOR or FlexBuffers refusal), in Value JSON v1,
    /// status `TAGGED` — the one read's answer, never dropped for a codec
    /// error (spec 11, *Values the serialization cannot carry*). A plain
    /// `read` keeps v1's answer, the codec error.
    fn encoded<C: Codec>(codec: &C, format: &Format, value: &Value) -> Self {
        match codec.encode(value, format) {
            Ok(bytes) => Self {
                status: status::NOT_BYTES,
                payload: Some(bytes.to_vec()),
            },
            Err(error) if uncarried(&error) && *format != Format::VALUE_JSON => {
                match structfs_serde_store::ValueJsonCodec.encode(value, &Format::VALUE_JSON) {
                    Ok(bytes) => Self {
                        status: status::TAGGED,
                        payload: Some(bytes.to_vec()),
                    },
                    Err(_) => Self::error(&error),
                }
            }
            Err(error) => Self::error(&error),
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
            Ok(Some(bytes)) => Self::ok(bytes.to_vec()),
            Ok(None) => Self::ABSENT,
            Err(error) => Self::error(&error),
        }
    }

    /// A `read_bytes` answer (spec 11, *Byte payloads*): a byte string's
    /// bytes as they are (a store's opaque `application/octet-stream`
    /// record included); any other value as [`Reply::encoded`] says, so the
    /// guest has it without reading again (a read may consume).
    fn read_bytes<C: Codec>(
        codec: &C,
        format: &Format,
        result: std::result::Result<Option<Record>, StoreError>,
    ) -> Self {
        match result {
            Err(error) => Self::error(&error),
            Ok(None) => Self::ABSENT,
            Ok(Some(Record::Raw {
                bytes, format: at, ..
            })) if at == Format::OCTET_STREAM => Self::ok(bytes.to_vec()),
            Ok(Some(record)) => match record.into_value(codec as &dyn Codec) {
                Ok(Value::Bytes(bytes)) => Self::ok(bytes),
                Ok(value) => Self::encoded(codec, format, &value),
                Err(error) => Self::error(&error),
            },
        }
    }

    fn written(result: std::result::Result<Path, StoreError>) -> Self {
        match result {
            Ok(path) => Reply::ok(path.to_string().into_bytes()),
            Err(error) => Reply::error(&error),
        }
    }
}

fn check_host<T, S, C>(caller: &mut Caller<'_, T>, get: Get<T, S, C>) -> wasmtime::Result<()> {
    if let Some((policy, cancel)) = &get(caller.data_mut()).execution {
        policy
            .ensure_active(cancel)
            .map_err(|e| wasmtime::Error::msg(e.to_string()))?;
    }
    Ok(())
}

fn sample_caller<T, S, C>(caller: &mut Caller<'_, T>, get: Get<T, S, C>) -> wasmtime::Result<()> {
    let imports = get(caller.data_mut());
    let spent = imports.fuel_spent;
    if let Some((meter, initial)) = imports.meter.clone() {
        let remaining = caller.get_fuel().map_err(|_| {
            wasmtime::Error::msg(
                "metered imports need an engine that consumes fuel \
                 (adapter::configure_engine)",
            )
        })?;
        if let Some(memory) = caller.get_export("memory").and_then(|e| e.into_memory()) {
            meter.sample_wasm(
                spent.saturating_add(initial.saturating_sub(remaining)),
                memory.data_size(&*caller),
            );
        }
    }
    Ok(())
}

/// A guest's counter globals (spec 16, *The stamp*), looked up by name:
/// `turn_stamp` alone for a Block with one unit, every declared unit's
/// counter (by unit name, in index order) for one with several.
#[derive(Clone)]
pub(crate) struct Counters {
    globals: Vec<(String, Option<wasmtime::Global>)>,
    multi: bool,
}

impl Counters {
    /// Look up `units`' counters (none given: `turn_stamp` alone) with
    /// `global`, which finds an exported global by name.
    pub(crate) fn resolve(
        units: Option<&[crate::turn::UnitDecl]>,
        mut global: impl FnMut(&str) -> Option<wasmtime::Global>,
    ) -> Self {
        match units {
            Some(units) if units.len() > 1 => Self {
                globals: units
                    .iter()
                    .map(|unit| (unit.name.clone(), global(&unit.counter)))
                    .collect(),
                multi: true,
            },
            _ => Self {
                globals: vec![(String::new(), global(crate::turn::TURN_STAMP))],
                multi: false,
            },
        }
    }

    /// The counters' values now: the Block's stamp, `None` when it exports
    /// no `turn_stamp` (a negative value, which the stamp's contract rules
    /// out, reads as none).
    pub(crate) fn read(&self, store: impl wasmtime::AsContextMut) -> Option<Stamp> {
        let mut store = store;
        let mut value = |global: &Option<wasmtime::Global>| match global.as_ref()?.get(&mut store) {
            wasmtime::Val::I64(n) => u64::try_from(n).ok(),
            _ => None,
        };
        if !self.multi {
            return value(&self.globals[0].1).map(Stamp::One);
        }
        self.globals
            .iter()
            .map(|(unit, global)| Some((unit.clone(), value(global)?)))
            .collect::<Option<_>>()
            .map(Stamp::Units)
    }
}

/// Keep the guest's current stamp where the namespace stamps the operation
/// about to be dispatched.
fn record_stamp<T, S, C>(caller: &mut Caller<'_, T>, get: Get<T, S, C>) {
    let imports = get(caller.data_mut());
    let Some(slot) = imports.stamp.clone() else {
        return;
    };
    // Looked up by name once, at the first import; a module that exports
    // none is remembered as such.
    let counters = match imports.stamp_global.take() {
        Some(counters) => counters,
        None => {
            let units = slot.units();
            Counters::resolve(units.as_deref(), |name| {
                caller.get_export(name).and_then(Extern::into_global)
            })
        }
    };
    slot.set(counters.read(&mut *caller));
    get(caller.data_mut()).stamp_global = Some(counters);
}

use crate::transcript::Stamp;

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

fn guest_memory<T>(caller: &mut Caller<'_, T>) -> wasmtime::Result<wasmtime::Memory> {
    caller
        .get_export("memory")
        .and_then(Extern::into_memory)
        .ok_or_else(|| wasmtime::Error::msg("guest exports no memory"))
}

fn guest_alloc<T>(caller: &mut Caller<'_, T>) -> wasmtime::Result<TypedFunc<i32, i32>> {
    caller
        .get_export("block_alloc")
        .and_then(Extern::into_func)
        .ok_or_else(|| wasmtime::Error::msg("guest exports no block_alloc"))?
        .typed(&mut *caller)
}

/// Read guest memory into a Vec.
fn read_guest<T>(caller: &mut Caller<'_, T>, ptr: i32, len: i32) -> wasmtime::Result<Vec<u8>> {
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
fn guest_path<T>(
    caller: &mut Caller<'_, T>,
    ptr: i32,
    len: i32,
) -> wasmtime::Result<std::result::Result<Path, String>> {
    let bytes = read_guest(caller, ptr, len)?;
    Ok(std::str::from_utf8(&bytes)
        .map_err(|e| format!("path is not UTF-8: {e}"))
        .and_then(|text| Path::parse(text).map_err(|e| e.to_string())))
}

/// In an observation turn, an import whose ret record lies outside the
/// arena is refused before it is dispatched (spec 16): nothing is written.
fn outside_arena<S, C>(imports: &CoreImports<S, C>, ret_ptr: i32) -> bool {
    imports
        .observing
        .as_ref()
        .is_some_and(|observing| !observing.holds(ret_ptr as u32 as usize, 8))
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
    ($caller:ident, $get:ident, $ret_ptr:expr, $reply:expr, $call:ident $(, $aw:ident)?) => {{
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
            if ptr == 0 {
                // Spec 11: a null block_alloc is a guest-contract
                // violation; never write through it.
                return Err(wasmtime::Error::msg(format!(
                    "guest block_alloc returned 0 for {} bytes",
                    payload.len()
                )));
            }
            // In an observation turn the answer lands in the arena, or not
            // at all (spec 16): the ret record (inside it) reads empty.
            if $get($caller.data_mut())
                .observing
                .as_ref()
                .is_some_and(|observing| !observing.holds(ptr as u32 as usize, payload.len()))
            {
                memory.write(&mut $caller, ret_ptr, &ret_record(0, 0))?;
                $get($caller.data_mut()).host_wrote(ret_ptr, 8);
                return Ok(status::PERMISSION_DENIED);
            }
            memory.write(&mut $caller, ptr as u32 as usize, &payload)?;
            ptr as u32
        };
        memory.write(&mut $caller, ret_ptr, &ret_record(ptr, payload.len() as u32))?;
        // The pages the host wrote, which no guest tracking sees (spec 16,
        // *Incremental capture and the trusted hint*).
        let imports = $get($caller.data_mut());
        imports.host_wrote(ptr as usize, payload.len());
        imports.host_wrote(ret_ptr, 8);
        Ok(reply.status)
    }};
}

/// The body of the `structfs.read` import (`$answer` is `Reply::read`) and
/// of `structfs.read_bytes` (`Reply::read_bytes`), shared by both linkers.
macro_rules! read_import {
    ($caller:ident, $get:ident, $path_ptr:ident, $path_len:ident, $ret_ptr:ident,
     $answer:ident, $read:ident, $call:ident $(, $aw:ident)?) => {{
        sample_caller(&mut $caller, $get)?;
        check_host(&mut $caller, $get)?;
        record_stamp(&mut $caller, $get);
        if outside_arena($get($caller.data_mut()), $ret_ptr) {
            return Ok(status::PERMISSION_DENIED);
        }
        let reply = match guest_path(&mut $caller, $path_ptr, $path_len)? {
            Err(message) => Reply::invalid_path(message),
            Ok(path) => {
                let result = $get($caller.data_mut()).store.$read(&path)$(.$aw)?;
                let state = $get($caller.data_mut());
                Reply::$answer(&state.codec, &state.format, result)
            }
        };
        deliver!($caller, $get, $ret_ptr, reply, $call $(, $aw)?)
    }};
}

/// The body of the `structfs.write` import (`$raw` false) and of
/// `structfs.write_bytes` (`$raw` true: the payload is the byte string
/// itself, no codec involved), shared by both linkers.
macro_rules! write_import {
    ($caller:ident, $get:ident, $path_ptr:ident, $path_len:ident, $data_ptr:ident,
     $data_len:ident, $ret_ptr:ident, $raw:expr, $write:ident, $call:ident $(, $aw:ident)?) => {{
        sample_caller(&mut $caller, $get)?;
        check_host(&mut $caller, $get)?;
        record_stamp(&mut $caller, $get);
        if outside_arena($get($caller.data_mut()), $ret_ptr) {
            return Ok(status::PERMISSION_DENIED);
        }
        let reply = match guest_path(&mut $caller, $path_ptr, $path_len)? {
            Err(message) => Reply::invalid_path(message),
            Ok(path) => {
                let data = read_guest(&mut $caller, $data_ptr, $data_len)?;
                let state = $get($caller.data_mut());
                // Stores receive Values; the boundary carries bytes, decoded
                // in the declared serialization or, raw, taken as they are.
                let decoded = if $raw {
                    Ok(Value::Bytes(data))
                } else {
                    state.codec.decode(&bytes::Bytes::from(data), &state.format)
                };
                match decoded {
                    Err(error) => Reply::error(&error),
                    Ok(value) => Reply::written(
                        state.store.$write(&path, Record::parsed(value))$(.$aw)?,
                    ),
                }
            }
        };
        deliver!($caller, $get, $ret_ptr, reply, $call $(, $aw)?)
    }};
}

/// Add the core binding's imports (spec 11) to `linker`, over a
/// synchronous store: `structfs.read` and `structfs.write`, and their
/// byte-payload forms `structfs.read_bytes` and `structfs.write_bytes`
/// (spec 11, *Byte payloads*). `get` finds the [`CoreImports`] in the
/// Wasmtime store's data.
///
/// This is the binding the runtime's own runs use, with every check they
/// make: guest ranges are validated before copying, a transfer is capped
/// at 64 MiB either way, replies are delivered through the guest's
/// `block_alloc`, errors cross as the typed status codes, and — when the
/// imports are [`metered`](CoreImports::metered) or
/// [`governed`](CoreImports::governed) — every import samples the meter
/// and refuses to dispatch once the run is cancelled or past its
/// deadline. An adapter that wants this binding with its own run loop
/// (turns instead of one `run()` call, say) adds it to its own linker and
/// keeps only the loop.
///
/// The linker is the re-exported [`crate::adapter::wasmtime`]'s, so this
/// follows that engine release, outside the crate's semver contract as
/// the other [`crate::adapter`] hooks are. Configure its engine with
/// [`crate::adapter::configure_engine`] (fuel and epochs are on, so arm
/// every store). Use [`add_to_linker_async`] for an asynchronous store —
/// a block's [`crate::Namespace`] in a driver.
///
/// The imports do not limit memory: the store's limiter does. Keep a
/// [`crate::adapter::BlockLimiter`] in the store data, built from the
/// block's manifest with [`crate::adapter::BlockLimiter::for_manifest`],
/// and install it (`store.limiter(|data| &mut data.limiter)`), so the
/// block's declared `memory.max` applies as in the runtime's own bindings
/// (spec 11, *Declared memory*).
///
/// ```
/// use featherweight_runtime::adapter::{self, wasmtime, BlockLimiter, MemoryBudget};
/// use featherweight_runtime::core_wasm::{self, CoreImports};
/// use structfs_core_store::{path, Format, MemoryStore, Reader, Value};
/// use structfs_serde_store::JsonCodec;
///
/// // The driver's own store data: the imports' state and the limiter.
/// struct Turns {
///     imports: CoreImports<MemoryStore, JsonCodec>,
///     limiter: BlockLimiter,
/// }
///
/// // A guest driven in turns: each `turn` writes the JSON text `7`
/// // to `ticks`, and the reply (the written path) lands in memory
/// // `block_alloc` hands out (a bump allocator rounding to 8).
/// const GUEST: &str = r#"(module
///   (import "structfs" "write" (func $write (param i32 i32 i32 i32 i32) (result i32)))
///   (memory (export "memory") 1)
///   (global $bump (mut i32) (i32.const 4096))
///   (func (export "block_alloc") (param $len i32) (result i32)
///     (global.get $bump)
///     (global.set $bump (i32.and (i32.add (i32.add (global.get $bump) (local.get $len))
///                                         (i32.const 7))
///                                (i32.const -8))))
///   (data (i32.const 1024) "ticks")
///   (data (i32.const 1040) "7")
///   (func (export "turn") (result i32)
///     (call $write (i32.const 1024) (i32.const 5) (i32.const 1040) (i32.const 1)
///                  (i32.const 1056))))"#;
/// // The block's manifest, read before wiring; it declares 1 MiB.
/// let manifest = br#"{"serialization":"application/json","memory":{"max":1048576}}"#;
///
/// let mut config = wasmtime::Config::new();
/// adapter::configure_engine(&mut config);
/// let engine = wasmtime::Engine::new(&config).unwrap();
/// let mut linker = wasmtime::Linker::<Turns>::new(&engine);
/// core_wasm::add_to_linker(&mut linker, |turns| &mut turns.imports).unwrap();
///
/// let imports = CoreImports::new(MemoryStore::new(), JsonCodec, Format::JSON);
/// let limiter = BlockLimiter::for_manifest(manifest, &MemoryBudget::default(), true)
///     .unwrap()
///     .single_instance();
/// let mut store = wasmtime::Store::new(&engine, Turns { imports, limiter });
/// store.limiter(|turns| &mut turns.limiter);
/// adapter::arm_store(&mut store, Some(1_000_000), false, || Ok(())).unwrap();
/// let module = wasmtime::Module::new(&engine, GUEST).unwrap();
/// let instance = linker.instantiate(&mut store, &module).unwrap();
/// let turn = instance.get_typed_func::<(), i32>(&mut store, "turn").unwrap();
///
/// // The driver's loop: three turns, each answered status 0.
/// for _ in 0..3 {
///     assert_eq!(turn.call(&mut store, ()).unwrap(), 0);
/// }
/// let ticks = store.data_mut().imports.store_mut().read(&path!("ticks")).unwrap();
/// assert_eq!(ticks.unwrap().as_value(), Some(&Value::Integer(7)));
/// ```
pub fn add_to_linker<T, S, C>(
    linker: &mut Linker<T>,
    get: fn(&mut T) -> &mut CoreImports<S, C>,
) -> Result<()>
where
    T: Send + 'static,
    S: Reader + Writer + Send + 'static,
    C: Codec + Send + Sync + 'static,
{
    linker
        .func_wrap(
            "structfs",
            "read",
            move |mut caller: Caller<'_, T>,
                  path_ptr: i32,
                  path_len: i32,
                  ret_ptr: i32|
                  -> wasmtime::Result<i32> {
                read_import!(caller, get, path_ptr, path_len, ret_ptr, read, read, call)
            },
        )
        .map_err(|e| RuntimeError::wasm("linker", e))?;
    linker
        .func_wrap(
            "structfs",
            "read_bytes",
            move |mut caller: Caller<'_, T>,
                  path_ptr: i32,
                  path_len: i32,
                  ret_ptr: i32|
                  -> wasmtime::Result<i32> {
                read_import!(caller, get, path_ptr, path_len, ret_ptr, read_bytes, read, call)
            },
        )
        .map_err(|e| RuntimeError::wasm("linker", e))?;
    for (name, raw) in [("write", false), ("write_bytes", true)] {
        linker
            .func_wrap(
                "structfs",
                name,
                move |mut caller: Caller<'_, T>,
                      path_ptr: i32,
                      path_len: i32,
                      data_ptr: i32,
                      data_len: i32,
                      ret_ptr: i32|
                      -> wasmtime::Result<i32> {
                    write_import!(
                        caller, get, path_ptr, path_len, data_ptr, data_len, ret_ptr, raw, write,
                        call
                    )
                },
            )
            .map_err(|e| RuntimeError::wasm("linker", e))?;
    }
    Ok(())
}

/// [`add_to_linker`] over an asynchronous store: an import that parks
/// suspends the Wasmtime fiber, so a parked guest owns no thread. Call
/// the guest with `call_async`.
pub fn add_to_linker_async<T, S, C>(
    linker: &mut Linker<T>,
    get: fn(&mut T) -> &mut CoreImports<S, C>,
) -> Result<()>
where
    T: Send + 'static,
    S: AsyncReader + AsyncWriter + Send + 'static,
    C: Codec + Send + Sync + 'static,
{
    linker
        .func_wrap_async(
            "structfs",
            "read",
            move |mut caller: Caller<'_, T>, (path_ptr, path_len, ret_ptr): (i32, i32, i32)| {
                Box::new(async move {
                    read_import!(
                        caller, get, path_ptr, path_len, ret_ptr, read, read_async, call_async,
                        await
                    )
                })
            },
        )
        .map_err(|e| RuntimeError::wasm("linker", e))?;
    linker
        .func_wrap_async(
            "structfs",
            "read_bytes",
            move |mut caller: Caller<'_, T>, (path_ptr, path_len, ret_ptr): (i32, i32, i32)| {
                Box::new(async move {
                    read_import!(
                        caller, get, path_ptr, path_len, ret_ptr, read_bytes, read_async,
                        call_async, await
                    )
                })
            },
        )
        .map_err(|e| RuntimeError::wasm("linker", e))?;
    for (name, raw) in [("write", false), ("write_bytes", true)] {
        linker
            .func_wrap_async(
                "structfs",
                name,
                move |mut caller: Caller<'_, T>,
                      (path_ptr, path_len, data_ptr, data_len, ret_ptr): (
                    i32,
                    i32,
                    i32,
                    i32,
                    i32,
                )| {
                    Box::new(async move {
                        write_import!(
                            caller,
                            get,
                            path_ptr,
                            path_len,
                            data_ptr,
                            data_len,
                            ret_ptr,
                            raw,
                            write_async,
                            call_async,
                            await
                        )
                    })
                },
            )
            .map_err(|e| RuntimeError::wasm("linker", e))?;
    }
    Ok(())
}

pub(super) fn sync_linker<S, C>(engine: &Engine) -> Result<Linker<CoreState<S, C>>>
where
    S: Reader + Writer + Send + 'static,
    C: Codec + Send + Sync + 'static,
{
    let mut linker = Linker::<CoreState<S, C>>::new(engine);
    add_to_linker(&mut linker, |state| &mut state.imports)?;
    Ok(linker)
}

pub(super) fn async_linker<S, C>(engine: &Engine) -> Result<Linker<CoreState<S, C>>>
where
    S: AsyncReader + AsyncWriter + Send + 'static,
    C: Codec + Send + Sync + 'static,
{
    let mut linker = Linker::<CoreState<S, C>>::new(engine);
    add_to_linker_async(&mut linker, |state| &mut state.imports)?;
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

    /// A value the declared serialization cannot carry crosses to
    /// `read_bytes` in Value JSON v1, status 3 (a plain `read` keeps its
    /// codec error); one it can carry answers as before; and `read_bytes`
    /// takes a store's opaque octet-stream record as the bytes it is.
    #[test]
    fn uncarried_values_cross_tagged_and_octet_streams_as_bytes() {
        use structfs_serde_store::{MultiCodec, ValueJsonCodec};
        let codec = MultiCodec::standard();
        let datagram = Value::Map(
            [
                ("bytes".to_string(), Value::Bytes(vec![0, 255])),
                ("from".to_string(), Value::from("10.0.0.1:53")),
            ]
            .into(),
        );
        let tagged = |value: &Value| {
            ValueJsonCodec
                .encode(value, &Format::VALUE_JSON)
                .unwrap()
                .to_vec()
        };
        let found = |value: &Value| Ok(Some(Record::parsed(value.clone())));
        for value in [datagram.clone(), Value::Float(f64::NAN)] {
            let raw = Reply::read_bytes(&codec, &Format::JSON, found(&value));
            assert_eq!(raw.status, status::TAGGED, "{value:?}");
            assert_eq!(raw.payload, Some(tagged(&value)));
            // A plain `read` keeps v1's answer: the codec error.
            let plain = Reply::read(&codec, &Format::JSON, found(&value));
            assert_eq!(plain.status, status::OTHER, "{value:?}");
        }
        // Formats that carry it answer it as ever.
        let cbor = Reply::read(&codec, &Format::CBOR, found(&datagram));
        assert_eq!(cbor.status, status::OK);
        assert_eq!(
            cbor.payload,
            Some(codec.encode(&datagram, &Format::CBOR).unwrap().to_vec())
        );
        let cbor = Reply::read_bytes(&codec, &Format::CBOR, found(&datagram));
        assert_eq!(cbor.status, status::NOT_BYTES);
        let not_bytes = Reply::read_bytes(&codec, &Format::VALUE_JSON, found(&datagram));
        assert_eq!(not_bytes.status, status::NOT_BYTES);
        assert_eq!(not_bytes.payload, Some(tagged(&datagram)));
        // A store's refusal stays one.
        let refused = Reply::read(&codec, &Format::JSON, Err(StoreError::overloaded("busy")));
        assert_eq!(refused.status, status::OVERLOADED);
        // An opaque octet-stream record is a byte string to `read_bytes`.
        let opaque = Reply::read_bytes(
            &codec,
            &Format::JSON,
            Ok(Some(Record::raw(vec![7u8, 8], Format::OCTET_STREAM))),
        );
        assert_eq!(opaque.status, status::OK);
        assert_eq!(opaque.payload, Some(vec![7, 8]));
    }

    #[test]
    fn plain_errors_stay_text_in_diagnostics() {
        let error = StoreError::overloaded("busy");
        assert_eq!(host_diagnostic(&error), error.to_string());
        let reply = Reply::error(&error);
        assert_eq!(reply.status, ErrorKind::of(&error).status());
    }
}
