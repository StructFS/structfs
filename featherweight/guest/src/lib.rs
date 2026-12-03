//! Featherweight Guest Library — the core-wasm binding
//! ([spec 11](https://github.com/StructFS/structfs/blob/main/isotope/spec/11-core-wasm-binding.md)).
//!
//! This crate is the Rust guest SDK for the core binding (the `sdk`
//! module — the `structfs` module's `read` and `write` imports and their
//! byte-payload forms, a `block_alloc` export, and safe wrappers). With
//! default features off it depends on nothing: a guest that moves bytes
//! with `sdk::read_bytes`/`sdk::write_bytes` and string paths carries no
//! serde. With the `reference-guest` feature it is
//! also the reference guest: a kv store served over the Isotope server
//! protocol
//! ([spec 07](https://github.com/StructFS/structfs/blob/main/isotope/spec/07-server-protocol.md)),
//! exporting `manifest` and `run`. The feature is off by default so your
//! own block can export those entry points.
//!
//! Build with plain `cargo build --target wasm32-unknown-unknown` — no
//! componentization, no bindgen. The whole ABI surface is the `sdk`
//! module; everything below `kv` is ordinary library code.

/// The core-binding SDK: the entire ABI surface for a Rust guest.
pub mod sdk {
    /// Spec 11 status codes, as `HostError::status` reports them.
    pub mod status {
        /// Success.
        pub const OK: i32 = 0;
        /// Absent (reads only).
        pub const ABSENT: i32 = 1;
        /// A `read_bytes` found a value that is not a byte string: the
        /// payload is that value in the declared serialization
        /// ([`super::RawRead::Encoded`]).
        pub const NOT_BYTES: i32 = 2;
        /// A `read_bytes` found a value the declared serialization cannot
        /// carry (a byte string or a non-finite float inside it, under
        /// plain JSON): the payload is that value in Value JSON v1
        /// ([`super::RawRead::Tagged`]). A plain read never answers it.
        pub const TAGGED: i32 = 3;
        /// An operation required a path that does not exist.
        pub const NOT_FOUND: i32 = -1;
        /// Permission denied, including unwired paths.
        pub const PERMISSION_DENIED: i32 = -2;
        /// The request clashes with existing or concurrent state.
        pub const CONFLICT: i32 = -3;
        /// Temporarily unavailable.
        pub const OVERLOADED: i32 = -4;
        /// The deadline passed.
        pub const DEADLINE_EXCEEDED: i32 = -5;
        /// Cancelled (an interrupted parked read).
        pub const CANCELLED: i32 = -6;
        /// The path failed validation.
        pub const INVALID_PATH: i32 = -7;
        /// A size, depth, count, or quota limit (including codec limits).
        pub const RESOURCE_LIMIT: i32 = -8;
        /// Any other store or codec error.
        pub const OTHER: i32 = -9;
        /// The request is malformed independent of store state.
        pub const INVALID_ARGUMENT: i32 = -10;

