//! REPL documentation store.
//!
//! Mounted at `/ctx/repl`, with docs at `/ctx/repl/docs`.
//! Mounting registers the redirect `/ctx/help/ctx/repl` -> `/ctx/repl/docs`.
//! The command list and mount types are generated from the command table
//! and `MountConfig::TYPES`.

use collection_literals::btree;
use std::collections::BTreeMap;

use structfs_core_store::{Error, Path, Reader, Record, Value, Writer};

use crate::command_table::COMMANDS;
use crate::mounts::MountConfig;

/// Documentation for the REPL itself.
///
/// Provides documentation at the `/docs` sub-path:
/// - `/docs` - Root manifest with title, description, children
/// - `/docs/commands` - Command reference
/// - `/docs/registers` - Register syntax
/// - `/docs/paths` - Path syntax
/// - `/docs/mounts` - Mount system
/// - `/docs/examples` - Usage examples
pub struct ReplDocsStore {
    docs: BTreeMap<String, Value>,
}

impl ReplDocsStore {
    pub fn new() -> Self {
        let docs = btree! {
            String::new() => Self::root_manifest(),
            "commands".into() => Self::commands_docs(),
            "registers".into() => Self::registers_docs(),
            "paths".into() => Self::paths_docs(),
            "examples".into() => Self::examples_docs(),
            "mounts".into() => Self::mounts_docs(),
        };
        Self { docs }
    }

    fn root_manifest() -> Value {
        Value::Map(btree! {
            "title".into() => Value::String("REPL Documentation".into()),
            "description".into() => Value::String("Interactive command-line interface for StructFS".into()),
            "children".into() => Value::Array(vec![
                Value::String("commands".into()),
                Value::String("registers".into()),
                Value::String("paths".into()),
                Value::String("mounts".into()),
                Value::String("examples".into()),
            ]),
            "keywords".into() => Value::Array(vec![
                Value::String("repl".into()),
                Value::String("cli".into()),
                Value::String("terminal".into()),
                Value::String("interactive".into()),
            ]),
        })
    }

    fn commands_docs() -> Value {
        let command_list: Vec<Value> = COMMANDS
            .iter()
            .map(|cmd| {
                let syntax = if cmd.usage.is_empty() {
                    cmd.name.to_string()
                } else {
                    format!("{} {}", cmd.name, cmd.usage)
                };
                Value::Map(btree! {
                    "name".into() => Value::String(cmd.name.to_string()),
                    "syntax".into() => Value::String(syntax),
                    "description".into() => Value::String(cmd.summary.to_string()),
                })
            })
            .collect();
        let aliases: BTreeMap<String, Value> = COMMANDS
            .iter()
            .flat_map(|cmd| {
                cmd.aliases
                    .iter()
                    .map(|alias| (alias.to_string(), Value::String(cmd.name.to_string())))
            })
            .collect();

        Value::Map(btree! {
            "title".into() => Value::String("Commands".into()),
            "description".into() => Value::String("Available REPL commands and their syntax".into()),
            "commands".into() => Value::Array(command_list),
            "aliases".into() => Value::Map(aliases),
        })
    }

    fn registers_docs() -> Value {
        let examples = [
            "@result read /ctx/sys/time/now",
            "read @result",
            "@path read /ctx/sys/env/HOME",
            "read *@path",
        ];

        Value::Map(btree! {
            "title".into() => Value::String("Registers".into()),
            "description".into() => Value::String("Named storage for command outputs".into()),
            "syntax".into() => Value::Map(btree! {
                "capture".into() => Value::String("@name <command> - Store command output in register".into()),
                "read".into() => Value::String("read @name - Read register value".into()),
                "dereference".into() => Value::String("*@name - Use register value as path".into()),
                "write".into() => Value::String("write @name <value> - Set register directly".into()),
                "delete".into() => Value::String("write @name null - Delete a register (@name/sub null deletes inside it)".into()),
            }),
            "examples".into() => Value::Array(
                examples.iter().map(|s| Value::String(s.to_string())).collect()
            ),
        })
    }

    fn paths_docs() -> Value {
        let rules = [
            "Paths are slash-separated components",
            "A leading slash makes a path absolute; otherwise it is relative to the current path (see cd/pwd)",
            "`.` is the current path and `..` its parent, anywhere in a path (never above the root)",
            "Components must be valid identifiers or integers",
            "Trailing slashes are normalized away",
            "Empty components (//) are normalized",
        ];

        let examples = [
            ("/ctx/sys/time/now", "Absolute path"),
            (
                "sys/time/now",
                "Relative path: /ctx/sys/time/now after `cd /ctx`",
            ),
            (
                "../http",
                "Parent-relative path: /ctx/http after `cd /ctx/sys`",
            ),
            ("data/users/0", "Numeric component for array access"),
        ];

        let example_list: Vec<Value> = examples
            .iter()
            .map(|(path, desc)| {
                Value::Map(btree! {
                    "path".into() => Value::String(path.to_string()),
                    "description".into() => Value::String(desc.to_string()),
                })
            })
            .collect();

        Value::Map(btree! {
            "title".into() => Value::String("Path Syntax".into()),
            "description".into() => Value::String("How paths work in StructFS".into()),
            "rules".into() => Value::Array(rules.iter().map(|s| Value::String(s.to_string())).collect()),
            "examples".into() => Value::Array(example_list),
        })
    }

