//! `MemFiles`: an in-memory byte-file store following the byte-stream
//! pattern
//! ([bytestream](https://github.com/StructFS/structfs/blob/main/docs/patterns/bytestream.md)).
//!
//! The reference target for the shim's fd layer, and a working example
//! of the pattern: files are byte values addressed by path, with ranged
//! reads at `{file}/at/{offset}/len/{n}`, `{file}/len`, appends at
//! `{file}/append`, positioned writes at `{file}/at/{offset}`, and the
//! store conventions (`Null` deletes, `Bytes` replaces). Reading a
//! directory prefix returns a map of child names to sizes.
//!
//! Every file is bounded by a size cap ([`DEFAULT_MAX_FILE_SIZE`] unless
//! set with [`MemFiles::with_max_file_size`]). A write that would grow a
//! file past the cap — including a positioned write at a huge offset —
//! fails with [`Error::ResourceLimit`] before anything is allocated, and
//! offset arithmetic is checked, never wrapping.

use std::collections::BTreeMap;

use structfs_core_store::{Error, Path, Reader, Record, Value, Writer};

/// What a path names within the store.
enum Resolved {
    /// `{file}` itself.
    Whole(Vec<String>),
    /// `{file}/len`.
    Len(Vec<String>),
    /// `{file}/at/{offset}/len/{n}` (read) or `{file}/at/{offset}` (write).
    At {
        file: Vec<String>,
        offset: u64,
        len: Option<u64>,
    },
    /// `{file}/append`.
    Append(Vec<String>),
}

fn components(path: &Path) -> Vec<String> {
    path.iter().map(str::to_string).collect()
}

/// Parse the operation suffix off a file path.
fn resolve(path: &Path) -> Resolved {
    let parts = components(path);
    let n = parts.len();
    if n >= 5 && parts[n - 4] == "at" && parts[n - 2] == "len" {
        if let (Ok(offset), Ok(len)) = (parts[n - 3].parse(), parts[n - 1].parse()) {
            return Resolved::At {
                file: parts[..n - 4].to_vec(),
                offset,
                len: Some(len),
            };
        }
    }
    if n >= 3 && parts[n - 2] == "at" {
        if let Ok(offset) = parts[n - 1].parse() {
            return Resolved::At {
                file: parts[..n - 2].to_vec(),
                offset,
                len: None,
            };
        }
    }
    if n >= 2 && parts[n - 1] == "len" {
        return Resolved::Len(parts[..n - 1].to_vec());
    }
    if n >= 2 && parts[n - 1] == "append" {
        return Resolved::Append(parts[..n - 1].to_vec());
    }
    Resolved::Whole(parts)
}

/// The default per-file size cap: 64 MiB. Shared by [`MemFiles`] and the
/// shim's fd layer ([`crate::WasiIso::with_max_file_size`]).
pub const DEFAULT_MAX_FILE_SIZE: u64 = 64 * 1024 * 1024;

/// An in-memory tree of byte files.
pub struct MemFiles {
    files: BTreeMap<Vec<String>, Vec<u8>>,
    max_file_size: u64,
}

impl Default for MemFiles {
    fn default() -> Self {
        Self {
            files: BTreeMap::new(),
            max_file_size: DEFAULT_MAX_FILE_SIZE,
        }
    }
}

