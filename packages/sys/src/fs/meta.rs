//! The `meta/...` lens: machine-readable affordances for the fs store.

use std::io::Seek;

use collection_literals::btree;
use structfs_core_store::{Error, Path, PathComponent, Reference, Value};

use super::encoding::{non_negative, ContentEncoding, OpenMode};
use super::handles::FileHandle;
use super::FsStore;

/// An accepted request field: (name, type, required).
type Field = (&'static str, &'static str, bool);

/// The path actions, with their `accepts` fields.
const ACTIONS: &[(&str, &[Field])] = &[
    (
        "open",
        &[
            ("path", "string", true),
            ("mode", "string", false),
            ("encoding", "string", false),
        ],
    ),
    ("stat", &[("path", "string", true)]),
    ("readdir", &[("path", "string", true)]),
    (
        "mkdir",
        &[("path", "string", true), ("recursive", "boolean", false)],
    ),
    ("rmdir", &[("path", "string", true)]),
    ("unlink", &[("path", "string", true)]),
    (
        "rename",
        &[("from", "string", true), ("to", "string", true)],
    ),
];

fn type_name(name: &str) -> Value {
    Value::Map(btree! { "name".into() => Value::String(name.into()) })
}

fn strings(values: &[&str]) -> Value {
    Value::Array(values.iter().map(|s| Value::String((*s).into())).collect())
}

fn action_schema(action: &str, fields: &[Field]) -> Value {
    let mut accepts = std::collections::BTreeMap::new();
    for (name, ty, required) in fields {
        let mut field = btree! { "type".into() => type_name(ty) };
        if *required {
            field.insert("required".into(), Value::Bool(true));
        }
        match (action, *name) {
            ("open", "mode") => {
                field.insert("values".into(), strings(OpenMode::NAMES));
            }
            ("open", "encoding") => {
                field.insert("values".into(), strings(ContentEncoding::NAMES));
            }
            _ => {}
        }
        accepts.insert((*name).to_string(), Value::Map(field));
    }
    let mut schema = btree! {
        "type".into() => type_name("action"),
        "method".into() => Value::String("write".into()),
        "target".into() => Reference::new(action).to_value(),
        "accepts".into() => Value::Map(accepts),
    };
    let returns = match action {
        "open" => Some(Value::Map(btree! {
            "type".into() => type_name("handle"),
            "collection".into() => Reference::new("handles").to_value(),
        })),
        "stat" | "readdir" => Some(Value::Map(btree! {
            "type".into() => type_name(action),
            "collection".into() => Reference::new("results").to_value(),
        })),
        _ => None,
    };
    if let Some(returns) = returns {
        schema.insert("returns".into(), returns);
    }
    Value::Map(schema)
}

fn describe(readable: bool, writable: bool, description: &str) -> Value {
    let mut map = btree! {
        "description".into() => Value::String(description.into()),
    };
    if readable {
        map.insert("readable".into(), Value::Bool(true));
    }
    if writable {
        map.insert("writable".into(), Value::Bool(true));
    }
    Value::Map(map)
}

/// Whether `name` is one of the path actions (`open`, `stat`, ...).
pub(super) fn is_action(name: &str) -> bool {
    ACTIONS.iter().any(|(action, _)| *action == name)
}

/// The `meta` root: the store type plus a link to every described node.
fn meta_root() -> Value {
    let mut root = btree! {
        "type".into() => type_name("store"),
        "handles".into() => Reference::with_type("meta/handles", "collection").to_value(),
    };
    for (action, _) in ACTIONS {
        root.insert(
            (*action).to_string(),
            Reference::with_type(format!("meta/{action}"), "action").to_value(),
        );
    }
    Value::Map(root)
}

impl FsStore {
    /// Read `meta/{path}`. Each node is built whole and the rest of the path
    /// navigated inside it, so every key a node lists reads back: links in
    /// a listing (`meta.open`, `meta/handles/{id}.position`) abbreviate
    /// nodes served in full at their target.
    ///
    /// An action's schema is also what its action path reads as: `read open`
    /// is `read meta/open` (see the `Reader` impl).
    pub(super) fn read_meta(&self, path: &Path) -> Result<Option<Value>, Error> {
        let Some(first) = path.iter().next() else {
            return Ok(Some(meta_root()));
        };
        let rest = path.slice(1, path.len());
        if first == "handles" {
            return self.read_meta_handles(&rest);
        }
        if let Some((action, fields)) = ACTIONS.iter().find(|(action, _)| *action == first) {
            return Ok(action_schema(action, fields).get(&rest).cloned());
        }
        Ok(meta_root().get(path).cloned())
    }