    fn mounts_docs() -> Value {
        let type_list: Vec<Value> = MountConfig::TYPES
            .iter()
            .map(|(name, desc)| {
                Value::Map(btree! {
                    "type".into() => Value::String(name.to_string()),
                    "description".into() => Value::String(desc.to_string()),
                })
            })
            .collect();

        Value::Map(btree! {
            "title".into() => Value::String("Mount System".into()),
            "description".into() => Value::String("How stores are mounted and managed".into()),
            "operations".into() => Value::Map(btree! {
                "list".into() => Value::String("read /ctx/mounts - List all mounts".into()),
                "mount".into() => Value::String("write /ctx/mounts/<name> {\"type\": \"memory\"} - Create mount".into()),
                "unmount".into() => Value::String("write /ctx/mounts/<name> null - Remove mount".into()),
                "inspect".into() => Value::String("read /ctx/mounts/<name> - Get mount config".into()),
            }),
            "types".into() => Value::Array(type_list),
        })
    }

    fn examples_docs() -> Value {
        let examples: &[(&str, &[&str])] = &[
            ("Read system time", &["read /ctx/sys/time/now"]),
            (
                "Make HTTP request",
                &[
                    "@req write /ctx/http_sync {\"method\": \"GET\", \"path\": \"https://api.example.com/data\"}",
                    "read *@req",
                ],
            ),
            (
                "Create and use a store",
                &[
                    "write /ctx/mounts/mydata {\"type\": \"memory\"}",
                    "write /mydata/users/alice {\"name\": \"Alice\", \"age\": 30}",
                    "read /mydata/users/alice",
                ],
            ),
            (
                "Work with registers",
                &["@home read /ctx/sys/env/HOME", "read @home"],
            ),
        ];

        let example_list: Vec<Value> = examples
            .iter()
            .map(|(title, commands)| {
                Value::Map(btree! {
                    "title".into() => Value::String(title.to_string()),
                    "commands".into() => Value::Array(
                        commands.iter().map(|c| Value::String(c.to_string())).collect()
                    ),
                })
            })
            .collect();

        Value::Map(btree! {
            "title".into() => Value::String("Examples".into()),
            "description".into() => Value::String("Common usage patterns".into()),
            "examples".into() => Value::Array(example_list),
        })
    }
}

impl Default for ReplDocsStore {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader for ReplDocsStore {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        // Must be under /docs path
        if from.is_empty() {
            return Ok(None); // Root of ReplStore, not docs
        }

        if &from[0] != "docs" {
            return Ok(None); // Not a docs path
        }

        // `docs/{section}/...` navigates inside that section's document;
        // any other `docs/...` path navigates inside the root manifest, so
        // every key a document lists reads back (`docs/title`,
        // `docs/commands/aliases/regs`).
        let section = from.iter().nth(1).and_then(|name| self.docs.get(name));
        let (doc, within) = match section {
            Some(section) => (section, from.slice(2, from.len())),
            None => (&self.docs[""], from.slice(1, from.len())),
        };
        Ok(doc.get(&within).cloned().map(Record::parsed))
    }
}