/// Saturating `u64` → `usize` (only ever used to clamp read ranges).
fn clamp_usize(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

impl MemFiles {
    /// An empty tree with the default size cap ([`DEFAULT_MAX_FILE_SIZE`]).
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the per-file size cap in bytes. Writes that would grow a file
    /// past it fail with [`Error::ResourceLimit`].
    pub fn with_max_file_size(mut self, max_file_size: u64) -> Self {
        self.max_file_size = max_file_size;
        self
    }

    /// The per-file size cap in bytes.
    pub fn max_file_size(&self) -> u64 {
        self.max_file_size
    }

    /// Fail unless a file may reach `end` bytes (`None`: the size
    /// arithmetic overflowed).
    fn check_size(&self, op: &str, end: Option<u64>) -> Result<usize, Error> {
        match end {
            Some(end) if end <= self.max_file_size => usize::try_from(end).map_err(|_| {
                Error::resource_limit(format!("mem_files {op}: {end} bytes is not addressable"))
            }),
            Some(end) => Err(Error::resource_limit(format!(
                "mem_files {op}: {end} bytes exceeds the {} byte file cap",
                self.max_file_size
            ))),
            None => Err(Error::resource_limit(format!(
                "mem_files {op}: file size overflows"
            ))),
        }
    }

    /// Directly seed a file (tests, fixtures). Not subject to the cap.
    pub fn insert(&mut self, path: &Path, bytes: Vec<u8>) {
        self.files.insert(components(path), bytes);
    }

    /// Direct contents access (tests).
    pub fn get(&self, path: &Path) -> Option<&Vec<u8>> {
        self.files.get(&components(path))
    }

    fn dir_listing(&self, prefix: &[String]) -> Option<Value> {
        let mut children = BTreeMap::new();
        for (file, bytes) in &self.files {
            if file.len() > prefix.len() && file[..prefix.len()] == *prefix {
                let name = file[prefix.len()].clone();
                let value = if file.len() == prefix.len() + 1 {
                    Value::Integer(bytes.len() as i64)
                } else {
                    Value::from("dir")
                };
                children.entry(name).or_insert(value);
            }
        }
        if children.is_empty() {
            None
        } else {
            Some(Value::Map(children))
        }
    }
}

impl Reader for MemFiles {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        let value = match resolve(from) {
            Resolved::Whole(file) => match self.files.get(&file) {
                Some(bytes) => Some(Value::Bytes(bytes.clone())),
                None => self.dir_listing(&file),
            },
            Resolved::Len(file) => self
                .files
                .get(&file)
                .map(|bytes| Value::Integer(bytes.len() as i64)),
            Resolved::At {
                file,
                offset,
                len: Some(len),
            } => self.files.get(&file).map(|bytes| {
                // Stale offsets clamp (the pattern's rule).
                let start = clamp_usize(offset).min(bytes.len());
                let end = start.saturating_add(clamp_usize(len)).min(bytes.len());
                Value::Bytes(bytes[start..end].to_vec())
            }),
            // A ranged read needs a length; `at/{offset}` alone is a
            // write shape.
            Resolved::At { .. } | Resolved::Append(_) => None,
        };
        Ok(value.map(Record::parsed))
    }
}

