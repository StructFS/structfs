//! Assembly definitions
//! ([spec 02](https://github.com/StructFS/structfs/blob/main/isotope/spec/02-assemblies.md)).
//!
//! An assembly definition is an immutable value: blocks, a public block,
//! wiring, config, failure policies, and imports. YAML and JSON are both
//! accepted; both deserialize to the same `Value`, which is the canonical
//! form.

use std::collections::BTreeMap;

use structfs_core_store::{Path, Value};

use crate::block::FailurePolicy;
use crate::error::{Result, RuntimeError};

/// One block reference within an assembly.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct BlockDef {
    /// Artifact reference: `builtin:{name}`, a `.wasm` path, or a nested
    /// assembly definition file (`.json`/`.yaml`/`.yml`).
    pub artifact: String,
    /// Declared serialization format (default `application/json`).
    pub serialization: String,
    /// Optional content hash (accepted, not verified in the strawman).
    pub hash: Option<String>,
    /// Environment variables served at `iso/env`.
    pub env: std::collections::BTreeMap<String, String>,
    /// Arguments served at `iso/self/args`.
    pub args: Vec<String>,
    /// Stdio attachment: `"null"` (default) or `"host"`. A driver may
    /// default a block it runs differently: `fw run` gives the public block
    /// `"host"` when its definition leaves `stdio` out.
    pub stdio: String,
    /// Whether `iso/proc` (spawn/wait/kill) is granted.
    pub spawn: bool,
    /// What the block declares it needs of the network (a map, interpreted
    /// by whoever provides the network import: `fw` reads `expose`,
    /// `connect` and `links`, Isotope spec 15). A declaration narrows what
    /// the host grants; it never grants anything itself.
    pub network: Option<Value>,
    /// A nested assembly given inline (its `artifact` a definition map, as
    /// a checkpoint's resolved definition holds it; spec 16) rather than by
    /// a definition file. `artifact` then reads `inline:<block>`.
    pub inline: Option<Box<AssemblyDef>>,
}

impl BlockDef {
    fn short(artifact: String) -> Self {
        Self {
            artifact,
            serialization: "application/json".to_string(),
            hash: None,
            env: std::collections::BTreeMap::new(),
            args: Vec::new(),
            stdio: "null".to_string(),
            spawn: false,
            network: None,
            inline: None,
        }
    }

    /// This block's definition as a map, its artifact `artifact`.
    fn to_value(&self, artifact: Value) -> Value {
        let mut map = BTreeMap::from([
            ("artifact".to_string(), artifact),
            (
                "serialization".to_string(),
                Value::from(self.serialization.as_str()),
            ),
            ("stdio".to_string(), Value::from(self.stdio.as_str())),
            ("spawn".to_string(), Value::Bool(self.spawn)),
        ]);
        if let Some(hash) = &self.hash {
            map.insert("hash".to_string(), Value::from(hash.as_str()));
        }
        if !self.env.is_empty() {
            map.insert(
                "env".to_string(),
                Value::Map(
                    self.env
                        .iter()
                        .map(|(k, v)| (k.clone(), Value::from(v.as_str())))
                        .collect(),
                ),
            );
        }
        if !self.args.is_empty() {
            map.insert(
                "args".to_string(),
                Value::Array(self.args.iter().map(|a| Value::from(a.as_str())).collect()),
            );
        }
        if let Some(network) = &self.network {
            map.insert("network".to_string(), network.clone());
        }
        Value::Map(map)
    }
}

/// A wiring target.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum WireTarget {
    /// Another block in this assembly, by local name.
    Block(String),
    /// An import provided by the instantiating parent (`$name`).
    Import(String),
}

/// One wiring entry: `block:/prefix -> target`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct WireDef {
    /// The block whose namespace gains the mount.
    pub block: String,
    /// The mount prefix in that block's namespace.
    pub prefix: Path,
    /// Where operations under the prefix go.
    pub target: WireTarget,
}

/// A parsed assembly definition. Construct one by parsing
/// ([`AssemblyDef::from_str`], [`AssemblyDef::from_value`]).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct AssemblyDef {
    pub name: String,
    pub version: Option<String>,
    pub blocks: BTreeMap<String, BlockDef>,
    pub public: String,
    pub wiring: Vec<WireDef>,
    pub config: BTreeMap<String, Value>,
    pub failure: BTreeMap<String, FailurePolicy>,
    /// Imports the parent must provide: name -> description.
    pub imports: BTreeMap<String, String>,
}