        /// A status's name, as transcripts and session logs label the
        /// error kind (`permission_denied`, `overloaded`, ...): `ok`,
        /// `absent`, `not_bytes` and `tagged` for the four successes,
        /// `unknown` for a code spec 11 does not define.
        pub fn name(code: i32) -> &'static str {
            match code {
                OK => "ok",
                ABSENT => "absent",
                NOT_BYTES => "not_bytes",
                TAGGED => "tagged",
                NOT_FOUND => "not_found",
                PERMISSION_DENIED => "permission_denied",
                CONFLICT => "conflict",
                OVERLOADED => "overloaded",
                DEADLINE_EXCEEDED => "deadline_exceeded",
                CANCELLED => "cancelled",
                INVALID_PATH => "invalid_path",
                RESOURCE_LIMIT => "resource_limit",
                OTHER => "other",
                INVALID_ARGUMENT => "invalid_argument",
                _ => "unknown",
            }
        }
    }

    /// Local value errors retain their category; the v1 ABI carries host diagnostics.
    #[cfg(feature = "value-codecs")]
    #[derive(Debug)]
    #[non_exhaustive]
    pub enum ValueError {
        Host(HostError),
        Protocol(String),
        Codec(structfs_serde_store::Error),
    }

    #[cfg(feature = "value-codecs")]
    impl ValueError {
        /// The host's spec 11 status ([`status`]) when the host refused the
        /// operation; `None` for a local protocol or codec failure.
        pub fn host_status(&self) -> Option<i32> {
            match self {
                ValueError::Host(error) => Some(error.status),
                _ => None,
            }
        }
    }

    #[cfg(feature = "value-codecs")]
    impl std::fmt::Display for ValueError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                ValueError::Host(error) => error.fmt(f),
                ValueError::Protocol(message) => write!(f, "protocol: {message}"),
                ValueError::Codec(error) => write!(f, "codec: {error}"),
            }
        }
    }

    #[cfg(feature = "value-codecs")]
    impl std::error::Error for ValueError {}

    /// Side-effect-free capability discovery; declarations do not grant authority.
    #[cfg(feature = "state")]
    pub fn profiles(
        root: &structfs_serde_store::Path,
        codec: &structfs_serde_store::ValueCodec,
    ) -> Result<Vec<structfs_state::profiles::Declaration>, ValueError> {
        let path = root.join(&structfs_serde_store::path!("meta/profiles"));
        let value = read_value(&path.to_string(), codec)?
            .ok_or_else(|| ValueError::Protocol("profile discovery unavailable".into()))?;
        structfs_serde_store::from_value(value).map_err(ValueError::Codec)
    }

    /// Decode with an explicitly selected profile matching the guest manifest.
    #[cfg(feature = "value-codecs")]
    pub fn read_value(
        path: &str,
        codec: &structfs_serde_store::ValueCodec,
    ) -> Result<Option<structfs_serde_store::Value>, ValueError> {
        use structfs_serde_store::Codec;
        read_typed(path)
            .map_err(ValueError::Host)?
            .map(|b| {
                codec
                    .decode(&b.into(), &codec.profile().format())
                    .map_err(ValueError::Codec)
            })
            .transpose()
    }

    /// [`read_value`] through `read_bytes`: whatever the node holds, never
    /// lost to a codec error — a byte string as `Value::Bytes`, another value
    /// decoded with `codec`, and one `codec`'s format cannot carry decoded
    /// from the Value JSON v1 the host hands it in (status
    /// [`status::TAGGED`]). The read for a consuming path (a UDP `recv`, the
    /// mailbox) whose answer may hold bytes under plain JSON.
    #[cfg(feature = "value-codecs")]
    pub fn read_bytes_value(
        path: &str,
        codec: &structfs_serde_store::ValueCodec,
    ) -> Result<Option<structfs_serde_store::Value>, ValueError> {
        read_bytes(path)
            .map_err(ValueError::Host)?
            .map(|raw| raw.decode(codec))
            .transpose()
    }

    /// Encode with the declared profile before invoking the host import.
    #[cfg(feature = "value-codecs")]
    pub fn write_value(
        path: &str,
        value: &structfs_serde_store::Value,
        codec: &structfs_serde_store::ValueCodec,
    ) -> Result<String, ValueError> {
        use structfs_serde_store::Codec;
        let bytes = codec
            .encode(value, &codec.profile().format())
            .map_err(ValueError::Codec)?;
        write_typed(path, &bytes).map_err(ValueError::Host)
    }

    /// Optional versioned codec detail. Unknown kind strings remain available.
    #[derive(Clone, Debug, PartialEq, Eq)]
    #[cfg_attr(feature = "codec-diagnostics", derive(serde::Deserialize))]
    #[non_exhaustive]
    pub struct CodecDiagnostic {
        pub kind: String,
        pub operation: Option<String>,
        pub format: String,
    }
    /// ABI status category and diagnostic, preserved without string matching.
    /// Built by the SDK from a host reply ([`HostError::from_diagnostic`]).
    #[derive(Clone, Debug, PartialEq, Eq)]
    #[non_exhaustive]
    pub struct HostError {
        pub status: i32,
        pub message: String,
        /// The codec failure's detail, parsed from the host's diagnostic
        /// envelope. Always `None` without the `codec-diagnostics` feature,
        /// whose `message` is then the envelope's text.
        pub codec: Option<CodecDiagnostic>,
    }
    impl HostError {
        pub fn from_diagnostic(status: i32, message: String) -> Self {
            #[cfg(feature = "codec-diagnostics")]
            {
                #[derive(serde::Deserialize)]
                struct Envelope {
                    structfs_error: u32,
                    message: String,
                    codec: CodecDiagnostic,
                }
                if let Ok(envelope) = serde_json::from_str::<Envelope>(&message) {
                    if envelope.structfs_error == 1 {
                        return Self {
                            status,
                            message: envelope.message,
                            codec: Some(envelope.codec),
                        };
                    }
                }
            }
            Self {
                status,
                message,
                codec: None,
            }
        }
    }
    impl std::fmt::Display for HostError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "StructFS status {}: {}", self.status, self.message)
        }
    }
    impl std::error::Error for HostError {}

    /// The ret record (spec 11): `{ptr, len}`, little-endian u32s.
    ///
    /// Deliberately exhaustive: this is a fixed `#[repr(C)]` wire layout that
    /// guest exports fill field by field, so a new field would be an ABI
    /// version change, not an additive one.
    #[repr(C)]
    pub struct Ret {
        pub ptr: u32,
        pub len: u32,
    }

    #[cfg(target_arch = "wasm32")]
    #[link(wasm_import_module = "structfs")]
    extern "C" {
        fn read(path_ptr: *const u8, path_len: i32, ret_ptr: *mut Ret) -> i32;
        fn write(
            path_ptr: *const u8,
            path_len: i32,
            data_ptr: *const u8,
            data_len: i32,
            ret_ptr: *mut Ret,
        ) -> i32;
        #[link_name = "read_bytes"]
        fn raw_read(path_ptr: *const u8, path_len: i32, ret_ptr: *mut Ret) -> i32;
        #[link_name = "write_bytes"]
        fn raw_write(
            path_ptr: *const u8,
            path_len: i32,
            data_ptr: *const u8,
            data_len: i32,
            ret_ptr: *mut Ret,
        ) -> i32;
    }

    /// Off wasm32 there is no host to import from: the binding's imports
    /// exist only in a wasm module. A native build (tests, docs, a host
    /// type-checking guest code) keeps the SDK's API, and every operation
    /// is refused with [`status::PERMISSION_DENIED`] — nothing is wired —
    /// instead of linking `read` and `write` to the C library's.
    #[cfg(not(target_arch = "wasm32"))]
    mod no_host {
        use super::{status, Ret};

        pub(super) const MESSAGE: &str =
            "no Isotope host: the structfs imports exist only on wasm32";

        pub(super) unsafe fn read(_: *const u8, _: i32, _: *mut Ret) -> i32 {
            status::PERMISSION_DENIED
        }

        pub(super) unsafe fn write(_: *const u8, _: i32, _: *const u8, _: i32, _: *mut Ret) -> i32 {
            status::PERMISSION_DENIED
        }

        pub(super) use self::read as raw_read;
        pub(super) use self::write as raw_write;
    }
    #[cfg(not(target_arch = "wasm32"))]
    use no_host::{raw_read, raw_write, read, write};

    /// The size of a ret record: `block_alloc(8)` is 8-aligned (spec 11),
    /// so a host may place one there (the `manifest` call's). Every other
    /// buffer is byte-aligned, `Vec<u8>`'s own layout.
    const RECORD: usize = 8;

    /// The layout `block_alloc` allocates a `len`-byte buffer with.
    pub(crate) fn alloc_layout(len: usize) -> std::alloc::Layout {
        let align = if len == RECORD { RECORD } else { 1 };
        std::alloc::Layout::from_size_align(len, align).unwrap()
    }

    /// The guest's one obligation: hand the host writable memory
    /// (8-aligned for an 8-byte request). Out of memory, it aborts (the
    /// guest traps) rather than hand the host a null pointer. Exported
    /// (unmangled) only on wasm32, like every entry point of this crate.
    #[cfg_attr(target_arch = "wasm32", no_mangle)]
    pub extern "C" fn block_alloc(len: i32) -> *mut u8 {
        if len <= 0 {
            return std::ptr::null_mut();
        }
        let layout = alloc_layout(len as usize);
        let ptr = unsafe { std::alloc::alloc(layout) };
        if ptr.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        ptr
    }

    /// Take ownership of a host-filled ret buffer.
    fn take(ret: Ret) -> Vec<u8> {
        let len = ret.len as usize;
        let ptr = ret.ptr as *mut u8;
        if len == 0 {
            Vec::new()
        } else if ptr.is_null() {
            // Hosts never deliver through a null buffer (spec 11); a host
            // that did broke the binding, and its bytes are not ours.
            panic!("the host delivered {len} bytes at a null pointer")
        } else if len == RECORD {
            // 8-aligned, not Vec<u8>'s layout: copy the 8 bytes out and
            // free the buffer with the layout it was allocated with.
            unsafe {
                let bytes = std::slice::from_raw_parts(ptr, len).to_vec();
                std::alloc::dealloc(ptr, alloc_layout(len));
                bytes
            }
        } else {
            // Byte-aligned, size == len: the buffer becomes the Vec, with
            // no copy.
            unsafe { Vec::from_raw_parts(ptr, len, len) }
        }
    }

    fn message(ret: Ret) -> String {
        String::from_utf8_lossy(&take(ret)).into_owned()
    }

    /// A refused operation's typed error, from its status and diagnostic.
    fn refused(status: i32, ret: Ret) -> HostError {
        #[cfg(not(target_arch = "wasm32"))]
        let _ = ret;
        #[cfg(not(target_arch = "wasm32"))]
        let diagnostic = no_host::MESSAGE.to_string();
        #[cfg(target_arch = "wasm32")]
        let diagnostic = message(ret);
        HostError::from_diagnostic(status, diagnostic)
    }

    /// StructFS read: status 0 is `Ok(Some(bytes))` (in the declared
    /// serialization), status 1 `Ok(None)` (absent), and any other status
    /// the host's typed error (status category plus diagnostic) — a
    /// negative one a failure, an unknown non-negative one too (spec 11's
    /// `read` answers only 0, 1 and negatives; status 2 and 3 are
    /// `read_bytes`'s). A value the declared serialization cannot carry is a
    /// codec error (-9), and on a consuming path it is lost: read such paths
    /// with [`read_bytes`]. Use `.map_err(|e| e.message)` where only the
    /// text matters.
    pub fn read_typed(path: &str) -> Result<Option<Vec<u8>>, HostError> {
        let mut ret = Ret { ptr: 0, len: 0 };
        let status = unsafe { read(path.as_ptr(), path.len() as i32, &mut ret) };
        match status {
            status::OK => Ok(Some(take(ret))),
            status::ABSENT => Ok(None),
            _ => Err(refused(status, ret)),
        }
    }

    /// StructFS write: the result path (relative, as the host returns it),
    /// or the host's typed error (status category plus diagnostic).
    pub fn write_typed(path: &str, data: &[u8]) -> Result<String, HostError> {
        let mut ret = Ret { ptr: 0, len: 0 };
        let status = unsafe {
            write(
                path.as_ptr(),
                path.len() as i32,
                data.as_ptr(),
                data.len() as i32,
                &mut ret,
            )
        };
        match status {
            status::OK => Ok(message(ret)),
            _ => Err(refused(status, ret)),
        }
    }

    /// What [`read_bytes`] found at a path (spec 11, *Byte payloads*).
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum RawRead {
        /// The node is a byte string: its bytes, as they are.
        Bytes(Vec<u8>),
        /// The node holds another value: it, in the block's declared
        /// serialization (status [`status::NOT_BYTES`]). The read happened
        /// once — whatever it consumed is here; never read again for it.
        Encoded(Vec<u8>),
        /// The node holds another value the declared serialization cannot
        /// carry (a map holding a byte string, under plain JSON: a UDP
        /// datagram): it, in Value JSON v1 (status [`status::TAGGED`]).
        Tagged(Vec<u8>),
    }

    impl RawRead {
        /// The bytes of a byte string; `None` for another value.
        pub fn into_bytes(self) -> Option<Vec<u8>> {
            match self {
                RawRead::Bytes(bytes) => Some(bytes),
                RawRead::Encoded(_) | RawRead::Tagged(_) => None,
            }
        }

        /// The Value it holds: a byte string as `Value::Bytes`, an encoded
        /// value decoded with `codec` (the block's declared profile), a
        /// tagged one decoded from Value JSON v1.
        #[cfg(feature = "value-codecs")]
        pub fn decode(
            self,
            codec: &structfs_serde_store::ValueCodec,
        ) -> Result<structfs_serde_store::Value, ValueError> {
            use structfs_serde_store::{Codec, Format, Value, ValueJsonCodec};
            match self {
                RawRead::Bytes(bytes) => Ok(Value::Bytes(bytes)),
                RawRead::Encoded(encoded) => codec
                    .decode(&encoded.into(), &codec.profile().format())
                    .map_err(ValueError::Codec),
                RawRead::Tagged(tagged) => ValueJsonCodec
                    .decode(&tagged.into(), &Format::VALUE_JSON)
                    .map_err(ValueError::Codec),
            }
        }
    }

    /// StructFS read of a byte string, with no codec (the `read_bytes`
    /// import): `Ok(Some(RawRead::Bytes))` with the bytes as they are
    /// (empty at, say, a console's EOF), `Ok(Some(RawRead::Encoded))` (or
    /// `Tagged`, where the declared serialization cannot carry it) when
    /// the node holds another value, `Ok(None)` when absent, or the host's
    /// typed error.
    pub fn read_bytes(path: &str) -> Result<Option<RawRead>, HostError> {
        let mut ret = Ret { ptr: 0, len: 0 };
        let status = unsafe { raw_read(path.as_ptr(), path.len() as i32, &mut ret) };
        if status == status::ABSENT {
            return Ok(None);
        }
        match raw_kind(status) {
            Some(kind) => Ok(Some(kind(take(ret)))),
            None => Err(refused(status, ret)),
        }
    }

    /// What a `read_bytes` status that delivers a value makes of its
    /// payload; `None` for absent and the refusals.
    pub(crate) fn raw_kind(status: i32) -> Option<fn(Vec<u8>) -> RawRead> {
        match status {
            status::OK => Some(RawRead::Bytes),
            status::NOT_BYTES => Some(RawRead::Encoded),
            status::TAGGED => Some(RawRead::Tagged),
            _ => None,
        }
    }

    /// StructFS write of a byte string, with no codec (the `write_bytes`
    /// import): the store receives `bytes` as a byte string whatever the
    /// declared serialization. The result path, or the host's typed error.
    pub fn write_bytes(path: &str, bytes: &[u8]) -> Result<String, HostError> {
        let mut ret = Ret { ptr: 0, len: 0 };
        let status = unsafe {
            raw_write(
                path.as_ptr(),
                path.len() as i32,
                bytes.as_ptr(),
                bytes.len() as i32,
                &mut ret,
            )
        };
        match status {
            status::OK => Ok(message(ret)),
            _ => Err(refused(status, ret)),
        }
    }
}

