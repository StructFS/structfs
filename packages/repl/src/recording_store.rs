//! A recording directory as one read-only tree.
//!
//! `fw run --record DIR` leaves a session log (`session.jsonl`) and one
//! transcript per block (`<scope>/<block>.transcript.jsonl`). Mounting
//! that directory (`write /ctx/mounts/rec {"type": "recording", "path":
//! "DIR"}`) serves the whole recording as a browsable tree:
//!
//! ```text
//! read /rec                          # what the recording holds
//! read /rec/session/len              # the timeline's length
//! read /rec/session/entries/from/0   # page the timeline
//! read /rec/demo/shell/entries/3     # one transcript line
//! ```
//!
//! A session entry's `entry` is the line index of its operation in its
//! block's transcript: `read /rec/<block>/entries/<entry>` is that
//! operation. A transcript's lines are its operations, its class
//! records (`{"op": "class", ...}`, the descriptors a recording pinned —
//! Isotope spec 12), and its repeat lines (`{"op": "repeat", "period": k,
//! "count": m}`: `m` operations, each identical to the one `k` before it —
//! a polling loop's idle rounds, in one line), so line indexes count all
//! three; every operation a repeat line stands for links that line.
//!
//! Directory and log names are map keys, so a name that is not a path
//! component — `fw-demo`, the scope `fw run` records the demo under — is
//! addressed by its [`PathComponent::encode`] spelling. `read /rec` lists
//! each name as it is on disk, linked (a `Reference`) to that spelling, so
//! following the listing always works.
//!
//! Every log speaks the append-log convention (`len`, `entries/{n}`,
//! `entries/from/{n}` with bounded `{items, next, done}` pages), so paging
//! works the same way everywhere. A log reads as the log store
//! serves it, with the links its root holds (`entries`) rebased onto the
//! log's path in the recording. Writes are denied: a recording is
//! evidence, and evidence stays evidence.

use collection_literals::btree;
use std::collections::BTreeMap;

use structfs_core_store::{
    path, Error, Path, PathComponent, Reader, Record, Reference, Value, Writer,
};
use structfs_json_store::{JsonlFileBacking, LogStore};

/// The path the recording's own documentation is served at.
const DOCS: &str = "docs";

/// One recording directory, each JSONL log mounted at its key path.
pub struct RecordingStore {
    /// Longest prefix first, so routing finds the most specific log.
    logs: Vec<(Path, LogStore<JsonlFileBacking>)>,
}

impl RecordingStore {
    /// Open every `*.jsonl` under `dir`: `session.jsonl` serves at
    /// `session`, `<scope>/<block>.transcript.jsonl` at
    /// `<scope>/<block>`, and any other `x.jsonl` at `x` — every name
    /// spelled by [`PathComponent::encode`].
    ///
    /// # Errors
    ///
    /// `InvalidArgument` when `dir` is not a directory, holds no logs, has a
    /// top-level log or directory named `docs` (where the recording's docs
    /// are served), has a name that is both a log and a directory
    /// (`x.jsonl` beside `x/`) or two logs (`x.jsonl` and
    /// `x.transcript.jsonl`), or cannot be listed. Symbolic links inside the
    /// directory are never followed (a recording holds none; following them
    /// could leave the directory or loop).
    pub fn open(dir: impl AsRef<std::path::Path>) -> Result<Self, Error> {
        let dir = dir.as_ref();
        if !dir.is_dir() {
            return Err(Error::invalid_argument(format!(
                "{} is not a recording directory",
                dir.display()
            )));
        }
        let mut files = Vec::new();
        collect_jsonl(dir, &path!(""), &mut files)?;
        if files.is_empty() {
            return Err(Error::invalid_argument(format!(
                "no .jsonl logs under {}",
                dir.display()
            )));
        }
        for (at, file) in &files {
            if &at[0] == DOCS {
                return Err(Error::invalid_argument(format!(
                    "{}: 'docs' is reserved for the recording's documentation",
                    file.display()
                )));
            }
            if let Some((other, _)) = files
                .iter()
                .find(|(other, _)| other.len() > at.len() && other.has_prefix(at))
            {
                return Err(Error::invalid_argument(format!(
                    "{} is both a log and a directory (it holds {other})",
                    file.display()
                )));
            }
            if let Some((_, twin)) = files
                .iter()
                .find(|(other, twin)| other == at && twin != file)
            {
                return Err(Error::invalid_argument(format!(
                    "{} and {} would both serve at '{at}'",
                    file.display(),
                    twin.display()
                )));
            }
        }
        let mut logs = Vec::with_capacity(files.len());
        for (at, file) in files {
            logs.push((at, LogStore::open(JsonlFileBacking::new(file))?));
        }
        logs.sort_by_key(|(prefix, _)| std::cmp::Reverse(prefix.len()));
        Ok(Self { logs })
    }