fn expect_string(value: &Value, what: &str) -> Result<String> {
    match value {
        Value::String(s) => Ok(s.clone()),
        _ => Err(RuntimeError::assembly(format!("{what} must be a string"))),
    }
}

fn parse_wire_line(line: &str) -> Result<WireDef> {
    // Syntax: "block:/prefix -> target"
    let (left, right) = line
        .split_once("->")
        .ok_or_else(|| RuntimeError::assembly(format!("wiring line missing '->': {line}")))?;
    let (block, prefix) = left
        .trim()
        .split_once(':')
        .ok_or_else(|| RuntimeError::assembly(format!("wiring line missing ':': {line}")))?;
    let prefix = Path::parse(prefix.trim())
        .map_err(|e| RuntimeError::assembly(format!("bad wiring prefix in '{line}': {e}")))?;
    if prefix.is_empty() {
        return Err(RuntimeError::assembly(format!(
            "wiring prefix may not be the namespace root: {line}"
        )));
    }
    if &prefix[0] == "iso" {
        return Err(RuntimeError::assembly(format!(
            "the iso/ prefix is reserved and cannot be wired: {line}"
        )));
    }
    let target = right.trim();
    let target = match target.strip_prefix('$') {
        Some(import) => WireTarget::Import(import.to_string()),
        None => WireTarget::Block(target.to_string()),
    };
    Ok(WireDef {
        block: block.trim().to_string(),
        prefix,
        target,
    })
}

fn validate_fields(map: &BTreeMap<String, Value>, allowed: &[&str], location: &str) -> Result<()> {
    for field in map.keys() {
        if !allowed.contains(&field.as_str()) && !field.starts_with("x-") {
            return Err(RuntimeError::assembly(format!(
                "{location}.{field}: unknown field (extensions must start with x-)"
            )));
        }
    }
    Ok(())
}