/// The reference block's entry points are exported only on wasm32: a
/// native build (`--all-features --all-targets`) also links the `kernel`
/// example, whose own `manifest` and `run` would collide with them.
#[cfg(feature = "reference-guest")]
#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
mod reference {
    use super::sdk;
    use std::collections::HashMap;
    const MANIFEST: &str = r#"{"name":"wasm-kv","version":"0.3.0","serialization":"application/json","paths":{"/{key}":{"read":"Get a stored value","write":"Store a value"}}}"#;

    /// Guest export: the manifest, pre-wiring (spec 01).
    ///
    /// # Safety
    ///
    /// `ret_ptr` must point to a valid, writable ret record; the host
    /// guarantees this per the binding contract (spec 11).
    #[cfg_attr(target_arch = "wasm32", no_mangle)]
    pub unsafe extern "C" fn manifest(ret_ptr: *mut sdk::Ret) -> i32 {
        (*ret_ptr).ptr = MANIFEST.as_ptr() as u32;
        (*ret_ptr).len = MANIFEST.len() as u32;
        0
    }

    fn read_json(path: &str) -> Result<Option<serde_json::Value>, String> {
        match sdk::read_typed(path).map_err(|e| e.message)? {
            Some(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|e| format!("decode {path}: {e}")),
            None => Ok(None),
        }
    }

