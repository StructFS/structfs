//! Featherweight: a strawman Isotope runtime.
//!
//! Blocks are pico-processes whose entire world is StructFS reads and
//! writes; assemblies compose them with capability wiring. See
//! `featherweight-runtime` for the runtime library and the `fw` binary
//! for the CLI (`fw shell`, `fw run <assembly>`).
//!
//! This crate's library holds what the CLI grants beyond the runtime: the
//! [`network`] it provides as the `$net` import, the process setup
//! the CLI does for it ([`raise_open_file_limit`]), the [`checkpoints`]
//! directory format, and the [`control`] socket that serves a run's
//! management store to other processes.

pub mod checkpoints;
pub mod control;
pub mod network;

/// The most open files a macOS process may ask for (`OPEN_MAX`), where the
/// hard limit reads unlimited but `setrlimit` refuses more.
#[cfg(target_os = "macos")]
const MACOS_OPEN_MAX: u64 = 10240;

/// Raise this process's soft limit on open files to its hard limit (on
/// macOS at most `OPEN_MAX`, 10240), never lowering it; the soft limit
/// in effect afterwards, or `None` where there is no such limit.
///
/// Every connection a block's network grant carries is a host socket, and
/// a shell's default soft limit is low (256 on macOS), so a block serving
/// a few dozen clients would otherwise fail with "too many open files".
/// `fw` calls this at startup, as servers commonly do; the hard limit,
/// which only a privileged process may raise, stays the operator's bound.
/// An embedder of the runtime library decides for its own process.
// `rlim_t` is `u64` here but not on every unix: the casts are portable.
#[allow(clippy::unnecessary_cast)]
pub fn raise_open_file_limit() -> Option<u64> {
    #[cfg(unix)]
    {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: getrlimit/setrlimit with a valid rlimit for the call.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
            return None;
        }
        let current = limit.rlim_cur as u64;
        #[allow(unused_mut)]
        let mut target = limit.rlim_max as u64;
        #[cfg(target_os = "macos")]
        {
            target = target.min(MACOS_OPEN_MAX);
        }
        if target > current {
            let raised = libc::rlimit {
                rlim_cur: target as libc::rlim_t,
                rlim_max: limit.rlim_max,
            };
            // SAFETY: as above.
            if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raised) } == 0 {
                return Some(target);
            }
        }
        Some(current)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Give the public block of an assembly `fw run` drives the host's stdio
/// (`stdio: host`) when its definition (`source`, parsed into `def`)
/// leaves `stdio` out; an explicit `stdio: null` stands.
///
/// The runtime's default is `null` (EOF on input, output to the log), and
/// which blocks get real stdio is the runtime's decision (Isotope spec
/// 09). For `fw run` the public block is the program being run: without
/// this, a one-block assembly whose block writes `iso/stdio/stdout` or
/// `iso/console/tx` printed nothing at all. A public block that is a
/// nested assembly is left alone: such a block takes no `stdio` (spec
/// 02), and its own definition says which of its blocks get the host's.
pub fn default_public_stdio(def: &mut featherweight_runtime::AssemblyDef, source: &str) {
    if declares_stdio(source, &def.public) {
        return;
    }
    let Some(block) = def.blocks.get_mut(&def.public) else {
        return;
    };
    let nested = [".json", ".yaml", ".yml"]
        .iter()
        .any(|extension| block.artifact.ends_with(extension));
    if !nested {
        block.stdio = "host".to_string();
    }
}

/// Whether `source` (JSON, else YAML, as the runtime reads a definition)
/// gives `block` a `stdio` field. One it cannot read counts as declaring
/// it, so nothing is changed.
fn declares_stdio(source: &str, block: &str) -> bool {
    let parsed: Option<serde_json::Value> = if source.trim_start().starts_with('{') {
        serde_json::from_str(source).ok()
    } else {
        serde_norway::from_str(source).ok()
    };
    match parsed {
        None => true,
        Some(definition) => definition
            .get("blocks")
            .and_then(|blocks| blocks.get(block))
            .and_then(|block| block.get("stdio"))
            .is_some(),
    }
}

#[cfg(test)]
mod stdio_tests {
    use super::default_public_stdio;
    use featherweight_runtime::AssemblyDef;

    fn public_stdio(source: &str) -> String {
        let mut def = AssemblyDef::from_str(source).unwrap();
        default_public_stdio(&mut def, source);
        def.blocks[&def.public].stdio.clone()
    }

    /// Left out, the public block's stdio is the host's — short form or
    /// map, JSON or YAML; said, it stands; other blocks keep `null`.
    #[test]
    fn the_public_block_defaults_to_the_hosts_stdio() {
        assert_eq!(
            public_stdio(r#"{"assembly":"a","blocks":{"m":"m.wasm"},"public":"m"}"#),
            "host"
        );
        assert_eq!(
            public_stdio("assembly: a\nblocks:\n  m:\n    artifact: m.wasm\npublic: m\n"),
            "host"
        );
        assert_eq!(
            public_stdio(
                r#"{"assembly":"a","blocks":{"m":{"artifact":"m.wasm","stdio":"null"}},
                    "public":"m"}"#
            ),
            "null"
        );
        assert_eq!(
            public_stdio(
                "assembly: a\nblocks:\n  m:\n    artifact: m.wasm\n    stdio: \"null\"\npublic: m\n"
            ),
            "null"
        );
        let source = r#"{"assembly":"a","blocks":{"m":"m.wasm","s":"s.wasm"},"public":"m"}"#;
        let mut def = AssemblyDef::from_str(source).unwrap();
        default_public_stdio(&mut def, source);
        assert_eq!(def.blocks["s"].stdio, "null");
    }

    /// A nested assembly as the public block takes no `stdio`.
    #[test]
    fn a_nested_public_block_is_left_alone() {
        for artifact in ["child.json", "child.yaml", "child.yml"] {
            assert_eq!(
                public_stdio(&format!(
                    r#"{{"assembly":"a","blocks":{{"m":"{artifact}"}},"public":"m"}}"#
                )),
                "null"
            );
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::raise_open_file_limit;

    #[test]
    #[allow(clippy::unnecessary_cast)]
    fn the_open_file_limit_is_raised_never_lowered() {
        let mut before = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: a valid rlimit for the call.
        assert_eq!(
            unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut before) },
            0
        );
        let raised = raise_open_file_limit().expect("unix has the limit");
        assert!(raised >= before.rlim_cur as u64);
        assert!(raised <= before.rlim_max as u64);
        // Idempotent: a second call keeps it.
        assert_eq!(raise_open_file_limit(), Some(raised));
    }
}