impl AssemblyDef {
    /// Parse a definition from its canonical `Value` form.
    /// Standard sections and block fields are strict; unknown fields are errors.
    /// Fields prefixed `x-` at these two levels are ignored extension metadata.
    /// Values inside each block's `config` are unrestricted application data.
    pub fn from_value(value: &Value) -> Result<Self> {
        let map = match value {
            Value::Map(map) => map,
            _ => return Err(RuntimeError::assembly("definition must be a map")),
        };

        // Standard fields are strict. Only explicitly namespaced extensions
        // may be ignored; block config payloads remain application-defined.
        validate_fields(
            map,
            &[
                "assembly", "version", "blocks", "public", "wiring", "imports", "config", "failure",
            ],
            "assembly",
        )?;
        for field in ["imports", "config", "failure"] {
            if map.get(field).is_some_and(|v| !matches!(v, Value::Map(_))) {
                return Err(RuntimeError::assembly(format!("{field} must be a map")));
            }
        }

        let name = expect_string(
            map.get("assembly")
                .ok_or_else(|| RuntimeError::assembly("missing 'assembly' name"))?,
            "assembly",
        )?;
        let version = match map.get("version") {
            Some(v) => Some(expect_string(v, "version")?),
            None => None,
        };

        let mut blocks = BTreeMap::new();
        match map.get("blocks") {
            Some(Value::Map(entries)) => {
                for (block_name, entry) in entries {
                    let def = match entry {
                        // Short form: artifact string, JSON serialization.
                        Value::String(artifact) => BlockDef::short(artifact.clone()),
                        Value::Map(fields) => {
                            let location = format!("blocks.{block_name}");
                            validate_fields(
                                fields,
                                &[
                                    "wasm",
                                    "artifact",
                                    "serialization",
                                    "hash",
                                    "env",
                                    "args",
                                    "stdio",
                                    "spawn",
                                    "network",
                                ],
                                &location,
                            )?;
                            for (field, valid, expected) in [
                                (
                                    "env",
                                    fields.get("env").is_none_or(|v| matches!(v, Value::Map(_))),
                                    "a map",
                                ),
                                (
                                    "args",
                                    fields
                                        .get("args")
                                        .is_none_or(|v| matches!(v, Value::Array(_))),
                                    "an array",
                                ),
                                (
                                    "spawn",
                                    fields
                                        .get("spawn")
                                        .is_none_or(|v| matches!(v, Value::Bool(_))),
                                    "a boolean",
                                ),
                                (
                                    "network",
                                    fields
                                        .get("network")
                                        .is_none_or(|v| matches!(v, Value::Map(_))),
                                    "a map",
                                ),
                            ] {
                                if !valid {
                                    return Err(RuntimeError::assembly(format!(
                                        "{location}.{field} must be {expected}"
                                    )));
                                }
                            }
                            if fields.contains_key("wasm") && fields.contains_key("artifact") {
                                return Err(RuntimeError::assembly(format!(
                                    "{location}: use either wasm or artifact, not both"
                                )));
                            }
                            let artifact = fields
                                .get("wasm")
                                .or_else(|| fields.get("artifact"))
                                .ok_or_else(|| {
                                    RuntimeError::assembly(format!(
                                        "block '{block_name}' missing artifact"
                                    ))
                                })?;
                            let mut def = match artifact {
                                // A nested assembly given inline.
                                Value::Map(_) => {
                                    let mut def = BlockDef::short(format!("inline:{block_name}"));
                                    def.inline = Some(Box::new(Self::from_value(artifact)?));
                                    def
                                }
                                _ => BlockDef::short(expect_string(artifact, "artifact")?),
                            };
                            if let Some(v) = fields.get("serialization") {
                                def.serialization = expect_string(v, "serialization")?;
                            }
                            if let Some(v) = fields.get("hash") {
                                def.hash = Some(expect_string(v, "hash")?);
                            }
                            if let Some(Value::Map(env)) = fields.get("env") {
                                for (name, value) in env {
                                    def.env
                                        .insert(name.clone(), expect_string(value, "env value")?);
                                }
                            }
                            if let Some(Value::Array(args)) = fields.get("args") {
                                for arg in args {
                                    def.args.push(expect_string(arg, "arg")?);
                                }
                            }
                            if let Some(v) = fields.get("stdio") {
                                let stdio = expect_string(v, "stdio")?;
                                if stdio != "null" && stdio != "host" {
                                    return Err(RuntimeError::assembly(format!(
                                        "block '{block_name}' stdio must be 'null' or 'host'"
                                    )));
                                }
                                def.stdio = stdio;
                            }
                            if let Some(Value::Bool(spawn)) = fields.get("spawn") {
                                def.spawn = *spawn;
                            }
                            def.network = fields.get("network").cloned();
                            def
                        }
                        _ => {
                            return Err(RuntimeError::assembly(format!(
                                "block '{block_name}' must be a string or map"
                            )))
                        }
                    };
                    blocks.insert(block_name.clone(), def);
                }
            }
            _ => return Err(RuntimeError::assembly("missing 'blocks' map")),
        }

        let public = expect_string(
            map.get("public")
                .ok_or_else(|| RuntimeError::assembly("missing 'public' block name"))?,
            "public",
        )?;
        if !blocks.contains_key(&public) {
            return Err(RuntimeError::assembly(format!(
                "public block '{public}' is not in blocks"
            )));
        }

        if map
            .get("wiring")
            .is_some_and(|value| !matches!(value, Value::Array(_)))
        {
            return Err(RuntimeError::assembly(
                "wiring must be an array of declarations",
            ));
        }
        let mut wiring = Vec::new();
        if let Some(Value::Array(lines)) = map.get("wiring") {
            for line in lines {
                wiring.push(parse_wire_line(&expect_string(line, "wiring entry")?)?);
            }
        }

        let mut imports = BTreeMap::new();
        if let Some(Value::Map(entries)) = map.get("imports") {
            for (import_name, description) in entries {
                imports.insert(
                    import_name.clone(),
                    expect_string(description, "import description")?,
                );
            }
        }

        // Validate wiring references.
        for wire in &wiring {
            if !blocks.contains_key(&wire.block) {
                return Err(RuntimeError::assembly(format!(
                    "wiring references unknown block '{}'",
                    wire.block
                )));
            }
            match &wire.target {
                WireTarget::Block(target) if !blocks.contains_key(target) => {
                    return Err(RuntimeError::assembly(format!(
                        "wiring references unknown target block '{target}'"
                    )));
                }
                WireTarget::Import(import) if !imports.contains_key(import) => {
                    return Err(RuntimeError::assembly(format!(
                        "wiring references undeclared import '${import}'"
                    )));
                }
                _ => {}
            }
        }

        let mut config = BTreeMap::new();
        if let Some(Value::Map(entries)) = map.get("config") {
            for (block_name, block_config) in entries {
                if !blocks.contains_key(block_name) {
                    return Err(RuntimeError::assembly(format!(
                        "config.{block_name}: unknown block"
                    )));
                }
                config.insert(block_name.clone(), block_config.clone());
            }
        }

        let mut failure = BTreeMap::new();
        if let Some(Value::Map(entries)) = map.get("failure") {
            for (block_name, policy) in entries {
                if !blocks.contains_key(block_name) {
                    return Err(RuntimeError::assembly(format!(
                        "failure.{block_name}: unknown block"
                    )));
                }
                let policy = match expect_string(policy, &format!("failure.{block_name}"))?.as_str() {
                    "fail-fast" => FailurePolicy::FailFast,
                    "isolate" => FailurePolicy::Isolate,
                    other => {
                        return Err(RuntimeError::assembly(format!(
                            "unsupported failure policy '{other}' (strawman supports fail-fast, isolate)"
                        )))
                    }
                };
                failure.insert(block_name.clone(), policy);
            }
        }

        let def = Self {
            name,
            version,
            blocks,
            public,
            wiring,
            config,
            failure,
            imports,
        };
        def.validate_wiring()?;
        Ok(def)
    }

