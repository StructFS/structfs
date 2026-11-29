# Bounded consuming streams

`structfs_service::handles::DuplexStream::pair(capacity_per_direction)` creates two
endpoints with independent receive and transmit buffers. Consumed bytes are
reclaimed. This is a transport primitive. (The append-only, cursor-addressed
`ByteStream` was removed in 0.5; see [bytestream.md](bytestream.md).)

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
(`Overloaded`).

Readiness is advisory and reports readable/writable bytes (`readable_bytes`,
`writable_bytes`: what a read returns and a write accepts now), EOF,
write-closed, closed and reset flags (the `closed` key was named `released`
before 0.5; `reset` means this end's receive was torn down and its queued bytes
discarded, which a peer's `finish()` does not do). A readiness wait takes read/write interests and a cancellation
token. Use `select!` to multiplex it with control events, and prefer cancellation
when multiple branches are ready. There is no thread per connection.

The endpoint's `store()` provides a `DetachedStore` for an explicitly granted
mount or handle:

| Operation | Path | Value/result |
| --- | --- | --- |
| read | `rx/{max}` | Bytes; empty at EOF |
| write | `tx` | Bytes, atomic chunk |
| read | `ready/read`, `ready/write`, `ready/both` | Parked readiness map |
| write | `shutdown` | Null: half-close transmit |
| write | root | Null: close both directions |

Dropping a pending detached future cancels just that operation. A handle provider
must call `close()` when releasing its handle: an in-flight future also holds an
endpoint reference. Providers own connection admission and join their socket
pump tasks before releasing reservations. The stream primitive does not open
sockets or grant network authority. Binary console services can use the same
contract, with stdin/stdout/stderr wired independently.