impl Writer for ReplDocsStore {
    fn write(&mut self, _to: &Path, _data: Record) -> Result<Path, Error> {
        Err(Error::permission_denied("REPL docs are read-only"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::{path, NoCodec};

    #[test]
    fn repl_docs_has_root_manifest() {
        let mut store = ReplDocsStore::new();
        let result = store.read(&path!("docs")).unwrap().unwrap();
        let value = result.into_value(&NoCodec).unwrap();

        match value {
            Value::Map(map) => {
                assert_eq!(
                    map.get("title"),
                    Some(&Value::String("REPL Documentation".into()))
                );
                assert!(map.contains_key("children"));
                assert!(map.contains_key("keywords"));
            }
            _ => panic!("Expected map"),
        }
    }

    #[test]
    fn repl_docs_has_commands() {
        let mut store = ReplDocsStore::new();
        let result = store.read(&path!("docs/commands")).unwrap().unwrap();
        let value = result.into_value(&NoCodec).unwrap();

        match value {
            Value::Map(map) => {
                let Some(Value::Array(commands)) = map.get("commands") else {
                    panic!("commands list");
                };
                assert_eq!(commands.len(), COMMANDS.len());
                let Some(Value::Map(aliases)) = map.get("aliases") else {
                    panic!("alias map");
                };
                assert_eq!(aliases.get("regs"), Some(&Value::from("registers")));
            }
            _ => panic!("Expected map"),
        }
    }

    #[test]
    fn repl_docs_has_registers() {
        let mut store = ReplDocsStore::new();
        let result = store.read(&path!("docs/registers")).unwrap().unwrap();
        let value = result.into_value(&NoCodec).unwrap();

        match value {
            Value::Map(map) => {
                assert!(map.contains_key("syntax"));
                assert!(map.contains_key("examples"));
            }
            _ => panic!("Expected map"),
        }
    }

    #[test]
    fn repl_docs_has_paths() {
        let mut store = ReplDocsStore::new();
        let result = store.read(&path!("docs/paths")).unwrap().unwrap();
        let value = result.into_value(&NoCodec).unwrap();

        match value {
            Value::Map(map) => {
                assert!(map.contains_key("rules"));
                assert!(map.contains_key("examples"));
            }
            _ => panic!("Expected map"),
        }
    }

    /// The documented examples resolve the way their descriptions say,
    /// through the REPL's own path resolution.
    #[test]
    fn repl_path_doc_examples_match_resolution() {
        let mut ctx = crate::store_context::StoreContext::new();
        let rules = format!("{:?}", ReplDocsStore::paths_docs());
        assert!(!rules.contains("optional"), "{rules}");
        assert!(rules.contains("relative to the current path"), "{rules}");
        for (cwd, arg, expected) in [
            ("ctx", "/ctx/sys/time/now", "ctx/sys/time/now"),
            ("ctx", "sys/time/now", "ctx/sys/time/now"),
            ("ctx/sys", "../http", "ctx/http"),
        ] {
            assert!(rules.contains(arg), "{arg} documented");
            ctx.set_current_path(Path::parse(cwd).unwrap());
            assert_eq!(ctx.resolve_path(arg).unwrap().to_string(), expected);
        }
    }

    #[test]
    fn repl_docs_has_mounts() {
        let mut store = ReplDocsStore::new();
        let result = store.read(&path!("docs/mounts")).unwrap().unwrap();
        let value = result.into_value(&NoCodec).unwrap();

        match value {
            Value::Map(map) => {
                assert!(map.contains_key("operations"));
                assert!(map.contains_key("types"));
            }
            _ => panic!("Expected map"),
        }
    }

    #[test]
    fn repl_docs_has_examples() {
        let mut store = ReplDocsStore::new();
        let result = store.read(&path!("docs/examples")).unwrap().unwrap();
        let value = result.into_value(&NoCodec).unwrap();

        match value {
            Value::Map(map) => {
                assert!(map.contains_key("examples"));
            }
            _ => panic!("Expected map"),
        }
    }

    #[test]
    fn repl_docs_root_returns_none() {
        let mut store = ReplDocsStore::new();
        let result = store.read(&path!("")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn repl_docs_non_docs_path_returns_none() {
        let mut store = ReplDocsStore::new();
        let result = store.read(&path!("other")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn repl_docs_unknown_topic_returns_none() {
        let mut store = ReplDocsStore::new();
        let result = store.read(&path!("docs/unknown")).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn every_listed_key_reads_back() {
        use structfs_core_store::conformance::check_read_consistency;

        let mut store = ReplDocsStore::new();
        check_read_consistency(&mut store, &path!("docs"), 6);
        let Some(Value::Map(root)) = store.docs.get("").cloned() else {
            panic!("root manifest")
        };
        let Some(Value::Array(children)) = root.get("children") else {
            panic!("children")
        };
        for child in children {
            let Value::String(section) = child else {
                panic!("section names are strings")
            };
            assert!(
                !root.contains_key(section),
                "section {section} would shadow a manifest key"
            );
            let at = path!("docs").join(&Path::parse(section).unwrap());
            check_read_consistency(&mut store, &at, 6);
        }

        let read = |store: &mut ReplDocsStore, at: Path| {
            store
                .read(&at)
                .unwrap()
                .and_then(|r| r.into_value(&NoCodec).ok())
        };
        assert_eq!(
            read(&mut store, path!("docs/title")),
            Some(Value::String("REPL Documentation".into()))
        );
        assert_eq!(
            read(&mut store, path!("docs/commands/title")),
            Some(Value::String("Commands".into()))
        );
        assert_eq!(
            read(&mut store, path!("docs/commands/aliases/regs")),
            Some(Value::from("registers"))
        );
        assert_eq!(read(&mut store, path!("docs/commands/nope")), None);
    }

    #[test]
    fn repl_docs_is_read_only() {
        let mut store = ReplDocsStore::new();
        let result = store.write(&path!("docs/test"), Record::parsed(Value::Null));
        assert!(result.is_err());
    }

    #[test]
    fn repl_docs_default() {
        let store: ReplDocsStore = Default::default();
        assert!(!store.docs.is_empty());
    }
}
