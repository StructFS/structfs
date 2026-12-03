//! A store over a socket: `fw --control PATH` serves its run's management
//! store (Isotope spec 16, *The Management Store*) on a Unix-domain socket,
//! and `fw ctl PATH read|write` is its client.
//!
//! The protocol is a store's two operations and nothing else, so it is no
//! management API (spec 08): one JSON request per line, one JSON reply per
//! line, in order, on each connection.
//!
//! ```text
//! {"op": "read", "path": "instances/outstanding/0/paused"}
//! {"op": "write", "path": "instances/outstanding/0/paused", "value": V}
//! → {"ok": V}            a read's value, or a write's answered path (a string)
//! → {"ok": null}         a read of an absent path
//! → {"error": {"kind": "conflict", "message": "…"}}
//! ```
//!
//! - **Values** (`V`) are StructFS Value JSON v1 documents, the
//!   `["structfs-value", 1, …]` envelope the file backings write: lossless
//!   (bytes, every integer and float), so a page or a checkpoint crosses
//!   unchanged. `{"ok": null}` is never a value: a Null value is its
//!   envelope, `["structfs-value", 1, ["null"]]`.
//! - **Errors** carry the kind a transcript records for them (`not_found`,
//!   `permission_denied`, `conflict`, `invalid_argument`, `overloaded`,
//!   `deadline_exceeded`, `resource_limit`, `cancelled`, `invalid_path`,
//!   `codec`, `other`; `featherweight_runtime::ErrorKind::label`) and the
//!   error's text after its kind. A malformed request is answered
//!   `invalid_argument` (`invalid_path` or `codec` when its path or value
//!   is what is malformed) and the connection goes on; a request line past
//!   [`MAX_LINE`] bytes is answered `resource_limit` and the connection is
//!   closed.
//! - **One operation at a time per connection.** A request is answered
//!   before the next line is read, so a parked read (`…/wait`) holds its
//!   connection; open another for anything meanwhile. Connections are
//!   served concurrently.
//!
//! The socket is created with mode 0600 (only its owner may connect) and
//! never over anything: a path that exists is refused
//! ([`ControlSocket::bind`]). Unix only: elsewhere `fw` refuses
//! `--control` and `fw ctl`. The encoding ([`Request`], [`encode_reply`],
//! [`parse_reply`]) is portable.
//!
//! [`serve`] takes any detached store, so nothing here is specific to the
//! management store; it lives in `featherweight` because `fw` is its only
//! user so far (a REPL mount of a socket store would be the second, and the
//! reason to move it beneath the substrate crates).

use structfs_core_store::{Codec, Error, Format, Path, Value};
use structfs_serde_store::ValueJsonCodec;

/// The longest request or reply line, in bytes (without its newline):
/// 64 MiB, room for a checkpoint value or many pages' worth of bytes.
pub const MAX_LINE: usize = 64 << 20;

/// One operation.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Read(Path),
    Write(Path, Value),
}

/// A refusal as the wire carries it: the error's kind label and its text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub kind: String,
    pub message: String,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.kind, self.message)
    }
}

/// `value` as a Value JSON v1 document, parsed into a JSON tree so it can
/// sit inside a request or reply.
pub fn value_to_wire(value: &Value) -> Result<serde_json::Value, Error> {
    let bytes = ValueJsonCodec.encode(value, &Format::VALUE_JSON)?;
    serde_json::from_slice(&bytes).map_err(|e| Error::encode(Format::VALUE_JSON, e.to_string()))
}

/// The value a Value JSON v1 document (as a JSON tree) holds.
pub fn value_from_wire(json: &serde_json::Value) -> Result<Value, Error> {
    let bytes =
        serde_json::to_vec(json).map_err(|e| Error::decode(Format::VALUE_JSON, e.to_string()))?;
    ValueJsonCodec.decode(&bytes.into(), &Format::VALUE_JSON)
}

/// Whether `json` is a Value JSON v1 envelope (an array whose first
/// element is `"structfs-value"`), as the file backings decide it.
pub fn is_envelope(json: &serde_json::Value) -> bool {
    json.as_array()
        .and_then(|items| items.first())
        .and_then(serde_json::Value::as_str)
        == Some("structfs-value")
}