    /// The children directly under `from`, per the map convention — each
    /// name (decoded) linked to its spelled path — or `None` when nothing
    /// in the recording lives below it.
    fn listing(&self, from: &Path) -> Option<Value> {
        let mut children: BTreeMap<String, Value> = BTreeMap::new();
        for (prefix, _) in &self.logs {
            let Some(rel) = prefix.strip_prefix(from) else {
                continue;
            };
            if rel.is_empty() {
                continue;
            }
            let spelled = &rel[0];
            let name = PathComponent::key_of(spelled)?.into_owned();
            let at = from.join(&rel.slice(0, 1));
            let kind = if rel.len() == 1 {
                "log"
            } else {
                "recording-directory"
            };
            children.insert(name, Reference::with_type(at.to_string(), kind).to_value());
        }
        (!children.is_empty()).then_some(Value::Map(children))
    }

    fn docs() -> Value {
        Value::Map(btree! {
            "title".into() => Value::String("Recording".into()),
            "description".into() => Value::String(
                "A recorded run, read-only: the session timeline at 'session', \
                 each block's transcript at its assembly-scoped key (names that \
                 are not path components are spelled by PathComponent::encode). \
                 Read a log's len for its length; page it with entries/from/{n}. \
                 A transcript line {\"op\": \"repeat\", \"period\": k, \"count\": m} \
                 stands for m operations, each the one k before it; every one of \
                 them links that line."
                    .into(),
            ),
        })
    }
}

/// One log, as the log serves itself, with the links its root mints
/// rebased: a `LogStore`'s references are relative to the log, and here
/// the recording is the store that serves them, so `entries` becomes
/// `{prefix}/entries`.
fn read_log(
    log: &mut LogStore<JsonlFileBacking>,
    prefix: &Path,
    rel: &Path,
) -> Result<Option<Record>, Error> {
    let record = log.read(rel)?;
    if !rel.is_empty() {
        return Ok(record);
    }
    let Some(Value::Map(mut root)) = record
        .map(|record| record.into_value(&structfs_core_store::NoCodec))
        .transpose()?
    else {
        return Ok(None);
    };
    for value in root.values_mut() {
        if let Some(mut link) = Reference::from_value(value) {
            let target = Path::parse(&link.path)?;
            link.path = prefix.join(&target).to_string();
            *value = link.to_value();
        }
    }
    Ok(Some(Record::parsed(Value::Map(root))))
}

/// Collect every log under `dir` (at store path `at`), each directory and
/// file-stem name spelled by [`PathComponent::encode`]. Names that are not
/// UTF-8, and symbolic links, are skipped; a directory that cannot be listed
/// is `InvalidArgument`, naming it.
fn collect_jsonl(
    dir: &std::path::Path,
    at: &Path,
    into: &mut Vec<(Path, std::path::PathBuf)>,
) -> Result<(), Error> {
    let unreadable =
        |e: std::io::Error| Error::invalid_argument(format!("cannot list {}: {e}", dir.display()));
    for entry in std::fs::read_dir(dir).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        // `file_type` does not follow links: a link is neither a dir nor a
        // log here, so the walk cannot loop or leave the directory.
        let kind = entry.file_type().map_err(unreadable)?;
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            collect_jsonl(&path, &at.child(PathComponent::encode(name)), into)?;
            continue;
        }
        let Some(stem) = name
            .strip_suffix(".transcript.jsonl")
            .or_else(|| name.strip_suffix(".jsonl"))
        else {
            continue;
        };
        into.push((at.child(PathComponent::encode(stem)), path));
    }
    Ok(())
}