    fn read_meta_handles(&self, path: &Path) -> Result<Option<Value>, Error> {
        let Some(id) = path.iter().next().and_then(PathComponent::id_of) else {
            let items = self
                .handles
                .keys()
                .map(|id| Reference::with_type(format!("meta/handles/{id}"), "handle").to_value())
                .collect();
            let listing = Value::Map(btree! {
                "type".into() => type_name("collection"),
                "items".into() => Value::Array(items),
            });
            return super::listing_read(listing, path, "handle");
        };
        let Some(handle) = self.handles.get(&id) else {
            return Ok(None);
        };
        let (summary, full) = Self::meta_handle(id, handle)?;
        if path.len() == 1 {
            return Ok(Some(summary));
        }
        Ok(full.get(&path.slice(1, path.len())).cloned())
    }

    /// A handle's meta node: `(summary, full)`. The summary is what
    /// `meta/handles/{id}` reads as — the live state inline plus a link per
    /// entry; `full` holds each entry as served beneath it.
    fn meta_handle(id: u64, handle: &FileHandle) -> Result<(Value, Value), Error> {
        let meta_prefix = format!("meta/handles/{id}");
        let data_prefix = format!("handles/{id}");
        let position = Value::Integer(position(handle)? as i64);
        let state = Value::Map(btree! {
            "position".into() => position.clone(),
            "encoding".into() => Value::String(handle.encoding.name().into()),
            "mode".into() => Value::String(handle.mode.name().into()),
            "file".into() => Value::String(handle.path.clone()),
        });
        let content = Reference::with_type(&data_prefix, "stream").to_value();
        let link = |entry: &str, ty: &str| {
            Reference::with_type(format!("{meta_prefix}/{entry}"), ty).to_value()
        };
        let summary = Value::Map(btree! {
            "state".into() => state.clone(),
            "position".into() => link("position", "integer"),
            "encoding".into() => link("encoding", "string"),
            "meta".into() => link("meta", "accessor"),
            "at".into() => link("at", "accessor"),
            "close".into() => link("close", "action"),
            "content".into() => content.clone(),
        });
        let full = Value::Map(btree! {
            "state".into() => state,
            "position".into() => Value::Map(btree! {
                "readable".into() => Value::Bool(true),
                "writable".into() => Value::Bool(true),
                "type".into() => Value::String("integer".into()),
                "value".into() => position,
                "description".into() => Value::String("Current byte offset. Write to seek.".into()),
            }),
            "encoding".into() => Value::Map(btree! {
                "readable".into() => Value::Bool(true),
                "type".into() => Value::String("string".into()),
                "value".into() => Value::String(handle.encoding.name().into()),
                "values".into() => strings(ContentEncoding::NAMES),
                "description".into() => Value::String("Content encoding, fixed at open.".into()),
            }),
            "meta".into() => describe(true, false, "File metadata (size, type)"),
            "at".into() => describe(
                true,
                true,
                "Read/write at offset: at/{offset} or at/{offset}/len/{n}",
            ),
            "close".into() => describe(false, true, "Close the file handle"),
            "content".into() => content,
        });
        Ok((summary, full))
    }

    /// Only `meta/handles/{id}/position` is writable: write an offset to seek.
    pub(super) fn write_meta(&mut self, path: &Path, value: &Value) -> Result<(), Error> {
        if !(path.len() == 3 && &path[0] == "handles" && &path[2] == "position") {
            return Err(Error::permission_denied(format!(
                "meta/{path} is not writable"
            )));
        }
        let id = PathComponent::id_of(&path[1])
            .ok_or_else(|| Error::invalid_argument(format!("invalid handle id '{}'", &path[1])))?;
        self.seek(id, non_negative(value, "position")?)
    }
}

fn position(handle: &FileHandle) -> Result<u64, Error> {
    Ok((&handle.file).stream_position()?)
}
