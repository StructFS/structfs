//! Checkpoints in a directory (Isotope spec 16, *Checkpoints are values*):
//! what `fw run --checkpoints DIR` exports when its run ends and `fw
//! restore DIR ID` imports in another process.
//!
//! ```text
//! DIR/checkpoints/<c>.json   a checkpoint value (StructFS Value JSON v1)
//! DIR/pages/sha256_<hex>     a memory page's 65536 bytes
//! DIR/blobs/sha256_<hex>     a definition's or an artifact's bytes
//! ```
//!
//! Everything goes through a management store's paths: the directory is
//! just their values on disk.

use std::path::Path as FsPath;

use featherweight_runtime::{AssemblyDef, ManagementStore};
use structfs_core_store::{
    Codec, DetachedReader, DetachedWriter, Format, Path, Record, Reference, Value,
};
use structfs_serde_store::MultiCodec;

fn store_path(text: &str) -> Result<Path, String> {
    Path::parse(text).map_err(|e| e.to_string())
}

async fn read(mgmt: &mut ManagementStore, at: &str) -> Result<Option<Value>, String> {
    mgmt.read_detached(&store_path(at)?)
        .await
        .map_err(|e| format!("read {at}: {e}"))?
        .map(|record| {
            record
                .into_value(&MultiCodec::standard())
                .map_err(|e| e.to_string())
        })
        .transpose()
}

async fn write(mgmt: &mut ManagementStore, at: &str, value: Value) -> Result<Path, String> {
    mgmt.write_detached(&store_path(at)?, Record::parsed(value))
        .await
        .map_err(|e| format!("write {at}: {e}"))
}

/// Every page and blob a checkpoint value names, by store path.
fn items(value: &Value, out: &mut Vec<String>) {
    if let Some(link) = Reference::from_value(value) {
        if (link.path.starts_with("pages/") || link.path.starts_with("blobs/"))
            && !out.contains(&link.path)
        {
            out.push(link.path);
        }
        return;
    }
    match value {
        Value::Map(map) => map.values().for_each(|v| items(v, out)),
        Value::Array(list) => list.iter().for_each(|v| items(v, out)),
        _ => {}
    }
}

fn encode(value: &Value) -> Result<Vec<u8>, String> {
    MultiCodec::standard()
        .encode(value, &Format::VALUE_JSON)
        .map(|bytes| bytes.to_vec())
        .map_err(|e| e.to_string())
}

fn decode(bytes: Vec<u8>) -> Result<Value, String> {
    MultiCodec::standard()
        .decode(&bytes.into(), &Format::VALUE_JSON)
        .map_err(|e| e.to_string())
}

/// Write every checkpoint `mgmt` holds, with the pages and blobs it
/// names, to `dir`; the ids written. Items already there are not written
/// again (their names are their hashes).
pub async fn export(mgmt: &mut ManagementStore, dir: &FsPath) -> Result<Vec<u64>, String> {
    let Some(Value::Map(listing)) = read(mgmt, "checkpoints").await? else {
        return Ok(Vec::new());
    };
    let mut written = Vec::new();
    for id in listing.keys() {
        let Some(value) = read(mgmt, &format!("checkpoints/{id}")).await? else {
            continue;
        };
        // A pending or failed entry is no checkpoint.
        if value.get(&structfs_core_store::path!("blocks")).is_none() {
            continue;
        }
        let mut named = Vec::new();
        items(&value, &mut named);
        for item in named {
            let file = dir.join(&item);
            if file.exists() {
                continue;
            }
            let Some(Value::Bytes(bytes)) = read(mgmt, &item).await? else {
                return Err(format!("{item} is missing from the store"));
            };
            std::fs::create_dir_all(file.parent().expect("an item has a collection"))
                .map_err(|e| e.to_string())?;
            std::fs::write(&file, bytes).map_err(|e| format!("{}: {e}", file.display()))?;
        }
        let file = dir.join("checkpoints").join(format!("{id}.json"));
        std::fs::create_dir_all(dir.join("checkpoints")).map_err(|e| e.to_string())?;
        std::fs::write(&file, encode(&value)?).map_err(|e| format!("{}: {e}", file.display()))?;
        written.push(id.parse().map_err(|_| format!("checkpoint id {id}"))?);
    }
    Ok(written)
}

/// Checkpoint `id`'s value in `dir`.
pub fn value(dir: &FsPath, id: u64) -> Result<Value, String> {
    let file = dir.join("checkpoints").join(format!("{id}.json"));
    decode(std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?)
}

/// The assembly definition checkpoint `id` in `dir` restores (its
/// definition blob).
pub fn definition(dir: &FsPath, id: u64) -> Result<AssemblyDef, String> {
    let value = value(dir, id)?;
    let link = value
        .get(&structfs_core_store::path!("definition"))
        .and_then(Reference::from_value)
        .ok_or("the checkpoint names no definition")?;
    let file = dir.join(&link.path);
    let bytes = std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
    let text = String::from_utf8(bytes).map_err(|e| e.to_string())?;
    AssemblyDef::from_str(&text).map_err(|e| e.to_string())
}

/// Import checkpoint `id` from `dir` into `mgmt`, with every page and
/// blob it names: its id there.
pub async fn import(mgmt: &mut ManagementStore, dir: &FsPath, id: u64) -> Result<u64, String> {
    let value = value(dir, id)?;
    let mut named = Vec::new();
    items(&value, &mut named);
    for item in named {
        let (collection, _) = item.split_once('/').expect("an item path");
        let file = dir.join(&item);
        let bytes = std::fs::read(&file).map_err(|e| format!("{}: {e}", file.display()))?;
        let stored = write(mgmt, collection, Value::Bytes(bytes)).await?;
        if stored.to_string() != item {
            return Err(format!("{} does not hold {item}", file.display()));
        }
    }
    let minted = write(mgmt, "checkpoints", value).await?;
    let parts: Vec<&str> = minted.iter().collect();
    match parts.as_slice() {
        ["checkpoints", id] => id.parse().map_err(|_| format!("checkpoint id {id}")),
        _ => Err(format!("an import answered {minted}")),
    }
}