impl Request {
    /// The request's line, without its newline.
    pub fn encode(&self) -> Result<String, Error> {
        let json = match self {
            Request::Read(path) => serde_json::json!({"op": "read", "path": path.to_string()}),
            Request::Write(path, value) => serde_json::json!({
                "op": "write",
                "path": path.to_string(),
                "value": value_to_wire(value)?,
            }),
        };
        Ok(json.to_string())
    }

    /// Parse a request line: `invalid_argument` (or `invalid_path`, or a
    /// codec error for the value) when it is not one.
    pub fn parse(line: &[u8]) -> Result<Request, Error> {
        let json: serde_json::Value = serde_json::from_slice(line)
            .map_err(|e| Error::invalid_argument(format!("not a JSON request: {e}")))?;
        let serde_json::Value::Object(fields) = json else {
            return Err(Error::invalid_argument(
                "a request is a JSON object: {\"op\", \"path\", \"value\"?}",
            ));
        };
        if let Some(other) = fields
            .keys()
            .find(|key| !matches!(key.as_str(), "op" | "path" | "value"))
        {
            return Err(Error::invalid_argument(format!(
                "a request has no field '{other}' (only op, path and value)"
            )));
        }
        let path = match fields.get("path") {
            Some(serde_json::Value::String(path)) => Path::parse(path)?,
            _ => return Err(Error::invalid_argument("a request's 'path' is a string")),
        };
        match (
            fields.get("op").and_then(|op| op.as_str()),
            fields.get("value"),
        ) {
            (Some("read"), None) => Ok(Request::Read(path)),
            (Some("read"), Some(_)) => Err(Error::invalid_argument("a read takes no 'value'")),
            (Some("write"), Some(value)) => Ok(Request::Write(path, value_from_wire(value)?)),
            (Some("write"), None) => Err(Error::invalid_argument(
                "a write's 'value' is a Value JSON v1 document",
            )),
            _ => Err(Error::invalid_argument(
                "a request's 'op' is \"read\" or \"write\"",
            )),
        }
    }
}

/// The reply line (without its newline) for an operation's outcome: a
/// read's value or absence, a write's answered path, or its error. A value
/// the encoding refuses is answered as that error.
pub fn encode_reply(outcome: Result<Option<Value>, Error>) -> String {
    let encoded = outcome.and_then(|found| found.as_ref().map(value_to_wire).transpose());
    match encoded {
        Ok(Some(value)) => serde_json::json!({ "ok": value }),
        Ok(None) => serde_json::json!({ "ok": null }),
        Err(error) => serde_json::json!({"error": {
            "kind": featherweight_runtime::ErrorKind::of(&error).label(),
            "message": message_of(&error),
        }}),
    }
    .to_string()
}

/// An error's text without the kind its `Display` leads with, which the
/// reply carries apart.
fn message_of(error: &Error) -> String {
    match error {
        Error::PermissionDenied { message }
        | Error::Conflict { message }
        | Error::InvalidArgument { message }
        | Error::Overloaded { message }
        | Error::DeadlineExceeded { message }
        | Error::ResourceLimit { message }
        | Error::Cancelled { message } => message.clone(),
        Error::NotFound { path } => format!("{path}"),
        other => other.to_string(),
    }
}

/// A reply line's outcome: the value (absent as `None`) or the refusal;
/// `Err` when the line is not a reply.
pub fn parse_reply(line: &[u8]) -> Result<Result<Option<Value>, Refusal>, String> {
    let json: serde_json::Value =
        serde_json::from_slice(line).map_err(|e| format!("not a JSON reply: {e}"))?;
    if let Some(ok) = json.get("ok") {
        if ok.is_null() {
            return Ok(Ok(None));
        }
        return value_from_wire(ok)
            .map(|value| Ok(Some(value)))
            .map_err(|e| format!("a reply's value: {e}"));
    }
    let error = json
        .get("error")
        .ok_or("a reply has neither ok nor error")?;
    let text = |field: &str| {
        error
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or(format!("a reply's error has no '{field}'"))
    };
    Ok(Err(Refusal {
        kind: text("kind")?,
        message: text("message")?,
    }))
}

#[cfg(unix)]
pub use unix::{call, serve, ControlSocket, SocketFile};