impl Writer for MemFiles {
    fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
        let value = data.into_value(&structfs_core_store::NoCodec)?;
        let bytes = match &value {
            Value::Bytes(bytes) => Some(bytes.clone()),
            Value::Null => None,
            // Strings are accepted as UTF-8 bytes for convenience.
            Value::String(text) => Some(text.clone().into_bytes()),
            _ => {
                return Err(Error::store(
                    "mem_files",
                    "write",
                    "files accept Bytes, String, or Null",
                ))
            }
        };
        match resolve(to) {
            Resolved::Whole(file) => {
                match bytes {
                    Some(bytes) => {
                        self.check_size("write", u64::try_from(bytes.len()).ok())?;
                        self.files.insert(file, bytes);
                    }
                    // Null deletes (the store convention; O_TRUNC's shape).
                    None => {
                        self.files.remove(&file);
                    }
                }
                Ok(to.clone())
            }
            Resolved::Append(file) => {
                let bytes = bytes
                    .ok_or_else(|| Error::store("mem_files", "append", "append requires bytes"))?;
                let current = self.files.get(&file).map_or(0, Vec::len);
                self.check_size(
                    "append",
                    u64::try_from(current.saturating_add(bytes.len())).ok(),
                )?;
                self.files
                    .entry(file)
                    .or_default()
                    .extend_from_slice(&bytes);
                Ok(to.clone())
            }
            Resolved::At {
                file,
                offset,
                len: None,
            } => {
                let bytes = bytes.ok_or_else(|| {
                    Error::store("mem_files", "write_at", "positioned write requires bytes")
                })?;
                // Checked before touching the file: a huge offset is
                // refused, never zero-filled.
                let end = u64::try_from(bytes.len())
                    .ok()
                    .and_then(|len| offset.checked_add(len));
                let end = self.check_size("write_at", end)?;
                let start = end - bytes.len();
                let contents = self.files.entry(file).or_default();
                if contents.len() < end {
                    contents.resize(end, 0);
                }
                contents[start..end].copy_from_slice(&bytes);
                Ok(to.clone())
            }
            _ => Err(Error::permission_denied(format!(
                "not a writable file path: {to}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::path;

    #[test]
    fn ranged_reads_and_appends() {
        let mut files = MemFiles::new();
        files
            .write(&path!("log/append"), Record::parsed(Value::from("hello ")))
            .unwrap();
        files
            .write(&path!("log/append"), Record::parsed(Value::from("world")))
            .unwrap();

        let len = files.read(&path!("log/len")).unwrap().unwrap();
        assert_eq!(len.as_value(), Some(&Value::Integer(11)));

        let chunk = files.read(&path!("log/at/6/len/5")).unwrap().unwrap();
        assert_eq!(chunk.as_value(), Some(&Value::Bytes(b"world".to_vec())));

        // Stale offsets clamp to empty.
        let past = files.read(&path!("log/at/99/len/5")).unwrap().unwrap();
        assert_eq!(past.as_value(), Some(&Value::Bytes(vec![])));
    }

    #[test]
    fn positioned_writes_extend_and_overwrite() {
        let mut files = MemFiles::new();
        files
            .write(
                &path!("f/at/0"),
                Record::parsed(Value::Bytes(b"abcdef".to_vec())),
            )
            .unwrap();
        files
            .write(
                &path!("f/at/2"),
                Record::parsed(Value::Bytes(b"XY".to_vec())),
            )
            .unwrap();
        assert_eq!(files.get(&path!("f")).unwrap(), b"abXYef");

        // Writing past the end zero-fills the gap.
        files
            .write(
                &path!("g/at/3"),
                Record::parsed(Value::Bytes(b"Z".to_vec())),
            )
            .unwrap();
        assert_eq!(files.get(&path!("g")).unwrap(), &vec![0, 0, 0, b'Z']);
    }

    fn bytes(n: usize) -> Record {
        Record::parsed(Value::Bytes(vec![b'x'; n]))
    }

    fn assert_resource_limit(result: Result<Path, Error>) {
        match result {
            Err(Error::ResourceLimit { .. }) => {}
            other => panic!("expected a resource limit, got {other:?}"),
        }
    }

    #[test]
    fn huge_offset_write_is_refused_without_allocating() {
        let mut files = MemFiles::new();
        let near_max = path!("f/at").child(structfs_core_store::PathComponent::from(u64::MAX - 1));
        assert_resource_limit(files.write(&near_max, bytes(4)));
        // Nothing was created, let alone zero-filled.
        assert!(files.get(&path!("f")).is_none());
    }

    #[test]
    fn size_cap_bounds_every_write_shape() {
        let mut files = MemFiles::new().with_max_file_size(8);
        assert_eq!(files.max_file_size(), 8);

        // Exactly the cap succeeds; one byte more does not.
        files.write(&path!("f/at/4"), bytes(4)).unwrap();
        assert_eq!(files.get(&path!("f")).unwrap().len(), 8);
        assert_resource_limit(files.write(&path!("f/at/5"), bytes(4)));
        assert_resource_limit(files.write(&path!("f/append"), bytes(1)));
        assert_resource_limit(files.write(&path!("g"), bytes(9)));
        files.write(&path!("g"), bytes(8)).unwrap();
        // A refused write leaves the file untouched.
        assert_eq!(files.get(&path!("f")).unwrap().len(), 8);
    }

    #[test]
    fn huge_ranged_reads_clamp() {
        let mut files = MemFiles::new();
        files.insert(&path!("f"), b"abc".to_vec());
        let range = path!("f/at")
            .child(structfs_core_store::PathComponent::from(1u64))
            .join(&path!("len"))
            .child(structfs_core_store::PathComponent::from(u64::MAX));
        let chunk = files.read(&range).unwrap().unwrap();
        assert_eq!(chunk.as_value(), Some(&Value::Bytes(b"bc".to_vec())));
    }

    #[test]
    fn null_deletes_and_bytes_replace() {
        let mut files = MemFiles::new();
        files
            .write(
                &path!("doomed"),
                Record::parsed(Value::Bytes(b"x".to_vec())),
            )
            .unwrap();
        files
            .write(&path!("doomed"), Record::parsed(Value::Null))
            .unwrap();
        assert!(files.read(&path!("doomed")).unwrap().is_none());
        assert!(files.read(&path!("doomed/len")).unwrap().is_none());
    }

    #[test]
    fn directory_listing() {
        let mut files = MemFiles::new();
        files.insert(&path!("docs/a"), b"1".to_vec());
        files.insert(&path!("docs/sub/b"), b"22".to_vec());

        let listing = files.read(&path!("docs")).unwrap().unwrap();
        match listing.as_value().unwrap() {
            Value::Map(map) => {
                assert_eq!(map.get("a"), Some(&Value::Integer(1)));
                assert_eq!(map.get("sub"), Some(&Value::from("dir")));
            }
            other => panic!("expected listing, got {other:?}"),
        }
    }
}
