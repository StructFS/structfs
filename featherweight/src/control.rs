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
//!   error's text after its kind (all of it for `codec` and `other`
//!   errors, whose text names their own source). A malformed request is answered
//!   `invalid_argument` (`invalid_path` or `codec` when its path or value
//!   is what is malformed) and the connection goes on; a request line past
//!   [`MAX_LINE`] bytes is answered `resource_limit` and the connection is
//!   closed. A reply that would be past it is answered `resource_limit`
//!   instead.
//! - **Every request ends with its newline.** A line the client closed
//!   the connection without ending (a client killed mid-write) is answered
//!   `invalid_argument` and never performed, even when it parses.
//! - **One operation at a time per connection.** A request is answered
//!   before the next line is read, so a parked read (`…/wait`) holds its
//!   connection; open another for anything meanwhile. Connections are
//!   served concurrently.
//! - **A half-closed connection is answered.** A client may shut down its
//!   writing after its last request (`shutdown(SHUT_WR)`, as `socat` and
//!   `nc -N` do): each request it sent is answered, and the connection
//!   closes after the last reply.
//! - **A hung-up connection abandons its operation.** A client that closes
//!   its connection fully while its operation is in flight (it gave up on
//!   a parked read, a hold or a capture not yet established) drops it: the
//!   read stops waiting, the hold or capture is let go, and nothing is
//!   answered. The hang-up is seen at once, or within a second once the
//!   client has half-closed or sent its next request. An outcome ready
//!   when the hang-up is seen is still answered (into the void).
//!
//! The socket is created with mode 0600 (only its owner may connect) and
//! never over anything: a path that exists is refused
//! ([`ControlSocket::bind`]). It is bound in a private (0700) staging
//! directory beside PATH (`.fw0` to `.fw99`, the next free one; an empty
//! 0700 one of this user's, which a killed `fw` left, is cleared and
//! reused), set to
//! 0600 there, and hard-linked to PATH, which fails rather than replace a
//! file. So no other user can connect before its mode is set, the
//! process's umask is never changed (binding PATH directly would need it
//! narrowed, for every thread, to close that window), and the socket's
//! identity (device and inode) is known before PATH names it, so removing
//! it never removes a file that replaced it. The cost is length: a socket
//! address holds a short path ([`sun_path_limit`]: 103 bytes on macOS,
//! 107 on Linux), and the staged path is at most 8 bytes longer than
//! PATH's directory. A PATH too long for an address is refused up front,
//! and so, naming the staged path, is one whose directory is too deep to
//! stage in. Unix only: elsewhere `fw` refuses `--control` and `fw ctl`.
//! The encoding ([`Request`], [`encode_reply`], [`parse_reply`]) is
//! portable.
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