    /// Refuse mounts that would overlap in one block's namespace: two
    /// wiring entries at the same prefix (one would silently shadow the
    /// other), and a wire at or beneath `config` in a block that has config
    /// (the runtime mounts that block's config there, read-only). Run by
    /// the parser and again at instantiation, for definitions built or
    /// edited in code.
    pub fn validate_wiring(&self) -> Result<()> {
        let mut mounted = std::collections::BTreeSet::new();
        for wire in &self.wiring {
            if !mounted.insert((wire.block.as_str(), &wire.prefix)) {
                return Err(RuntimeError::assembly(format!(
                    "block '{}' wires '{}' twice",
                    wire.block, wire.prefix
                )));
            }
            if self.config.contains_key(&wire.block) && &wire.prefix[0] == "config" {
                return Err(RuntimeError::assembly(format!(
                    "block '{}' wires '{}', which collides with its config mounted at 'config'",
                    wire.block, wire.prefix
                )));
            }
        }
        Ok(())
    }

    /// Parse a definition from JSON or YAML source text: text whose first
    /// non-space character is `{` is JSON, anything else YAML. YAML needs
    /// the `yaml` feature (a default); without it such text is refused.
    ///
    /// Also available through `std::str::FromStr`; the inherent method
    /// exists so callers don't need the trait import.
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(source: &str) -> Result<Self> {
        let json: serde_json::Value = if source.trim_start().starts_with('{') {
            serde_json::from_str(source)
                .map_err(|e| RuntimeError::assembly(format!("bad JSON definition: {e}")))?
        } else {
            parse_yaml(source)?
        };
        let value = structfs_serde_store::json_to_value(json)
            .map_err(|e| RuntimeError::assembly(format!("definition exceeds limits: {e}")))?;
        Self::from_value(&value)
    }

    /// This definition as the Value [`Self::from_value`] reads back (what
    /// `instances` in a management store takes). Extension (`x-`) fields
    /// are not kept.
    pub fn to_value(&self) -> Value {
        self.to_value_with(&|_, block| match &block.inline {
            Some(inline) => inline.to_value(),
            None => Value::from(block.artifact.as_str()),
        })
    }