impl Reader for RecordingStore {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        if !from.is_empty() && &from[0] == DOCS {
            let within = from.slice(1, from.len());
            return Ok(Self::docs().get(&within).cloned().map(Record::parsed));
        }
        for (prefix, log) in &mut self.logs {
            if let Some(rel) = from.strip_prefix(prefix) {
                return read_log(log, prefix, &rel);
            }
        }
        Ok(self.listing(from).map(Record::parsed))
    }
}

impl Writer for RecordingStore {
    fn write(&mut self, to: &Path, _data: Record) -> Result<Path, Error> {
        Err(Error::permission_denied(format!(
            "a recording is read-only evidence; nothing at '{to}' takes writes"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use structfs_core_store::conformance::check_read_consistency;

    fn recording_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("session.jsonl"),
            "{\"seq\":0,\"block\":\"demo/shell\",\"op\":\"read\",\"path\":\"iso/random/uuid\",\"outcome\":\"found\",\"entry\":0}\n\
             {\"seq\":1,\"block\":\"demo/kv\",\"op\":\"write\",\"path\":\"greeting\",\"outcome\":\"wrote\",\"entry\":0}\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("demo")).unwrap();
        std::fs::write(
            dir.path().join("demo/shell.transcript.jsonl"),
            "{\"op\":\"read\",\"path\":\"iso/random/uuid\",\"answer\":{\"found\":{\"parsed\":\"u-1\"}}}\n",
        )
        .unwrap();
        dir
    }

    /// A recording as `fw run --record` lays out the demo: the scope
    /// `fw-demo` and a block `kv-store` are not path components.
    fn fw_demo_dir() -> tempfile::TempDir {
        let dir = recording_dir();
        std::fs::create_dir_all(dir.path().join("fw-demo")).unwrap();
        std::fs::write(
            dir.path().join("fw-demo/kv-store.transcript.jsonl"),
            "{\"op\":\"write\",\"path\":\"greeting\",\"answer\":\"wrote\"}\n\
             {\"op\":\"read\",\"path\":\"greeting\",\"answer\":{\"found\":{\"parsed\":\"hi\"}}}\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("fw-demo/shell.transcript.jsonl"), "").unwrap();
        dir
    }

    fn read(store: &mut RecordingStore, at: &Path) -> Option<Value> {
        store
            .read(at)
            .unwrap()
            .map(|r| r.into_value(&structfs_core_store::NoCodec).unwrap())
    }

    #[test]
    fn a_recording_serves_session_and_transcripts_as_one_tree() {
        let dir = recording_dir();
        let mut store = RecordingStore::open(dir.path()).unwrap();

        // The root links what the recording holds.
        let Some(Value::Map(map)) = read(&mut store, &path!("")) else {
            panic!("expected a listing");
        };
        assert_eq!(
            map.get("session"),
            Some(&Reference::with_type("session", "log").to_value())
        );
        assert_eq!(
            map.get("demo"),
            Some(&Reference::with_type("demo", "recording-directory").to_value())
        );

        // The session timeline pages with the cursor convention.
        let len = read(&mut store, &path!("session/len")).unwrap();
        assert!(
            matches!(len, Value::Integer(2) | Value::Unsigned(2)),
            "{len:?}"
        );
        let Some(Value::Map(envelope)) = read(&mut store, &path!("session/entries/from/1")) else {
            panic!("expected a tail envelope");
        };
        assert!(matches!(
            envelope.get("items"),
            Some(Value::Array(items)) if items.len() == 1
        ));
        // A log's root links its entries from where the recording serves
        // them.
        let Some(Value::Map(log)) = read(&mut store, &path!("demo/shell")) else {
            panic!("a log reads as a map");
        };
        assert_eq!(
            log.get("len").cloned(),
            read(&mut store, &path!("demo/shell/len"))
        );
        let link = Reference::from_value(&log["entries"]).expect("entries is a link");
        assert_eq!(link.path, "demo/shell/entries");

        // A block transcript serves at its assembly-scoped key, and an
        // entry's fields read beneath it.
        assert_eq!(
            read(&mut store, &path!("demo/shell/entries/0/path")),
            Some(Value::from("iso/random/uuid"))
        );
        // Entry `n` has one address.
        assert!(!matches!(
            store.read(&path!("demo/shell/entries/00")),
            Ok(Some(_))
        ));
        assert_eq!(read(&mut store, &path!("demo/shell/entries/9")), None);
        assert_eq!(read(&mut store, &path!("demo/shell/bogus")), None);

        // Nothing below an unknown path; the docs read back by field.
        assert!(read(&mut store, &path!("nowhere")).is_none());
        assert_eq!(
            read(&mut store, &path!("docs/title")),
            Some(Value::from("Recording"))
        );
    }

    #[test]
    fn names_that_are_not_components_mount_by_their_spelling() {
        let dir = fw_demo_dir();
        let mut store = RecordingStore::open(dir.path()).unwrap();
        let fw_demo = PathComponent::encode("fw-demo");
        let kv_store = PathComponent::encode("kv-store");

        // Listed by real name, linked to the spelling.
        let Some(Value::Map(root)) = read(&mut store, &path!("")) else {
            panic!("expected a listing");
        };
        assert_eq!(
            root.get("fw-demo"),
            Some(&Reference::with_type(fw_demo.as_str(), "recording-directory").to_value())
        );
        let scope = path!("").child(fw_demo.clone());
        let Some(Value::Map(blocks)) = read(&mut store, &scope) else {
            panic!("expected the scope's listing");
        };
        assert!(blocks.contains_key("kv-store") && blocks.contains_key("shell"));

        let entry = scope
            .child(kv_store)
            .join(&path!("entries/1/answer/found/parsed"));
        assert_eq!(read(&mut store, &entry), Some(Value::from("hi")));
    }

    #[test]
    fn every_listed_key_reads_back() {
        let dir = fw_demo_dir();
        let mut store = RecordingStore::open(dir.path()).unwrap();
        check_read_consistency(&mut store, &path!(""), 8);
        check_read_consistency(&mut store, &path!("docs"), 2);
    }

    /// A polling block's transcript: a session witness of an operation a
    /// repeat line stands for links the repeat line, which reads as itself.
    #[test]
    fn a_repeat_line_reads_where_its_operations_link() {
        let dir = tempfile::tempdir().unwrap();
        let drain = "{\"answer\":{\"found\":{\"parsed\":[]}},\"op\":\"read\",\
                     \"path\":\"iso/server/requests/pending\"}";
        std::fs::write(
            dir.path().join("poller.transcript.jsonl"),
            format!("{drain}\n{drain}\n{{\"count\":5,\"op\":\"repeat\",\"period\":1}}\n"),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("session.jsonl"),
            "{\"seq\":4,\"block\":\"poller\",\"op\":\"read\",\
             \"path\":\"iso/server/requests/pending\",\"outcome\":\"found\",\"entry\":2}\n",
        )
        .unwrap();
        let mut store = RecordingStore::open(dir.path()).unwrap();
        let Some(Value::Map(witness)) = read(&mut store, &path!("session/entries/0")) else {
            panic!("a session entry");
        };
        let entry = match witness.get("entry") {
            Some(Value::Integer(n)) => *n as u64,
            Some(Value::Unsigned(n)) => *n,
            other => panic!("{other:?}"),
        };
        let linked = Path::parse(&format!("poller/entries/{entry}")).unwrap();
        let Some(Value::Map(line)) = read(&mut store, &linked) else {
            panic!("the linked line");
        };
        assert_eq!(line.get("op"), Some(&Value::from("repeat")));
        assert!(matches!(
            line.get("count"),
            Some(Value::Integer(5) | Value::Unsigned(5))
        ));
        check_read_consistency(&mut store, &path!(""), 4);
    }

    #[test]
    fn a_recording_is_read_only_evidence() {
        let dir = recording_dir();
        let mut store = RecordingStore::open(dir.path()).unwrap();
        let denied = store
            .write(&path!("session/append"), Record::parsed(Value::Null))
            .unwrap_err();
        assert!(matches!(denied, Error::PermissionDenied { .. }));
    }

    #[test]
    fn unusable_directories_are_refused_loudly() {
        let dir = tempfile::tempdir().unwrap();
        let Err(missing) = RecordingStore::open(dir.path()).map(|_| ()) else {
            panic!("an empty directory must be refused");
        };
        assert!(missing.to_string().contains("no .jsonl logs"), "{missing}");
        assert!(matches!(missing, Error::InvalidArgument { .. }));

        let absent = RecordingStore::open(dir.path().join("absent")).map(|_| ());
        assert!(matches!(absent, Err(Error::InvalidArgument { .. })));

        // `docs` is where the recording's documentation lives.
        std::fs::write(dir.path().join("docs.jsonl"), "{}\n").unwrap();
        let docs = RecordingStore::open(dir.path()).map(|_| ());
        assert!(
            matches!(docs, Err(Error::InvalidArgument { .. })),
            "{docs:?}"
        );
        std::fs::remove_file(dir.path().join("docs.jsonl")).unwrap();

        // A name cannot be a log and a directory at once.
        std::fs::write(dir.path().join("x.jsonl"), "{}\n").unwrap();
        std::fs::create_dir_all(dir.path().join("x")).unwrap();
        std::fs::write(dir.path().join("x/y.jsonl"), "{}\n").unwrap();
        let both = RecordingStore::open(dir.path()).map(|_| ());
        assert!(
            matches!(both, Err(Error::InvalidArgument { .. })),
            "{both:?}"
        );
    }

    #[test]
    fn two_logs_with_one_name_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.jsonl"), "{\"from\":\"plain\"}\n").unwrap();
        std::fs::write(
            dir.path().join("a.transcript.jsonl"),
            "{\"from\":\"transcript\"}\n",
        )
        .unwrap();
        let Err(error) = RecordingStore::open(dir.path()).map(|_| ()) else {
            panic!("one log would shadow the other");
        };
        assert!(matches!(error, Error::InvalidArgument { .. }), "{error}");
        assert!(error.to_string().contains("both serve"), "{error}");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_not_followed() {
        let dir = recording_dir();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.jsonl"), "{\"x\":1}\n").unwrap();
        // A loop back to the recording, a link out of it, and a linked log.
        std::os::unix::fs::symlink(dir.path(), dir.path().join("loop")).unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("out")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.jsonl"),
            dir.path().join("linked.jsonl"),
        )
        .unwrap();
        let mut store = RecordingStore::open(dir.path()).unwrap();
        let Some(Value::Map(root)) = read(&mut store, &path!("")) else {
            panic!("expected a listing");
        };
        let names: Vec<&String> = root.keys().collect();
        assert_eq!(names, ["demo", "session"], "{names:?}");
    }

    #[cfg(unix)]
    #[test]
    fn an_unlistable_directory_is_an_argument_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = recording_dir();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = RecordingStore::open(dir.path()).map(|_| ());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Root may list anything; otherwise the failure names the directory.
        if let Err(error) = result {
            assert!(matches!(error, Error::InvalidArgument { .. }), "{error}");
            assert!(error.to_string().contains("locked"), "{error}");
        }
    }
}