/// `reply`, or, when it is longer than `max` bytes (a line the client
/// would not read), the `resource_limit` refusal that says so.
pub fn bounded_reply(reply: String, max: usize) -> String {
    if reply.len() <= max {
        return reply;
    }
    encode_reply(Err(Error::resource_limit(format!(
        "the reply is {} bytes, past the {max}-byte line limit: read a smaller part",
        reply.len()
    ))))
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
pub use unix::{call, serve, sun_path_limit, ControlSocket, SocketFile};

#[cfg(unix)]
mod unix {
    use super::{bounded_reply, encode_reply, parse_reply, Refusal, Request, MAX_LINE};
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
            // A client connects through PATH, so PATH must fit a socket
            // address; refused here, before anything exists, rather than
            // served where nobody can reach it.
            let limit = sun_path_limit();
            let length = path.as_os_str().len();
            if length > limit {
                return Err(format!(
                    "--control {}: the path is {length} bytes, and a Unix-domain socket's path \
                     holds at most {limit} here: use a shorter one",
                    path.display()
                ));
            }
            let shown = |e: std::io::Error| format!("--control {}: {e}", path.display());
            // Made owner-only where nobody else can reach it — a private
            // directory (0700) beside PATH — then given its name with a
            // hard link, which never replaces a file: no other user can
            // connect before the mode is set, and the process's umask is
            // left alone (other threads keep creating files under it).
            let parent = match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => FsPath::new("."),
            };
            let mut attempts = 0;
            let made = loop {
                let private = stage_dir(parent).map_err(|(at, e)| {
                    format!(
                        "--control {}: cannot make the staging directory {}: {e}",
                        path.display(),
                        at.display()
                    )
                })?;
                let staged = private.join("s");
                let staged_length = staged.as_os_str().len();
                if staged_length > limit {
                    let _ = std::fs::remove_dir(&private);
                    return Err(format!(
                        "--control {}: its directory is too deep to stage the socket in \
                         ({} needs {staged_length} bytes, and a socket's path holds at most \
                         {limit} here): use a shorter directory",
                        path.display(),
                        staged.display()
                    ));
                }
                let made = (|| -> std::io::Result<_> {
                    let listener = std::os::unix::net::UnixListener::bind(&staged)?;
                    std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))?;
                    listener.set_nonblocking(true)?;
                    // Its identity, known to be this socket's: removal
                    // checks it, so a file that replaced PATH is never
                    // removed.
                    let found = std::fs::symlink_metadata(&staged)?;
                    std::fs::hard_link(&staged, path)?;
                    Ok((listener, found))
                })();
                let _ = std::fs::remove_file(&staged);
                let _ = std::fs::remove_dir(&private);
                // Another `fw` of this user took the empty directory for a
                // leftover in the moment before the bind (`NotFound`), or
                // staged in it after (`AddrInUse`): stage afresh.
                match &made {
                    Err(e)
                        if attempts < 3
                            && matches!(
                                e.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::AddrInUse
                            ) =>
                    {
                        attempts += 1;
                    }
                    _ => break made,
                }
            };
            let (listener, found) = made.map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => format!(
                    "--control {}: the path exists; it is never replaced",
                    path.display()
                ),
                _ => shown(e),
            })?;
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

    /// The longest path a Unix-domain socket address holds on this
    /// platform, in bytes: `sun_path`'s capacity less its terminating NUL
    /// (103 on macOS, 107 on Linux).
    pub fn sun_path_limit() -> usize {
        // SAFETY: `sockaddr_un` is plain data; all zeroes is a valid value.
        let address: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        std::mem::size_of_val(&address.sun_path) - 1
    }

    /// Make a fresh private (0700) staging directory in `parent`, named as
    /// short as can be (`.fw0` to `.fw99`: the staged socket's path is at
    /// most 8 bytes longer than `parent`'s), taking the next name when one
    /// exists (another `fw` staging there, or one a killed `fw` left). The
    /// path tried and the error when none can be made.
    ///
    /// Each call tries all 100 names once, in turn from where the process's
    /// last call started: the shared counter only picks the start, so calls
    /// on other threads cannot make this one skip a free name.
    fn stage_dir(parent: &FsPath) -> Result<PathBuf, (PathBuf, std::io::Error)> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        stage_dir_from(
            parent,
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// [`stage_dir`], trying the names in turn from `.fw{start % 100}`.
    pub(super) fn stage_dir_from(
        parent: &FsPath,
        start: u64,
    ) -> Result<PathBuf, (PathBuf, std::io::Error)> {
        let mut tried = 0;
        loop {
            let n = (start + tried) % 100;
            let private = parent.join(format!(".fw{n}"));
            let made =
                std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
                    .create(&private);
            match made {
                Ok(()) => return Ok(private),
                // The last of the 100 names taken: refused, naming it.
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tried + 1 < 100 => {
                    // One a killed `fw` of this user left (empty, 0700) is
                    // cleared, so leftovers never pile up; then this name
                    // is tried again. Anything else there is passed over.
                    if !(leftover(&private) && std::fs::remove_dir(&private).is_ok()) {
                        tried += 1;
                    }
                }
                Err(e) => return Err((private, e)),
            }
        }
    }

    /// Whether `dir` looks like a staging directory a killed `fw` left: a
    /// real directory (not a symlink), owned by this user, mode 0700, and
    /// empty. (One another `fw` is staging in right now holds its socket,
    /// so it is not empty.)
    fn leftover(dir: &FsPath) -> bool {
        let Ok(found) = std::fs::symlink_metadata(dir) else {
            return false;
        };
        // SAFETY: getuid takes nothing and cannot fail.
        let uid = unsafe { libc::getuid() };
        found.is_dir()
            && found.uid() == uid
            && found.permissions().mode() & 0o777 == 0o700
            && std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none())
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
    /// is read, until the peer closes it. A line the peer closed without
    /// ending is refused, not performed; a peer that closes while its
    /// operation is in flight abandons it.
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
            } else if !ended {
                // A client killed mid-write leaves a line unended: never
                // acted on, even when what arrived parses.
                let refused = Err(Error::invalid_argument(
                    "the connection closed before the request's newline, so it was not performed",
                ));
                (encode_reply(refused), true)
            } else {
                match unless_closed(&mut lines, perform(&mut store, &line)).await {
                    Some(outcome) => (bounded_reply(encode_reply(outcome), MAX_LINE), false),
                    // Nobody is left to answer.
                    None => return,
                }
            };
            let mut out = reply.into_bytes();
            out.push(b'\n');
            if write.write_all(&out).await.is_err() || close {
                return;
            }
        }
    }

    /// How often a connection whose peer has only stopped writing (or has
    /// sent its next request) is checked for a full hang-up while its
    /// operation is in flight.
    const HANGUP_TICK: std::time::Duration = std::time::Duration::from_secs(1);

    /// `operation`'s outcome, or `None` once the peer has hung up — closed
    /// both directions, so no reply could reach it (`operation` is then
    /// dropped, abandoning it: a parked read stops waiting, a hold or
    /// capture not yet established is let go). A peer that only shut down
    /// its writing (`shutdown(SHUT_WR)`, as `socat` and `nc -N` do after a
    /// request) is answered as any other. An outcome ready together with a
    /// hang-up wins. A hang-up is seen at once when the peer's end reads
    /// EOF; after a half-close or a pipelined request, within
    /// [`HANGUP_TICK`]. Bytes the peer sends meanwhile stay buffered for
    /// the next read.
    async fn unless_closed<T>(
        peer: &mut tokio::io::BufReader<tokio::net::unix::OwnedReadHalf>,
        operation: impl std::future::Future<Output = T>,
    ) -> Option<T> {
        use std::os::fd::AsRawFd;
        let fd = peer.get_ref().as_ref().as_raw_fd();
        tokio::pin!(operation);
        // First a read readiness (EOF or data) for a prompt notice; then
        // a slow tick, since a half-closed peer stays read-ready.
        let mut first = true;
        let mut tick = tokio::time::interval(HANGUP_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                outcome = &mut operation => return Some(outcome),
                _ = async { let _ = peer.fill_buf().await; }, if first => {
                    first = false;
                    if hung_up(fd) {
                        return None;
                    }
                }
                _ = tick.tick(), if !first => {
                    if hung_up(fd) {
                        return None;
                    }
                }
            }
        }
    }

    /// Whether the peer of the connected socket `fd` has closed both
    /// directions: `poll` reports `POLLHUP` (or an error) for a Unix-domain
    /// socket then, and not for a peer that only shut down its writing.
    fn hung_up(fd: std::os::fd::RawFd) -> bool {
        let mut polled = libc::pollfd {
            fd,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one valid pollfd, a zero timeout; `fd` is the open socket
        // the caller holds.
        let ready = unsafe { libc::poll(&mut polled, 1, 0) };
        ready > 0 && polled.revents & (libc::POLLHUP | libc::POLLERR) != 0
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
    /// reply, at most `timeout` (`None`: as long as it takes): the value
    /// (absent as `None`) or the refusal; `Err` when the socket cannot be
    /// reached, does not answer in time, or answers something else.
    /// Giving up closes the connection, which abandons the operation.
    pub fn call(
        socket: &FsPath,
        request: &Request,
        timeout: Option<std::time::Duration>,
    ) -> Result<Result<Option<Value>, Refusal>, String> {
        let shown = |e: std::io::Error| match e.kind() {
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => format!(
                "{}: no reply within {} s",
                socket.display(),
                timeout.unwrap_or_default().as_secs_f64()
            ),
            _ => format!("{}: {e}", socket.display()),
        };
        let mut stream = std::os::unix::net::UnixStream::connect(socket).map_err(shown)?;
        stream.set_read_timeout(timeout).map_err(shown)?;
        stream.set_write_timeout(timeout).map_err(shown)?;
        let mut line = request.encode().map_err(|e| e.to_string())?.into_bytes();
        line.push(b'\n');
        stream.write_all(&line).map_err(shown)?;
        let mut reply = Vec::new();
        std::io::BufReader::new(&stream)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut reply)
            .map_err(shown)?;
        if reply.pop() != Some(b'\n') {
            return Err(if reply.len() > MAX_LINE {
                format!(
                    "{}: the reply is longer than a line may be ({MAX_LINE} bytes)",
                    socket.display()
                )
            } else {
                format!("{}: the connection closed before a reply", socket.display())
            });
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

    /// A reply longer than a line may be is answered `resource_limit`,
    /// itself within the limit; one within it is sent as it is.
    #[test]
    fn a_reply_past_the_line_limit_is_refused() {
        let reply = encode_reply(Ok(Some(Value::from("x".repeat(200)))));
        assert_eq!(bounded_reply(reply.clone(), reply.len()), reply);
        let refused = bounded_reply(reply.clone(), 150);
        assert!(refused.len() <= 150 + 100, "{refused}");
        match parse_reply(refused.as_bytes()).unwrap() {
            Err(refusal) => assert_eq!(refusal.kind, "resource_limit", "{refusal}"),
            Ok(other) => panic!("{other:?}"),
        }
    }
}

/// The server over a real socket.
#[cfg(all(test, unix))]
mod socket_tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use structfs_core_store::{DetachedFuture, DetachedReader, DetachedWriter, Record};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    /// A store whose reads park forever, saying when one began and when
    /// its future was dropped; it counts every operation.
    #[derive(Clone, Default)]
    struct Parked {
        began: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
        operations: Arc<AtomicUsize>,
    }

    struct Dropped(Arc<AtomicBool>);

    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    impl DetachedReader for Parked {
        fn read_detached(&mut self, _: &Path) -> DetachedFuture<Option<Record>> {
            self.operations.fetch_add(1, Ordering::SeqCst);
            self.began.store(true, Ordering::SeqCst);
            let dropped = Dropped(self.dropped.clone());
            Box::pin(async move {
                let _dropped = dropped;
                std::future::pending().await
            })
        }
    }

    impl DetachedWriter for Parked {
        fn write_detached(&mut self, to: &Path, _: Record) -> DetachedFuture<Path> {
            self.operations.fetch_add(1, Ordering::SeqCst);
            let to = to.clone();
            Box::pin(async move { Ok(to) })
        }
    }

    /// `store` served on a socket in a fresh directory: its path.
    fn served(store: Parked) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s");
        let socket = ControlSocket::bind(&path).unwrap();
        tokio::spawn(serve(socket, store));
        (dir, path)
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// A client that closes its connection while its read is parked
    /// abandons it: the read's future is dropped.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_closed_connection_abandons_its_parked_operation() {
        let store = Parked::default();
        let (_dir, path) = served(store.clone());
        let mut client = tokio::net::UnixStream::connect(&path).await.unwrap();
        let line = Request::Read(Path::parse("x/wait").unwrap())
            .encode()
            .unwrap();
        client
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        until("the read began", || store.began.load(Ordering::SeqCst)).await;
        assert!(!store.dropped.load(Ordering::SeqCst));
        drop(client);
        until("the read was abandoned", || {
            store.dropped.load(Ordering::SeqCst)
        })
        .await;
    }

    /// A client that shuts down its writing after a newline-ended request
    /// (as `socat` and `nc -N` do) still gets its reply, every time: a
    /// ready outcome is never lost to the read EOF a half-close makes.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_half_closed_client_gets_its_reply() {
        let store = Parked::default();
        let (_dir, path) = served(store.clone());
        let line = Request::Write(Path::parse("x").unwrap(), Value::from(1))
            .encode()
            .unwrap();
        for attempt in 0..200 {
            let client = tokio::net::UnixStream::connect(&path).await.unwrap();
            let (read, mut write) = client.into_split();
            write
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
            write.shutdown().await.unwrap();
            let mut reply = Vec::new();
            tokio::io::BufReader::new(read)
                .read_until(b'\n', &mut reply)
                .await
                .unwrap();
            assert!(!reply.is_empty(), "attempt {attempt}: no reply");
            assert_eq!(
                parse_reply(reply.trim_ascii_end()).unwrap(),
                Ok(Some(Value::from("x"))),
                "attempt {attempt}"
            );
        }
    }

    /// A half-closed client's parked read goes on (it is still to be
    /// answered); once the client hangs up fully, it is abandoned.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_half_closed_client_is_waited_for_until_it_hangs_up() {
        let store = Parked::default();
        let (_dir, path) = served(store.clone());
        let client = tokio::net::UnixStream::connect(&path).await.unwrap();
        let (read, mut write) = client.into_split();
        let line = Request::Read(Path::parse("x/wait").unwrap())
            .encode()
            .unwrap();
        write
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        write.shutdown().await.unwrap();
        until("the read began", || store.began.load(Ordering::SeqCst)).await;
        tokio::time::sleep(HALF_CLOSED_GRACE).await;
        assert!(
            !store.dropped.load(Ordering::SeqCst),
            "a half-close abandoned the read"
        );
        drop((read, write));
        until("the read was abandoned", || {
            store.dropped.load(Ordering::SeqCst)
        })
        .await;
    }

    /// Longer than the hang-up tick, so a half-close taken for a hang-up
    /// would have been seen.
    const HALF_CLOSED_GRACE: Duration = Duration::from_millis(1500);

    /// A PATH too long for a socket address is refused before anything is
    /// made, naming the limit; one that fits in a directory too deep to
    /// stage the socket in is refused naming the staged path.
    #[test]
    fn a_path_past_the_socket_address_limit_is_refused() {
        let limit = sun_path_limit();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().as_os_str().len();
        if base + 8 >= limit {
            // A temporary directory this deep leaves no room to build the
            // cases (nothing to check here).
            return;
        }
        // `<dir>/<pad>/` long enough that `<pad>/s` fits and `.fwN/s` not.
        let pad = "p".repeat(limit - base - 3);
        let deep = dir.path().join(&pad);
        std::fs::create_dir(&deep).unwrap();
        let fits = deep.join("s");
        assert!(fits.as_os_str().len() <= limit);
        let refused = ControlSocket::bind(&fits).err().unwrap();
        assert!(
            refused.contains("too deep to stage") && refused.contains(".fw"),
            "{refused}"
        );
        let long = deep.join("socket-name-past-it");
        let refused = ControlSocket::bind(&long).err().unwrap();
        assert!(
            refused.contains(&format!("holds at most {limit}")),
            "{refused}"
        );
        // Nothing was left behind.
        assert_eq!(std::fs::read_dir(&deep).unwrap().count(), 0);
    }

    /// Take staging name `.fw{n}` in `dir` as another `fw` staging there
    /// does: a directory with something in it, so it is never taken for a
    /// leftover, whatever the umask makes its mode.
    fn occupy(dir: &std::path::Path, n: u32) {
        let taken = dir.join(format!(".fw{n}"));
        std::fs::create_dir(&taken).unwrap();
        std::fs::write(taken.join("socket"), b"").unwrap();
    }

    /// Staging directories in use are passed over.
    #[test]
    fn a_stale_staging_directory_is_passed_over() {
        let dir = tempfile::tempdir().unwrap();
        for n in (0..100).filter(|n| *n != 57) {
            occupy(dir.path(), n);
        }
        let socket = ControlSocket::bind(&dir.path().join("s")).unwrap();
        assert!(dir.path().join("s").exists());
        drop(socket);
        // All taken: refused, naming one.
        occupy(dir.path(), 57);
        let refused = ControlSocket::bind(&dir.path().join("t")).err().unwrap();
        assert!(
            refused.contains("staging directory") && refused.contains(".fw"),
            "{refused}"
        );
    }

    /// Wherever a call starts, it tries every name once: the one free name
    /// is found from each start. (This checks the helper each call now
    /// goes through; it does not reproduce the cross-thread skip the shared
    /// counter used to cause.)
    #[test]
    fn every_start_tries_every_staging_name() {
        let dir = tempfile::tempdir().unwrap();
        for n in (0..100).filter(|n| *n != 57) {
            occupy(dir.path(), n);
        }
        for start in 0..200 {
            let made = super::unix::stage_dir_from(dir.path(), start).unwrap();
            assert_eq!(made, dir.path().join(".fw57"), "from {start}");
            std::fs::remove_dir(&made).unwrap();
        }
    }

    /// Empty 0700 staging directories of this user (what a killed `fw`
    /// leaves) are cleared and their names reused, so leftovers never
    /// pile up; a non-empty one is left alone.
    #[test]
    fn leftover_staging_directories_are_cleared() {
        use std::os::unix::fs::DirBuilderExt;
        let dir = tempfile::tempdir().unwrap();
        for n in 0..100 {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(dir.path().join(format!(".fw{n}")))
                .unwrap();
        }
        std::fs::write(dir.path().join(".fw3/kept"), b"").unwrap();
        let socket = ControlSocket::bind(&dir.path().join("s")).unwrap();
        drop(socket);
        let left: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".fw"))
            .collect();
        assert!(left.len() < 100, "nothing was cleared: {left:?}");
        assert!(dir.path().join(".fw3/kept").exists());
    }

    /// A request the client closed the connection without ending is
    /// refused `invalid_argument`, and never performed.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unended_request_is_not_performed() {
        let store = Parked::default();
        let (_dir, path) = served(store.clone());
        let client = tokio::net::UnixStream::connect(&path).await.unwrap();
        let (read, mut write) = client.into_split();
        let line = Request::Write(Path::parse("x").unwrap(), Value::from(1))
            .encode()
            .unwrap();
        write.write_all(line.as_bytes()).await.unwrap();
        write.shutdown().await.unwrap();
        let mut reply = Vec::new();
        tokio::io::BufReader::new(read)
            .read_until(b'\n', &mut reply)
            .await
            .unwrap();
        match parse_reply(reply.trim_ascii_end()).unwrap() {
            Err(refusal) => assert_eq!(refusal.kind, "invalid_argument", "{refusal}"),
            Ok(other) => panic!("performed: {other:?}"),
        }
        assert_eq!(store.operations.load(Ordering::SeqCst), 0);
    }

    /// `call` gives up on a server that never answers, after its timeout.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_gives_up_after_its_timeout() {
        let store = Parked::default();
        let (_dir, path) = served(store.clone());
        let started = Instant::now();
        let request = Request::Read(Path::parse("x/wait").unwrap());
        let answer = tokio::task::spawn_blocking(move || {
            call(&path, &request, Some(Duration::from_millis(300)))
        })
        .await
        .unwrap();
        let error = answer.unwrap_err();
        assert!(error.contains("no reply within"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
        until("the abandoned read was dropped", || {
            store.dropped.load(Ordering::SeqCst)
        })
        .await;
    }
}
