//! # StructFS
//!
//! A uniform interface for accessing data through read/write operations on paths.
//!
//! StructFS is two verbs and a noun: **read**, **write**, **path**. All data access —
//! including mount management, HTTP requests, and configuration — happens through the
//! same read/write interface on paths.
//!
//! ## Quick Start
//!
//! ```rust
//! use structfs::{path, MemoryStore, Reader, Record, Value, Writer};
//!
//! let mut store = MemoryStore::new();
//! store.write(&path!("greeting"), Record::parsed(Value::from("hello")))?;
//! assert!(store.read(&path!("greeting"))?.is_some());
//! # Ok::<(), structfs::Error>(())
//! ```
//!
//! ## Layout: one path per item
//!
//! Every item has exactly one path in this crate:
//!
//! - **The root** holds the core vocabulary of `structfs-core-store`: the
//!   [`Reader`]/[`Writer`]/[`Store`] traits, [`Path`], [`PathComponent`],
//!   [`path!`], [`Value`], [`Record`], [`Format`], [`Error`], [`MemoryStore`],
//!   the combinators ([`ReadOnly`], [`Cascade`] with its [`Layer`],
//!   [`Shared`], [`Rooted`], [`Masked`]), mounting ([`MountStore`], [`OverlayStore`]) and the
//!   [`conformance`] checks. With the `async` feature the root also holds the
//!   async and detached trait families (`AsyncReader`, `DetachedReader`,
//!   `SharedReader`, …). [`Bytes`] is the `bytes` crate's type, re-exported
//!   because [`Record::raw`] takes it.
//! - **Supporting core modules** are always present: [`ll`] (the byte
//!   layer), [`pattern`] (component-wise path matching) and [`path_serde`]
//!   (serde `with` helpers for [`Path`] fields).
//! - **Every feature-gated area is a module named after its feature**, and its
//!   items appear only there: `structfs::typed::JsonCodec`, never
//!   `structfs::JsonCodec`.
//! - `typed`, `persist`, `net` and `os` list their items one by one, because
//!   those crates also re-export core types for their own callers.
//!   `service`, `state` and `network` re-export nothing from other crates,
//!   so each is aliased whole (`structfs::service` *is* `structfs_service`,
//!   handles included at `structfs::service::handles`; capability profiles
//!   are `structfs::state::profiles`; `structfs::network` is `structfs_net`)
//!   without creating a second path to anything.
//!
//! Module names are chosen so that `use structfs::*;` never shadows a
//! well-known crate: there is no `structfs::serde`, `structfs::http`,
//! `structfs::json` or `structfs::sys`, so glob imports sit beside `serde`,
//! `http` and friends without ambiguity:
//!
//! ```rust
//! use structfs::*;
//! use serde::{Deserialize, Serialize};
//!
//! #[derive(Serialize, Deserialize)]
//! struct Greeting {
//!     text: String,
//! }
//!
//! let mut store = MemoryStore::new();
//! store.write(&path!("greeting"), Record::parsed(Value::from("hello")))?;
//! # let _ = Greeting { text: String::new() };
//! # Ok::<(), Error>(())
//! ```
//!
//! ## Persisting a cascade's layer
//!
//! A [`Cascade`] keeps its overrides and deletes in a [`Layer`], which is a
//! value: [`Cascade::persisted`] keeps it at a path in any store, writing
//! each change there before the cascade shows it. With `persist`, a
//! [`persist::BackedStore`] at [`persist::Durability::Synced`] makes every
//! acknowledged change durable, and it comes back after a restart:
//!
//! ```rust
//! # #[cfg(feature = "persist")] {
//! use structfs::persist::{BackedStore, Durability, JsonFileBacking};
//! use structfs::{path, Cascade, MemoryStore, Reader, Record, Value, Writer};
//!
//! let file = std::env::temp_dir().join(format!("structfs-layer-{}.json", std::process::id()));
//! let defaults = || {
//!     let mut store = MemoryStore::new();
//!     store.write(&path!("font"), Record::parsed(Value::from("mono"))).unwrap();
//!     store
//! };
//! let saved = || BackedStore::open(JsonFileBacking::new(&file).with_durability(Durability::Synced));
//!
//! let mut config = Cascade::persisted(defaults(), saved()?, path!("layers/config"))?;
//! // Synced to the file before the write returns.
//! config.write(&path!("font"), Record::parsed(Value::Null))?;
//! drop(config);
//!
//! // After a restart: the delete still holds.
//! let mut config = Cascade::persisted(defaults(), saved()?, path!("layers/config"))?;
//! assert!(config.read(&path!("font"))?.is_none());
//! # std::fs::remove_file(&file).ok();
//! # }
//! # Ok::<(), structfs::Error>(())
//! ```
//!
//! ## Features
//!
//! Default features expose only the core interface. Everything else is opt-in:
//!
//! | Feature | Module | What it adds | Implies |
//! |---------|--------|--------------|---------|
//! | `async` | root | Async and detached trait families; async helpers in `typed` | |
//! | `typed` | `typed` (`structfs-serde-store`) | Serde-typed access, codecs, [`Value`] conversions, `Limits` | |
//! | `persist` | `persist` (`structfs-json-store`) | `BackedStore`, `LogStore` and their file/memory backings | `typed` |
//! | `net` | `net` (`structfs-http`) | Portable HTTP schema: request/response/status types, SSE framing, errors | |
//! | `net-blocking` | `net` | Native blocking HTTP stores and `BlockingReqwestExecutor` | `net` |
//! | `net-streaming` | `net::streaming` | Native async streaming executor | `net`, `async` |
//! | `os` | `os` (`structfs-sys`) | `SysStore` — env, time, random, proc, fs, docs | |
//! | `service` | `service` (`structfs-service`) | Portable: `service::handles` (handle stores, gates, cancellation, duplex streams) and `service::Page` | `async` |
//! | `service-runtime` | `service` | Native: routing, call contexts, owners and supervisors, adapters, owned tails | `service` |
//! | `state` | `state` (`structfs-state`) | Revisioned state, bounded observation and `state::profiles` (capability profiles, headless sessions), with the reference provider | `service-runtime` |
//! | `network` | `network` (`structfs-net`) | Portable: the `structfs.network` profile (TCP/UDP as stores), `MemoryNetwork`, `Switch`, `Policy`, `Union`, `Resume`, `conformance` | `service` |
//! | `network-edge` | `network` | Native: the host `Edge` over Tokio sockets | `network` |
//! | `full` | all | Every feature above | |
//!
//! The core, `async`, `typed`, `net`, `service` and `network` are
//! browser-shareable (checked for `wasm32-unknown-unknown`); `net-blocking`,
//! `net-streaming`, `service-runtime` and `network-edge` need native Tokio
//! scheduling, host sockets or a native HTTP client. See `docs/platforms.md`
//! in the repository.