    fn write_json(path: &str, value: &serde_json::Value) -> Result<(), String> {
        let bytes = serde_json::to_vec(value).map_err(|e| format!("encode {path}: {e}"))?;
        sdk::write_typed(path, &bytes).map_err(|e| e.message)?;
        Ok(())
    }

    /// The block's main: a kv store served over the server protocol.
    fn kv_main() -> Result<(), String> {
        write_json(
            "iso/self/interface",
            &serde_json::json!({"name": "wasm-kv", "paths": {"/{key}": {"read": true, "write": true}}}),
        )?;

        let mut store: HashMap<String, serde_json::Value> = HashMap::new();

        // Blocking mailbox read: parks until an event; `null` unblocks on
        // shutdown.
        while let Some(request) = read_json("iso/server/requests")? {
            if request.is_null() {
                break;
            }

            let op = request.get("op").and_then(|v| v.as_str()).unwrap_or("");
            let path = request.get("path").and_then(|v| v.as_str()).unwrap_or("");
            let Some(respond_to) = request.get("respond_to").and_then(|v| v.as_str()) else {
                continue; // signals and timers carry no respond_to
            };

            let response = match op {
                "read" => match store.get(path) {
                    Some(value) => {
                        serde_json::json!({"result": "ok", "value": value, "present": true})
                    }
                    None => serde_json::json!({"result": "ok", "present": false}),
                },
                "write" => {
                    let data = request
                        .get("data")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    if data.is_null() {
                        store.remove(path);
                    } else {
                        store.insert(path.to_string(), data);
                    }
                    serde_json::json!({"result": "ok", "path": path})
                }
                other => serde_json::json!({
                    "result": "error",
                    "error": {
                        "type": "store_error",
                        "message": format!("unknown op: {other}"),
                        "retryable": false
                    }
                }),
            };
            write_json(respond_to, &response)?;
        }

        write_json("iso/shutdown/complete", &serde_json::json!({}))?;
        Ok(())
    }