#[cfg(unix)]
mod unix {
    use super::{encode_reply, parse_reply, Refusal, Request, MAX_LINE};
    use std::io::{BufRead, Read, Write};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::{Path as FsPath, PathBuf};
    use structfs_core_store::{DetachedReader, DetachedWriter, Error, Record, Value};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};

    /// The socket file a [`ControlSocket`] created: removed only while it
    /// is still that file (so a path someone replaced is left alone).
    #[derive(Clone, Debug)]
    pub struct SocketFile {
        path: PathBuf,
        dev: u64,
        ino: u64,
    }

    impl SocketFile {
        /// Where it is.
        pub fn path(&self) -> &FsPath {
            &self.path
        }

        /// Remove it, if the path still names the file created.
        pub fn remove(&self) {
            if let Ok(found) = std::fs::symlink_metadata(&self.path) {
                if found.dev() == self.dev && found.ino() == self.ino {
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }
    }

    /// A listening control socket, bound but not yet served.
    pub struct ControlSocket {
        listener: std::os::unix::net::UnixListener,
        file: SocketFile,
    }

    impl ControlSocket {
        /// Create the socket at `path`, mode 0600: refused when anything
        /// is there already (a live run's socket, or a dead one's left
        /// behind), so no run takes over another's.
        pub fn bind(path: &FsPath) -> Result<ControlSocket, String> {
            if std::fs::symlink_metadata(path).is_ok() {
                return Err(format!(
                    "--control {}: the path exists (another fw's control socket, or one left \
                     by a run that died: remove it if so); it is never replaced",
                    path.display()
                ));
            }
            // Created owner-only: no other user can connect in the moment
            // before the mode is set (the umask is the process's; nothing
            // else creates files while `fw` starts).
            // SAFETY: umask only swaps the process's file-creation mask.
            let old = unsafe { libc::umask(0o177) };
            let bound = std::os::unix::net::UnixListener::bind(path);
            // SAFETY: as above, restoring the mask.
            unsafe { libc::umask(old) };
            let listener = bound.map_err(|e| format!("--control {}: {e}", path.display()))?;
            let made = (|| {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
                listener.set_nonblocking(true)?;
                std::fs::symlink_metadata(path)
            })();
            let found = match made {
                Ok(found) => found,
                Err(e) => {
                    let _ = std::fs::remove_file(path);
                    return Err(format!("--control {}: {e}", path.display()));
                }
            };
            Ok(ControlSocket {
                listener,
                file: SocketFile {
                    path: path.to_path_buf(),
                    dev: found.dev(),
                    ino: found.ino(),
                },
            })
        }

        /// The socket's file, to remove when the process ends.
        pub fn file(&self) -> SocketFile {
            self.file.clone()
        }
    }

    /// Serve `store` on `socket` until the process ends: every connection
    /// on a task of its own, its requests answered in order. Must be
    /// called within a Tokio runtime.
    pub async fn serve<S>(socket: ControlSocket, store: S)
    where
        S: DetachedReader + DetachedWriter + Clone + Send + 'static,
    {
        let listener = match tokio::net::UnixListener::from_std(socket.listener) {
            Ok(listener) => listener,
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "fw: --control {}: {e}",
                    socket.file.path.display()
                );
                return;
            }
        };
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    tokio::spawn(connection(stream, store.clone()));
                }
                // Out of descriptors, say: wait a moment rather than spin.
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(50)).await,
            }
        }
    }

    /// One connection: a request per line, each answered before the next
    /// is read, until the peer closes it.
    async fn connection<S>(stream: tokio::net::UnixStream, mut store: S)
    where
        S: DetachedReader + DetachedWriter + Send,
    {
        let (read, mut write) = stream.into_split();
        let mut lines = tokio::io::BufReader::new(read);
        let mut line = Vec::new();
        loop {
            line.clear();
            let limit = MAX_LINE as u64 + 1;
            match (&mut lines).take(limit).read_until(b'\n', &mut line).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let ended = line.last() == Some(&b'\n');
            if ended {
                line.pop();
            }
            let (reply, close) = if line.len() > MAX_LINE {
                let refused = Err(Error::resource_limit(format!(
                    "a request line is at most {MAX_LINE} bytes"
                )));
                (encode_reply(refused), true)
            } else {
                (encode_reply(perform(&mut store, &line).await), false)
            };
            let mut out = reply.into_bytes();
            out.push(b'\n');
            if write.write_all(&out).await.is_err() || close || !ended {
                return;
            }
        }
    }

    /// One request line's outcome.
    async fn perform<S>(store: &mut S, line: &[u8]) -> Result<Option<Value>, Error>
    where
        S: DetachedReader + DetachedWriter,
    {
        match Request::parse(line)? {
            Request::Read(path) => match store.read_detached(&path).await? {
                Some(record) => record
                    .into_value(&structfs_serde_store::MultiCodec::standard())
                    .map(Some),
                None => Ok(None),
            },
            Request::Write(path, value) => {
                let answered = store.write_detached(&path, Record::parsed(value)).await?;
                Ok(Some(Value::from(answered.to_string())))
            }
        }
    }

    /// Send `request` to the control socket at `socket` and wait for its
    /// reply: the value (absent as `None`) or the refusal; `Err` when the
    /// socket cannot be reached or answers something else.
    pub fn call(
        socket: &FsPath,
        request: &Request,
    ) -> Result<Result<Option<Value>, Refusal>, String> {
        let shown = |e: std::io::Error| format!("{}: {e}", socket.display());
        let mut stream = std::os::unix::net::UnixStream::connect(socket).map_err(shown)?;
        let mut line = request.encode().map_err(|e| e.to_string())?.into_bytes();
        line.push(b'\n');
        stream.write_all(&line).map_err(shown)?;
        let mut reply = Vec::new();
        std::io::BufReader::new(&stream)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut reply)
            .map_err(shown)?;
        if reply.pop() != Some(b'\n') {
            return Err(format!(
                "{}: the connection closed before a reply",
                socket.display()
            ));
        }
        parse_reply(&reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Requests and replies carry any value losslessly, absence apart from
    /// Null, and a refusal with its kind; malformed requests are refused
    /// `invalid_argument` (or by their path or value's own kind).
    #[test]
    fn the_protocol_round_trips() {
        let value = Value::Map(
            [
                ("bytes".to_string(), Value::Bytes(vec![0, 1, 255])),
                ("big".to_string(), Value::Unsigned(u64::MAX)),
                ("float".to_string(), Value::Float(0.1)),
                ("null".to_string(), Value::Null),
            ]
            .into_iter()
            .collect(),
        );
        let path = Path::parse("instances/outstanding/0/paused").unwrap();
        for request in [
            Request::Read(path.clone()),
            Request::Write(path.clone(), value.clone()),
            Request::Write(path.clone(), Value::Null),
        ] {
            let line = request.encode().unwrap();
            assert!(!line.contains('\n'));
            assert_eq!(Request::parse(line.as_bytes()).unwrap(), request);
        }
        for outcome in [Some(value), Some(Value::Null), None] {
            let line = encode_reply(Ok(outcome.clone()));
            assert_eq!(parse_reply(line.as_bytes()).unwrap(), Ok(outcome));
        }
        let refused = encode_reply(Err(Error::conflict("already passed")));
        assert_eq!(
            parse_reply(refused.as_bytes()).unwrap(),
            Err(Refusal {
                kind: "conflict".into(),
                message: "already passed".into(),
            })
        );
        let kind = |line: &str| match Request::parse(line.as_bytes()) {
            Err(e) => featherweight_runtime::ErrorKind::of(&e).label(),
            Ok(request) => panic!("{line} parsed as {request:?}"),
        };
        for line in [
            "nonsense",
            "[]",
            r#"{"op":"read"}"#,
            r#"{"op":"list","path":"a"}"#,
            r#"{"op":"read","path":"a","value":["structfs-value",1,["null"]]}"#,
            r#"{"op":"write","path":"a"}"#,
            r#"{"op":"read","path":"a","extra":1}"#,
        ] {
            assert_eq!(kind(line), "invalid_argument", "{line}");
        }
        assert_eq!(kind(r#"{"op":"read","path":"a//../b"}"#), "invalid_path");
        // A plain JSON value is no Value JSON v1 document.
        assert_eq!(
            kind(r#"{"op":"write","path":"a","value":{"at":5}}"#),
            "codec"
        );
        assert!(is_envelope(&value_to_wire(&Value::Null).unwrap()));
        assert!(!is_envelope(&serde_json::json!(["other", 1])));
    }
}