// ── Core vocabulary: always available ───────────────────────────────

pub use structfs_core_store::{
    Bytes, Cascade, ChildNames, ChildPage, Codec, CodecDiagnostic, CodecErrorKind, CodecOperation,
    Error, Format, Layer, LayerNode, LazyRecord, Masked, MemoryStore, NoCodec, Path, PathComponent,
    PathError, ReadOnly, Reader, Record, Reference, Rooted, Shared, Store, TypeDescriptor,
    TypeInfo, Value, Writer,
};

pub use structfs_core_store::mount_store::{MountStore, StoreFactory};
pub use structfs_core_store::overlay_store::{OverlayStore, RedirectMode, StoreBox};
pub use structfs_core_store::{PathTrie, PathTrieIter};

/// Construct a validated [`Path`] from string literals (checked at compile
/// time) and [`PathComponent`] expressions. Expansion is hygienic through
/// this facade and through renamed dependencies.
///
/// ```rust
/// use structfs::path;
/// let p = path!("users/123");
/// assert_eq!(p.len(), 2);
/// ```
pub use structfs_core_store::path;

pub use structfs_core_store::{conformance, path_serde};

#[cfg(feature = "async")]
pub use structfs_core_store::{
    AsyncReader, AsyncStore, AsyncWriter, DetachedFuture, DetachedReader, DetachedShared,
    DetachedStore, DetachedWriter, SharedReader, SharedWriter, SyncToAsync,
};

pub mod ll {
    //! The byte layer (`structfs-ll-store`): paths of raw byte components and
    //! stores that move opaque bytes, plus [`CoreToLL`], which serves a core
    //! [`Store`](crate::Store) through that interface.
    //!
    //! Most code never needs this module; it exists for transports and
    //! embedders that speak bytes.
    pub use structfs_core_store::bridge_protocol as protocol;
    pub use structfs_core_store::{CoreToLL, LLError, LLPath, LLReader, LLStore, LLWriter};

    #[cfg(feature = "async")]
    pub use structfs_core_store::{AsyncLLReader, AsyncLLStore, AsyncLLWriter, SyncToAsyncLL};
}

pub mod pattern {
    //! Component-wise path matching: [`PathPattern`] (used by
    //! [`Masked`](crate::Masked)) and the [`matches_prefix_suffix`] primitive
    //! it is built on.
    pub use structfs_core_store::{matches_prefix_suffix, PathPattern};
}