    /// Guest export: the block's main. Nonzero is the exit code.
    #[cfg_attr(target_arch = "wasm32", no_mangle)]
    pub extern "C" fn run() -> i32 {
        match kv_main() {
            Ok(()) => 0,
            Err(message) => {
                // Best-effort diagnostic through the store before exiting.
                let _ = write_json("iso/log/error", &serde_json::json!({ "msg": message }));
                1
            }
        }
    }
}

#[cfg(feature = "value-codecs")]
pub mod mailbox;
#[cfg(feature = "value-codecs")]
pub mod stream;
#[cfg(feature = "value-codecs")]
pub mod watch;

/// Typed revisioned-state client for the guest ABI.
#[cfg(feature = "state")]
pub mod state;

/// Capability-profile schemas (`structfs_state::profiles`).
#[cfg(feature = "state")]
pub use structfs_state::profiles;

/// `block_alloc`'s alignment, under an allocator that misaligns every
/// byte-aligned request (as a bump allocator may): only a layout that asks
/// for 8 gets 8, so this fails if `block_alloc(8)` stops asking.
#[cfg(test)]
mod alloc_tests {
    use std::alloc::{GlobalAlloc, Layout, System};

    /// Hands every alignment-1 request an odd address.
    struct Misaligning;

    unsafe impl GlobalAlloc for Misaligning {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if layout.align() == 1 {
                let base = System.alloc(Layout::from_size_align_unchecked(layout.size() + 1, 2));
                if base.is_null() {
                    base
                } else {
                    base.add(1)
                }
            } else {
                System.alloc(layout)
            }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            if layout.align() == 1 {
                System.dealloc(
                    ptr.sub(1),
                    Layout::from_size_align_unchecked(layout.size() + 1, 2),
                );
            } else {
                System.dealloc(ptr, layout)
            }
        }
    }

    #[global_allocator]
    static ALLOCATOR: Misaligning = Misaligning;

    #[test]
    fn block_alloc_8_is_8_aligned_and_others_are_vec_layout() {
        for _ in 0..4 {
            let record = super::sdk::block_alloc(8);
            assert_eq!(record as usize % 8, 0, "block_alloc(8) = {record:p}");
            unsafe { std::alloc::dealloc(record, super::sdk::alloc_layout(8)) };
        }
        // Other sizes keep Vec<u8>'s layout, so a buffer becomes its Vec.
        assert_eq!(super::sdk::alloc_layout(13), Layout::new::<[u8; 13]>());
        let odd = super::sdk::block_alloc(13);
        assert_eq!(odd as usize % 2, 1, "the misaligning allocator is in use");
        drop(unsafe { Vec::from_raw_parts(odd, 13, 13) });
    }
}