    /// This definition as a Value that [`Self::from_value`] reads back,
    /// each block's artifact as `artifact` names it (a nested assembly's
    /// may be its definition inline). Extension (`x-`) fields are not kept.
    pub(crate) fn to_value_with(&self, artifact: &dyn Fn(&str, &BlockDef) -> Value) -> Value {
        let mut map = BTreeMap::from([
            ("assembly".to_string(), Value::from(self.name.as_str())),
            ("public".to_string(), Value::from(self.public.as_str())),
            (
                "blocks".to_string(),
                Value::Map(
                    self.blocks
                        .iter()
                        .map(|(name, block)| (name.clone(), block.to_value(artifact(name, block))))
                        .collect(),
                ),
            ),
        ]);
        if let Some(version) = &self.version {
            map.insert("version".to_string(), Value::from(version.as_str()));
        }
        if !self.wiring.is_empty() {
            map.insert(
                "wiring".to_string(),
                Value::Array(
                    self.wiring
                        .iter()
                        .map(|wire| {
                            let target = match &wire.target {
                                WireTarget::Block(block) => block.clone(),
                                WireTarget::Import(import) => format!("${import}"),
                            };
                            Value::String(format!("{}:/{} -> {target}", wire.block, wire.prefix))
                        })
                        .collect(),
                ),
            );
        }
        let strings = |entries: &BTreeMap<String, String>| {
            Value::Map(
                entries
                    .iter()
                    .map(|(k, v)| (k.clone(), Value::from(v.as_str())))
                    .collect(),
            )
        };
        if !self.imports.is_empty() {
            map.insert("imports".to_string(), strings(&self.imports));
        }
        if !self.config.is_empty() {
            map.insert(
                "config".to_string(),
                Value::Map(self.config.clone().into_iter().collect()),
            );
        }
        if !self.failure.is_empty() {
            map.insert(
                "failure".to_string(),
                Value::Map(
                    self.failure
                        .iter()
                        .map(|(block, policy)| {
                            let policy = match policy {
                                FailurePolicy::FailFast => "fail-fast",
                                FailurePolicy::Isolate => "isolate",
                            };
                            (block.clone(), Value::from(policy))
                        })
                        .collect(),
                ),
            );
        }
        Value::Map(map)
    }

    /// The failure policy for a block (default fail-fast).
    pub fn failure_policy(&self, block: &str) -> FailurePolicy {
        self.failure.get(block).copied().unwrap_or_default()
    }
}

impl std::str::FromStr for AssemblyDef {
    type Err = RuntimeError;

    fn from_str(source: &str) -> Result<Self> {
        AssemblyDef::from_str(source)
    }
}

/// A YAML definition's text, as JSON.
#[cfg(feature = "yaml")]
fn parse_yaml(source: &str) -> Result<serde_json::Value> {
    serde_norway::from_str(source)
        .map_err(|e| RuntimeError::assembly(format!("bad YAML definition: {e}")))
}

/// Without the `yaml` feature a definition is JSON (or a Value): text that
/// is not a JSON object is refused, saying why.
#[cfg(not(feature = "yaml"))]
fn parse_yaml(_source: &str) -> Result<serde_json::Value> {
    Err(RuntimeError::assembly(
        "a definition that is not a JSON object is YAML, which needs \
         featherweight-runtime's `yaml` feature",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "yaml")]
    use structfs_core_store::path;

    const DEMO_YAML: &str = r#"
assembly: demo
version: "1.0.0"
blocks:
  shell: builtin:shell
  kv:
    artifact: builtin:kv
    serialization: application/json
public: shell
wiring:
  - "shell:/services/kv -> kv"
config:
  shell:
    prompt: "iso> "
failure:
  kv: isolate
"#;

    #[cfg(not(feature = "yaml"))]
    #[test]
    fn yaml_needs_the_feature() {
        let err = AssemblyDef::from_str(DEMO_YAML).unwrap_err().to_string();
        assert!(err.contains("`yaml` feature"), "{err}");
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn parses_yaml_definition() {
        let def = AssemblyDef::from_str(DEMO_YAML).unwrap();
        assert_eq!(def.name, "demo");
        assert_eq!(def.public, "shell");
        assert_eq!(def.blocks["shell"].artifact, "builtin:shell");
        assert_eq!(def.blocks["kv"].serialization, "application/json");
        assert_eq!(def.wiring.len(), 1);
        assert_eq!(def.wiring[0].prefix, path!("services/kv"));
        assert_eq!(def.wiring[0].target, WireTarget::Block("kv".to_string()));
        assert_eq!(def.failure_policy("kv"), FailurePolicy::Isolate);
        assert_eq!(def.failure_policy("shell"), FailurePolicy::FailFast);
    }

    #[test]
    fn parses_json_definition() {
        let def = AssemblyDef::from_str(
            r#"{"assembly": "j", "blocks": {"a": "builtin:echo"}, "public": "a"}"#,
        )
        .unwrap();
        assert_eq!(def.name, "j");
    }

    #[test]
    fn rejects_unknown_public() {
        let err = AssemblyDef::from_str(
            r#"{"assembly": "x", "blocks": {"a": "builtin:echo"}, "public": "nope"}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("public"));
    }

    #[test]
    fn rejects_wiring_to_unknown_block() {
        let err = AssemblyDef::from_str(
            r#"{"assembly": "x", "blocks": {"a": "builtin:echo"}, "public": "a",
                "wiring": ["a:/services/b -> b"]}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown target"));
    }

    #[test]
    fn rejects_wiring_iso_prefix() {
        let err = AssemblyDef::from_str(
            r#"{"assembly": "x", "blocks": {"a": "builtin:echo"}, "public": "a",
                "wiring": ["a:/iso/time -> a"]}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("reserved"));
    }

    #[test]
    fn imports_are_declared_and_referenced() {
        let def = AssemblyDef::from_str(
            r#"{"assembly": "x", "blocks": {"a": "builtin:echo"}, "public": "a",
                "imports": {"logger": "Logging service"},
                "wiring": ["a:/services/logger -> $logger"]}"#,
        )
        .unwrap();
        assert_eq!(
            def.wiring[0].target,
            WireTarget::Import("logger".to_string())
        );

        let err = AssemblyDef::from_str(
            r#"{"assembly": "x", "blocks": {"a": "builtin:echo"}, "public": "a",
                "wiring": ["a:/services/logger -> $logger"]}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("undeclared import"));
    }
}

