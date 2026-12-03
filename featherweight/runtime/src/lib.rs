//! # featherweight-runtime
//!
//! A strawman Isotope runtime
//! ([the spec](https://github.com/StructFS/structfs/tree/main/isotope/spec)):
//! blocks are pico-processes
//! whose entire world is StructFS reads and writes.
//!
//! - **Blocks** run native Rust ([`NativeBlock`]) or core-binding wasm
//!   ([`CoreWasmBlock`]) against a per-block [`Namespace`]. Core Wasm
//!   runs on async tasks; native blocks use blocking threads. Other
//!   artifact kinds (e.g. WIT components via the `featherweight-component`
//!   adapter) register through [`RuntimeConfig::register_loader`].
//! - **Two supported ways to start guest code**: [`Runtime::instantiate`]
//!   runs an assembly (blocks wired into namespaces), and
//!   [`CoreWasmBlock::start_sync`] / [`CoreWasmBlock::start_async`] run one
//!   prepared core-wasm artifact over a host store you own and get back.
//! - **`/iso/`** ([`IsoSurface`]) is the syscall surface: identity,
//!   lifecycle, time, randomness, logging, the console ([`Console`]:
//!   bytes, readiness and the terminal), and the server protocol.
//! - **The server protocol** ([`protocol`]) makes every block a store:
//!   operations routed to a block become `{op, path, data, respond_to}`
//!   requests read from `iso/server/requests`; the block's response write
//!   resolves the caller's parked operation.
//! - **Assemblies** ([`AssemblyDef`], [`Runtime::instantiate`]) compose
//!   blocks with capability wiring; nested assembly definitions
//!   instantiate recursively (the fractal property), the public block
//!   starts eagerly, and everything else starts lazily on first access.
//!   Wires on a nested assembly's block bind its declared imports
//!   (`svc:/logger -> $logger`, or `-> sibling`).
//!
//! ## Features
//!
//! The defaults are `yaml` (YAML assembly definitions), `terminal` (the
//! host terminal behind `iso/console/tty`, through crossterm) and
//! `parallel-compilation` (Wasmtime's). `default-features = false` is the
//! lean set: the core binding, [`Namespace`], the `/iso` surface,
//! assemblies from JSON or Values, turns, checkpoints, observation and the
//! [`ManagementStore`] — whose [`ManagementStore::blocking`] facade drives
//! it all from synchronous code. Tokio stays in every build: it is the
//! runtime's scheduler. A synchronous embedder never touches it:
//! [`RuntimeConfig::standalone`] builds an executor the runtime owns.
//! `component-model` is for the WIT adapter.
//!
//! ## Example
//!
//! ```rust
//! use featherweight_runtime::{AssemblyDef, Runtime, RuntimeConfig, register_builtins};
//! use std::collections::HashMap;
//! use std::time::Duration;
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let rt = tokio::runtime::Runtime::new()?;
//! let mut config = RuntimeConfig::new(rt.handle().clone());
//! register_builtins(&mut config);
//! let runtime = Runtime::new(config);
//!
//! // JSON, or YAML with the `yaml` feature (a default).
//! let def = AssemblyDef::from_str(
//!     r#"{"assembly": "demo", "blocks": {"kv": "builtin:kv"}, "public": "kv"}"#,
//! )?;
//! let assembly = runtime.instantiate(&def, HashMap::new(), ".".as_ref())?;
//!
//! rt.block_on(async {
//!     use structfs_core_store::{path, Value};
//!     assembly.write(path!("users/alice"), Value::from("hi")).await?;
//!     let value = assembly.read(path!("users/alice")).await?;
//!     assert_eq!(value, Some(Value::from("hi")));
//!
//!     // Stop the blocks and join their tasks: a native block left running
//!     // would keep `rt` from dropping. (Dropping the last handle requests
//!     // an immediate shutdown but does not wait for it.)
//!     let report = assembly.shutdown(Duration::from_secs(5)).await;
//!     assert!(report.complete());
//!     Ok::<_, structfs_core_store::Error>(())
//! })?;
//! # drop((assembly, runtime));
//! # rt.shutdown_timeout(Duration::from_secs(5));
//! # Ok(())
//! # }
//! ```

#[doc(hidden)]
pub mod adapter;
pub mod driver;
pub use driver::{DriverContext, DriverCounter, ExecutionMeter, ExecutionUsage};
pub mod execution;
pub use execution::ExecutionScope;
pub mod admission;
pub use admission::{CallBudget, CallBudgetSnapshot, CallLimits, CallMetrics, CallUsage};
pub(crate) mod archive;
pub use archive::VerifiedItem;
pub mod assembly;
pub mod block;
pub(crate) mod breakpoint;
pub(crate) mod checkpoint;
pub mod console;
pub use console::{
    restore_host_terminal, Console, Terminal, TtyMode, TtySize, TtyState, CONSOLE_BUFFER,
    MAX_CONSOLE_READ,
};
pub mod core_wasm;
pub mod determinism;
mod error;
pub(crate) mod hash;
pub(crate) mod hold;
pub mod iso;
mod manage;
pub use manage::{BlockingManagement, ManagementStore};
pub(crate) mod meta;
pub mod metering;
pub mod namespace;
pub mod native;
pub mod protocol;
mod runtime;
pub mod session;
pub mod spawn;
pub mod stdio;
pub mod transcript;
pub(crate) mod turn;
pub(crate) mod turnstile;
pub use turnstile::blocking;

pub use assembly::{AssemblyDef, BlockDef, WireDef, WireTarget};
pub use block::{BlockId, BlockState, BlockView, FailurePolicy, ShutdownMode};
pub use core_wasm::{CoreWasmBlock, CoreWasmEngine, CoreWasmSession, NoOpStore};
pub use determinism::Determinism;
pub use error::{Result, RuntimeError};
pub use iso::{IsoSurface, LogSink, StderrLog};
pub use metering::Metering;
pub use namespace::{
    async_host_store, host_store, instanced_host_store, instanced_host_store_in,
    resumable_host_store, service_host_store, HostStore, ImportInstance, ImportInstancer,
    Namespace, Replayed, SeekResume,
};
pub use native::{register_builtins, NativeBlock, NativeBlockFactory, ShellBlock};
pub use protocol::ErrorKind;
#[doc(hidden)]
pub use runtime::LandingHook;
pub use runtime::{
    ArtifactLoader, AssemblyInstance, AssemblyRequest, Runtime, RuntimeConfig, ShutdownReport,
    StdioProvider, WasmBlockDriver,
};
pub use session::SessionEntry;
pub use spawn::{ProcStore, SpawnProtocol};
pub use stdio::{HostStdio, NullStdio, ScriptedStdio, Stdio};
pub use transcript::{
    SeekPoint, TranscriptAnswer, TranscriptEntry, TranscriptMode, TranscriptProvider,
};

mod hosting;
pub use hosting::{
    ExecutionOutcome, ExecutionOwner, ExecutionPolicy, ExecutionStartError, GrowthFailure,
};

/// Now, on the clock every deadline the runtime takes is built, checked
/// and waited on ([`ExecutionPolicy::with_deadline`], [`ExecutionScope`]):
/// Tokio's, as a `std::time::Instant`. It is `std::time::Instant::now()`
/// unless a test paused Tokio's clock, when it is the virtual now. Build a
/// deadline as `now() + timeout`, never from `std::time::Instant::now()`,
/// so it stays on one clock either way. (Re-exported from
/// `structfs_service`: a host needs no dependency of its own for it.)
pub use structfs_service::now;