/// A native build has no host: the SDK refuses every operation rather
/// than call the C library's `read` and `write` through the binding's
/// import names.
#[cfg(all(test, not(target_arch = "wasm32")))]
mod no_host_tests {
    use super::sdk::{read_bytes, read_typed, status, write_bytes, write_typed};

    #[test]
    fn native_operations_are_refused_without_a_host() {
        let read = read_typed("iso/self/interface").unwrap_err();
        let write = write_typed("iso/log/info", b"{}").unwrap_err();
        let raw_read = read_bytes("iso/console/rx/16").unwrap_err();
        let raw_write = write_bytes("iso/console/tx", b"\0\xff").unwrap_err();
        for error in [read, write, raw_read, raw_write] {
            assert_eq!(error.status, status::PERMISSION_DENIED);
            assert!(error.message.contains("no Isotope host"), "{error}");
        }
    }
}

#[cfg(test)]
mod codec_diagnostic_tests {
    use super::sdk::HostError;
    #[cfg(feature = "codec-diagnostics")]
    #[test]
    fn updated_sdk_reads_optional_detail_and_old_text() {
        for kind in ["type_mismatch", "resource_limit", "unsupported_format"] {
            let error = HostError::from_diagnostic(
                -8,
                serde_json::json!({
                    "structfs_error":1,"message":"original diagnostic",
                    "codec":{"kind":kind,"operation":"decode","format":"application/json"}
                })
                .to_string(),
            );
            assert_eq!(error.message, "original diagnostic");
            assert_eq!(error.codec.unwrap().kind, kind);
        }
        let error = HostError::from_diagnostic(-9, "old diagnostic".into());
        assert_eq!(error.message, "old diagnostic");
        assert!(error.codec.is_none());
    }