// ── Feature-gated areas: one module each ────────────────────────────

#[cfg(feature = "typed")]
pub mod typed {
    //! Typed access through serde, and the wire codecs (`structfs-serde-store`).
    //!
    //! Named `typed` rather than `serde` so that `use structfs::*` does not
    //! shadow the `serde` crate. [`CodecProfile`] is the codec wire profile —
    //! unrelated to the capability contracts in `structfs::state::profiles`.
    pub use structfs_serde_store::{
        from_value, from_value_with_limits, json_to_value, json_to_value_with_limits, to_value,
        to_value_with_limits, transcode, value_to_json, value_to_json_with_limits, CborCodec,
        CodecProfile, ExplicitOption, FlexbuffersCodec, JsonCodec, Limits, MultiCodec, TypedReader,
        TypedWriter, ValueCodec, ValueJsonCodec,
    };

    #[cfg(feature = "async")]
    pub use structfs_serde_store::{
        AsyncTypedReader, AsyncTypedWriter, DetachedTypedReader, DetachedTypedWriter,
    };
}

#[cfg(feature = "persist")]
pub mod persist {
    //! Durable stores (`structfs-json-store`): [`BackedStore`] rewrites a
    //! whole snapshot per write, [`LogStore`] appends entries to a log.
    //!
    //! Named `persist` for what it provides — durability — rather than the
    //! on-disk encoding, and so that it does not shadow a `json` crate.
    pub use structfs_json_store::{
        AppendBacking, BackedStore, Backing, Durability, JsonFileBacking, JsonlFileBacking,
        LogStore, MemoryAppendBacking, DEFAULT_LOG_PAGE_SIZE,
    };
}

#[cfg(feature = "net")]
pub mod net {
    //! Network stores (`structfs-http`).
    //!
    //! Named `net` rather than `http` so that `use structfs::*` does not
    //! shadow the `http` crate.
    //!
    //! - `net`: the portable schema — [`HttpRequest`], [`HttpResponse`],
    //!   [`Method`], [`RedirectPolicy`], [`RequestState`]/[`RequestStatus`],
    //!   [`Error`] and [`sse`] framing. No native HTTP client; builds for
    //!   `wasm32`.
    //! - `net-blocking`: `HttpBrokerStore`, `BackgroundHttpBrokerStore`,
    //!   `HttpClientStore`, their `BrokerLimits`, and the
    //!   `BlockingHttpExecutor` seam with its `BlockingReqwestExecutor`
    //!   implementation.
    //! - `net-streaming`: the `streaming` module's async executor.
    pub use structfs_http::sse;
    pub use structfs_http::{
        Error, HttpRequest, HttpResponse, Method, RedirectPolicy, RequestState, RequestStatus,
    };

    #[cfg(feature = "net-blocking")]
    pub use structfs_http::{
        BackgroundHttpBrokerStore, BlockingHttpExecutor, BlockingReqwestExecutor, BrokerLimits,
        HttpBrokerStore, HttpClientStore,
    };

    #[cfg(feature = "net-streaming")]
    pub use structfs_http::streaming;
}

#[cfg(feature = "os")]
pub mod os {
    //! Operating-system primitives (`structfs-sys`): env, time, random, proc,
    //! fs and docs, composed by [`SysStore`].
    //!
    //! Named `os` rather than `sys` so that `use structfs::*` does not shadow
    //! a `sys` crate, and because it matches what the stores expose.
    pub use structfs_sys::{
        confine_path, ContentEncoding, DocsStore, EnvStore, FsStore, OpenMode, ProcStore,
        RandomStore, SysStore, TimeStore, DEFAULT_MAX_HANDLES, DEFAULT_MAX_READ_LEN,
        DEFAULT_MAX_RESULTS, MAX_RANDOM_BYTES, MAX_SLEEP,
    };
}

/// The async substrate (`structfs-service`): `service::handles` and
/// `service::Page` with the `service` feature; routing, ownership, admission
/// and adapters with `service-runtime`.
#[cfg(feature = "service")]
pub use structfs_service as service;

/// Revisioned state, snapshots, bounded observation, and capability profiles
/// (`structfs-state`, with its reference provider and profile host).
#[cfg(feature = "state")]
pub use structfs_state as state;

/// The `structfs.network` profile (`structfs-net`): TCP/UDP as stores, with
/// `MemoryNetwork`, `Switch`, `Policy`, `Union` and `conformance`; the host
/// `Edge` with `network-edge`.
#[cfg(feature = "network")]
pub use structfs_net as network;
