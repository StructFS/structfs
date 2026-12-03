//! Artifact loading: the driver and loader traits binding adapters
//! implement, the built-in core-wasm loader, and manifest format resolution.

use std::sync::Arc;

use structfs_core_store::Format;
use structfs_serde_store::MultiCodec;

use crate::core_wasm::{is_component, CoreWasmBlock, CoreWasmEngine, HostRun};
use crate::error::{Result, RuntimeError};

/// A loaded wasm artifact in some binding of the Block ABI: it serves
/// its manifest pre-wiring and runs over the block's namespace.
///
/// Binding adapters implement this to teach the runtime new artifact
/// kinds; the core knows only the Block ABI (spec 10) and its own
/// core-wasm binding (spec 11) — everything else registers through
/// [`RuntimeConfig::register_loader`] or [`RuntimeConfig::register_artifact`].
///
/// [`RuntimeConfig::register_loader`]: crate::RuntimeConfig::register_loader
/// [`RuntimeConfig::register_artifact`]: crate::RuntimeConfig::register_artifact
pub trait WasmBlockDriver: Send + Sync + 'static {
    /// Execute with the full lifecycle, cancellation and accounting context.
    /// Adapters must implement this directly; there is no implicit blocking bridge.
    fn execute(
        self: Arc<Self>,
        context: crate::DriverContext,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i32>> + Send>>;

    /// The block's JSON manifest, retrieved before wiring.
    fn manifest(&self) -> Result<Vec<u8>>;

    /// The unit of a turn-driven block's budget (spec 16), when this
    /// driver drives the block in turns: its namespace then serves
    /// `iso/turn`. Adapters drive no turns (the default, `None`).
    fn turn_unit(&self) -> Option<String> {
        None
    }

    /// Whether checkpoints of the block can be taken (spec 16,
    /// *Checkpointable modules*), and if not, why. Adapters take none.
    fn checkpointable(&self) -> std::result::Result<(), String> {
        Err("its binding does not support checkpoints".to_string())
    }

    /// The artifact's bytes, which a checkpoint names by blob; `None` when
    /// the binding takes no checkpoints.
    fn artifact_bytes(&self) -> Option<Arc<[u8]>> {
        None
    }
}

/// Recognizes and loads wasm artifacts for one binding of the Block ABI.
pub trait ArtifactLoader: Send + Sync {
    /// Whether these artifact bytes belong to this loader's binding.
    fn matches(&self, bytes: &[u8]) -> bool;

    /// Load the artifact into a runnable driver.
    fn load(&self, bytes: Vec<u8>) -> Result<Arc<dyn WasmBlockDriver>>;
}

/// The built-in loader: the core-wasm binding (spec 11). Claims any
/// artifact that is not a wasm component (core modules, and wat text in
/// tests). Every artifact it loads shares one engine — and one epoch
/// ticker — per runtime.
pub(super) struct CoreWasmLoader {
    pub(super) engine: std::sync::OnceLock<Arc<CoreWasmEngine>>,
}

impl ArtifactLoader for CoreWasmLoader {
    fn matches(&self, bytes: &[u8]) -> bool {
        !is_component(bytes)
    }

    fn load(&self, bytes: Vec<u8>) -> Result<Arc<dyn WasmBlockDriver>> {
        let engine = match self.engine.get() {
            Some(engine) => engine.clone(),
            None => {
                let engine = CoreWasmEngine::new(1)?;
                self.engine.get_or_init(|| engine).clone()
            }
        };
        Ok(Arc::new(CoreWasmDriver(Arc::new(
            engine.prepare_blocking(&bytes)?,
        ))))
    }
}

pub(super) struct CoreWasmDriver(pub(super) Arc<CoreWasmBlock>);

impl WasmBlockDriver for CoreWasmDriver {
    fn execute(
        self: Arc<Self>,
        context: crate::DriverContext,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<i32>> + Send>> {
        Box::pin(async move {
            let policy = crate::ExecutionPolicy {
                fuel: context.metering.fuel,
                ..Default::default()
            };
            let stamp = Some(context.namespace.stamp_slot());
            self.0
                .run_namespace(HostRun {
                    host: context.namespace,
                    codec: MultiCodec::standard(),
                    format: context.format,
                    policy,
                    cancel: context.cancel,
                    meter: context.usage,
                    stamp,
                    quantum: context.metering.turn_quantum,
                })
                .await
                .result
        })
    }

    fn manifest(&self) -> Result<Vec<u8>> {
        Ok(self.0.manifest().to_vec())
    }

    fn turn_unit(&self) -> Option<String> {
        self.0.turn_unit().map(str::to_string)
    }

    fn checkpointable(&self) -> std::result::Result<(), String> {
        self.0.checkpointable().map_err(str::to_string)
    }

    fn artifact_bytes(&self) -> Option<Arc<[u8]>> {
        Some(self.0.artifact_bytes())
    }
}

/// Resolve a wasm block's serialization format from its manifest, falling
/// back to the assembly declaration. This closes the manifest bootstrap
/// loop: the codec is selected before the store bridge exists.
pub(super) fn wasm_format(manifest_bytes: &[u8], declared: &str) -> Result<Format> {
    let manifest: serde_json::Value = serde_json::from_slice(manifest_bytes)
        .map_err(|e| RuntimeError::Manifest(format!("manifest is not JSON: {e}")))?;
    let serialization = manifest
        .get("serialization")
        .and_then(|v| v.as_str())
        .unwrap_or(declared);
    match serialization {
        "application/json" => Ok(Format::JSON),
        "application/cbor" => Ok(Format::CBOR),
        "application/x-flexbuffers" => Ok(Format::FLEXBUFFERS),
        "application/vnd.structfs.value+json;version=1" => Ok(Format::VALUE_JSON),
        other => Err(RuntimeError::Manifest(format!(
            "unsupported serialization '{other}' (supported: application/json, \
             application/cbor, application/x-flexbuffers, application/vnd.structfs.value+json;version=1)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wasm_format_accepts_every_transport() {
        for (declared, expected) in [
            ("application/json", Format::JSON),
            ("application/cbor", Format::CBOR),
            ("application/x-flexbuffers", Format::FLEXBUFFERS),
            (
                "application/vnd.structfs.value+json;version=1",
                Format::VALUE_JSON,
            ),
        ] {
            let manifest = format!(r#"{{"serialization": "{declared}"}}"#);
            assert_eq!(
                wasm_format(manifest.as_bytes(), "application/json").unwrap(),
                expected
            );
        }
    }

    #[test]
    fn wasm_format_falls_back_to_the_declaration() {
        assert_eq!(
            wasm_format(b"{}", "application/cbor").unwrap(),
            Format::CBOR
        );
    }

    #[test]
    fn wasm_format_rejects_unknown_transports() {
        let err = wasm_format(br#"{"serialization": "application/protobuf"}"#, "x").unwrap_err();
        assert!(err.to_string().contains("unsupported serialization"));
    }

    #[test]
    fn wasm_format_rejects_a_non_json_manifest() {
        let err = wasm_format(b"not json", "application/json").unwrap_err();
        assert!(err.to_string().contains("manifest is not JSON"), "{err}");
    }

    #[test]
    fn the_core_loader_claims_everything_but_components() {
        let loader = CoreWasmLoader {
            engine: std::sync::OnceLock::new(),
        };
        assert!(loader.matches(b"(module)"));
        assert!(!loader.matches(b"\0asm\x0d\x00\x01\x00"));
    }
}
