# Bounded consuming streams

A consuming stream is a byte transport whose reads take bytes away: there is
no offset, and consumed bytes are reclaimed. It is the convention for
connections, pipes and consoles. A seekable resource — a file, or a history
readers re-read by offset — uses the ranged `at/{offset}/len/{n}` convention
instead ([bytestream.md](bytestream.md), which compares the two).

`structfs_service::handles::DuplexStream::pair(capacity_per_direction)` creates two
endpoints with independent receive and transmit buffers. This is a transport
primitive; it opens no sockets and grants no network authority.

`pair` returns two owned endpoints; wrap one in `Arc` to share it. Dropping the
last owner closes it, clears both queues, and wakes both ends. Explicit `close()`
has the same effect. `shutdown_write()`
only closes transmit: the peer drains queued bytes and then receives EOF, while
reverse traffic remains possible.

Reads require a positive maximum (zero is `InvalidArgument`). They park until
data, EOF or close. An empty
successful read means EOF. Writes transfer one whole chunk atomically, park when
there is insufficient room, and reject a chunk larger than capacity. Cancellation
of a pending operation transfers nothing. A successful operation is not undone by
later cancellation. Queue capacity bounds retained data, not buffers owned by
callers waiting to write; hosts must also bound concurrent operations and handles.

`finish()` is the graceful close a socket `close` wants: transmit ends as with
`shutdown_write()` (the peer still drains what was queued, then reads EOF),
receive is torn down, and dropping the finished endpoint no longer discards the
peer's unread bytes.

`try_read(max)` and `try_write(bytes)` never park: `try_read` answers `None`
when nothing has arrived yet (and empty bytes exactly at EOF); `try_write`
moves the whole chunk or, when it exceeds the room available now, nothing
(`Overloaded`). `observe` registers a `StreamObserver` (a `Gate` is one) told of
every change, so a provider can track many streams' readiness without a waiter
per stream.

Readiness is advisory and reports readable/writable bytes (`readable_bytes`,
`writable_bytes`: what a read returns and a write accepts now), EOF,
write-closed, closed and reset flags (the `closed` key was named `released`
before 0.5; `reset` means this end's receive was torn down and its queued bytes
discarded, which a peer's `finish()` does not do). A readiness wait takes read/write interests and a cancellation
token. Use `select!` to multiplex it with control events, and prefer cancellation
when multiple branches are ready. There is no thread per connection.

## Paths

The endpoint's `store()` provides a `DetachedStore` for an explicitly granted
mount or handle — the parking form, Isotope's `structfs.binary_stream`
(spec 14):

| Operation | Path | Value/result |
| --- | --- | --- |
| read | `rx/{max}` | Bytes; empty at EOF; parks until data (`max` a canonical decimal) |
| write | `tx` | Bytes, atomic chunk; parks for room |
| read | `ready/read`, `ready/write`, `ready/both` | Parked readiness map |
| read | root | The readiness snapshot, without parking |
| write | `shutdown` | Null: half-close transmit |
| write | root | Null: close both directions |

The network profile (`structfs.network`, Isotope spec 15) serves the same
`rx/{max}`, `tx`, `shutdown` and `ready/*` paths on each connection in a
**non-parking** form, built on `try_read`/`try_write`, so a single-threaded
guest multiplexes: `rx/{max}` answers absent when nothing has arrived, `tx`
beyond the room is `Overloaded`, only the `ready` paths park, the connection's
root reads its state, and Null to it closes gracefully (`finish`).

Dropping a pending detached future cancels just that operation. A handle provider
must call `close()` when releasing its handle: an in-flight future also holds an
endpoint reference. Providers own connection admission and join their socket
pump tasks before releasing reservations. Binary console services can use the same
contract, with stdin/stdout/stderr wired independently.