#[cfg(test)]
mod validation_regressions {
    use super::*;
    use serde_json::json;

    #[cfg(feature = "yaml")]
    #[test]
    fn rejects_malformed_sections_and_references_in_json_and_yaml() {
        for (field, value, diagnostic) in [
            ("config", json!(false), "config"),
            ("config", json!({"ghost": {}}), "config.ghost"),
            ("failure", json!({"ghost": "isolate"}), "failure.ghost"),
            ("failure", json!([]), "failure"),
            ("imports", json!(null), "imports"),
            ("wiring", json!({}), "wiring"),
            ("confg", json!({}), "confg"),
        ] {
            let mut definition =
                json!({"assembly":"example","blocks":{"a":"embedded:a"},"public":"a"});
            definition[field] = value;
            for source in [
                definition.to_string(),
                serde_norway::to_string(&definition).unwrap(),
            ] {
                let error = AssemblyDef::from_str(&source).unwrap_err().to_string();
                assert!(error.contains(diagnostic), "{error}");
            }
        }
    }

    #[test]
    fn rejects_malformed_block_fields() {
        for (field, value) in [
            ("env", json!(false)),
            ("args", json!({})),
            ("spawn", json!("false")),
            ("spwan", json!(false)),
            ("network", json!(["connect"])),
        ] {
            let mut definition =
                json!({"assembly":"example","blocks":{"a":{"artifact":"embedded:a"}},"public":"a"});
            definition["blocks"]["a"][field] = value;
            let error = AssemblyDef::from_str(&definition.to_string())
                .unwrap_err()
                .to_string();
            assert!(error.contains(&format!("blocks.a.{field}")), "{error}");
        }
    }