    /// The lean SDK parses nothing: the envelope's text is the message.
    #[cfg(not(feature = "codec-diagnostics"))]
    #[test]
    fn the_lean_sdk_keeps_the_envelope_as_text() {
        let envelope = r#"{"codec":{"format":"application/json","kind":"syntax"},"message":"m","structfs_error":1}"#;
        let error = HostError::from_diagnostic(-9, envelope.into());
        assert_eq!(error.message, envelope);
        assert!(error.codec.is_none());
    }

    #[test]
    fn status_codes_match_spec_11() {
        use super::sdk::status::*;
        assert_eq!(
            [
                NOT_FOUND,
                PERMISSION_DENIED,
                CONFLICT,
                OVERLOADED,
                DEADLINE_EXCEEDED,
                CANCELLED,
                INVALID_PATH,
                RESOURCE_LIMIT,
                OTHER,
                INVALID_ARGUMENT
            ],
            [-1, -2, -3, -4, -5, -6, -7, -8, -9, -10]
        );
        assert_eq!((OK, ABSENT, NOT_BYTES, TAGGED), (0, 1, 2, 3));
    }

    /// A `read_bytes` answered 2 or 3 is the node's value, not a failure:
    /// the SDK hands it over as `Encoded` or `Tagged`, and `decode` turns
    /// each (and a byte string) into the Value the store holds.
    #[test]
    fn read_bytes_answers_map_to_raw_reads() {
        use super::sdk::{raw_kind, status, RawRead};
        let tagged = br#"["structfs-value",1,["map",[["bytes",["bytes","AP8="]]]]]"#;
        let answers = [
            (status::OK, RawRead::Bytes(vec![0, 255])),
            (status::NOT_BYTES, RawRead::Encoded(b"30".to_vec())),
            (status::TAGGED, RawRead::Tagged(tagged.to_vec())),
        ];
        for (code, expected) in answers {
            let payload = match &expected {
                RawRead::Bytes(b) | RawRead::Encoded(b) | RawRead::Tagged(b) => b.clone(),
            };
            assert_eq!(raw_kind(code).map(|kind| kind(payload)), Some(expected));
        }
        for code in [status::ABSENT, status::OTHER, status::NOT_FOUND, 4] {
            assert!(raw_kind(code).is_none(), "{code}");
        }
        #[cfg(feature = "value-codecs")]
        {
            use structfs_serde_store::{CodecProfile, Value, ValueCodec};
            let codec = ValueCodec::new(CodecProfile::Json);
            let datagram = RawRead::Tagged(tagged.to_vec()).decode(&codec).unwrap();
            assert_eq!(
                datagram,
                Value::Map([("bytes".to_string(), Value::Bytes(vec![0, 255]))].into())
            );
            assert_eq!(
                RawRead::Encoded(b"30".to_vec()).decode(&codec).unwrap(),
                Value::Integer(30)
            );
            assert_eq!(
                RawRead::Bytes(vec![7]).decode(&codec).unwrap(),
                Value::Bytes(vec![7])
            );
        }
    }

    /// The names are the runtime's error labels (`ErrorKind::label`).
    #[test]
    fn status_names_are_the_error_labels() {
        use super::sdk::status::*;
        let names: Vec<&str> = (-11..=4).map(name).collect();
        assert_eq!(
            names,
            [
                "unknown",
                "invalid_argument",
                "other",
                "resource_limit",
                "invalid_path",
                "cancelled",
                "deadline_exceeded",
                "overloaded",
                "conflict",
                "permission_denied",
                "not_found",
                "ok",
                "absent",
                "not_bytes",
                "tagged",
                "unknown"
            ]
        );
    }
}