    /// A definition's Value reads back as the same definition, a nested
    /// assembly given inline included (a checkpoint's resolved form).
    #[test]
    fn a_definition_reads_back_from_its_value() {
        let def = AssemblyDef::from_str(
            r#"{"assembly":"a","version":"1","public":"c",
                "blocks":{"c":{"artifact":"c.wasm","args":["1"],"env":{"K":"v"},
                               "stdio":"host","spawn":true,"network":{"expose":[80]}},
                          "n":{"artifact":{"assembly":"inner","blocks":{"k":"k.wasm"},
                                           "public":"k","imports":{"log":"a log"}}}},
                "imports":{"log":"a log"},
                "wiring":["c:/svc -> n","n:/log -> $log"],
                "config":{"c":{"x":1}},"failure":{"c":"isolate"}}"#,
        )
        .unwrap();
        assert!(def.blocks["n"].inline.is_some());
        let again = AssemblyDef::from_value(&def.to_value()).unwrap();
        assert_eq!(again, def);
    }

    /// YAML is a surface syntax only: anchors, flow collections, quoted
    /// scalars, and block literals parse to the same definition as JSON.
    #[cfg(feature = "yaml")]
    #[test]
    fn yaml_and_json_sources_parse_identically() {
        let yaml = r#"
assembly: same
version: "1.0"
blocks:
  a: &echo builtin:echo
  b: *echo
  c:
    artifact: builtin:kv
    args: [one, "2", 'three']
    env: {HOME: /blocks}
    spawn: true
public: a
wiring:
  - "a:/services/b -> b"
config:
  a:
    count: 3
    ratio: 0.5
    enabled: true
    nothing: null
    text: |
      two
      lines
"#;
        let json = json!({
            "assembly": "same", "version": "1.0",
            "blocks": {"a": "builtin:echo", "b": "builtin:echo",
                "c": {"artifact": "builtin:kv", "args": ["one", "2", "three"],
                      "env": {"HOME": "/blocks"}, "spawn": true}},
            "public": "a",
            "wiring": ["a:/services/b -> b"],
            "config": {"a": {"count": 3, "ratio": 0.5, "enabled": true,
                             "nothing": null, "text": "two\nlines\n"}}
        });
        assert_eq!(
            AssemblyDef::from_str(yaml).unwrap(),
            AssemblyDef::from_str(&json.to_string()).unwrap()
        );
    }

    #[test]
    fn overlapping_mounts_are_refused() {
        let duplicate = json!({"assembly":"x","blocks":{"a":"builtin:echo","b":"builtin:kv"},
            "public":"a","wiring":["a:/services/kv -> b","a:/services/kv -> a"]});
        let error = AssemblyDef::from_str(&duplicate.to_string())
            .unwrap_err()
            .to_string();
        assert!(error.contains("twice"), "{error}");
        // The same prefix in two different blocks is two namespaces: fine.
        AssemblyDef::from_str(
            &json!({"assembly":"x","blocks":{"a":"builtin:echo","b":"builtin:kv"},
                "public":"a","wiring":["a:/services/kv -> b","b:/services/kv -> a"]})
            .to_string(),
        )
        .unwrap();
        for prefix in ["config", "config/extra"] {
            let collides = json!({"assembly":"x","blocks":{"a":"builtin:echo","b":"builtin:kv"},
                "public":"a","wiring":[format!("a:/{prefix} -> b")],"config":{"a":{"k":1}}});
            let error = AssemblyDef::from_str(&collides.to_string())
                .unwrap_err()
                .to_string();
            assert!(error.contains("collides with its config"), "{error}");
        }
        // Without config, `config` is an ordinary prefix.
        AssemblyDef::from_str(
            &json!({"assembly":"x","blocks":{"a":"builtin:echo","b":"builtin:kv"},
                "public":"a","wiring":["a:/config -> b"]})
            .to_string(),
        )
        .unwrap();
        // A definition edited in code is checked again at instantiation.
        let mut def = AssemblyDef::from_str(
            &json!({"assembly":"x","blocks":{"a":"builtin:echo","b":"builtin:kv"},
                "public":"a","wiring":["a:/services/kv -> b"]})
            .to_string(),
        )
        .unwrap();
        def.wiring.push(def.wiring[0].clone());
        assert!(def.validate_wiring().is_err());
    }

    /// A block's network declaration is kept as written, for the network
    /// provider to read.
    #[test]
    fn network_declarations_are_kept() {
        let def = AssemblyDef::from_str(
            &json!({"assembly":"x","blocks":{"a":{"artifact":"builtin:echo",
                "network":{"expose":[80],"connect":["api.example:443"]}}},"public":"a"})
            .to_string(),
        )
        .unwrap();
        let network = def.blocks["a"].network.clone().unwrap();
        assert_eq!(
            network.get(&structfs_core_store::path!("connect/0")),
            Some(&Value::from("api.example:443"))
        );
        assert!(AssemblyDef::from_str(
            r#"{"assembly": "x", "blocks": {"a": "builtin:echo"}, "public": "a"}"#
        )
        .unwrap()
        .blocks["a"]
            .network
            .is_none());
    }

    #[test]
    fn extensions_and_application_config_remain_open() {
        AssemblyDef::from_str(&json!({"assembly":"example", "x-owner":false,
            "blocks":{"a":{"artifact":"embedded:a","x-note":[]}}, "public":"a", "config":{"a":false}}).to_string()).unwrap();
    }
}
