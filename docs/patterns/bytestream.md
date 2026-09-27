# Byte Streams

Structured values cover most StructFS traffic, but `read(2)`-shaped
consumers — file I/O, sockets, stdio, response bodies — need bytes in
ranges, with end-of-stream signaling and reads that can wait for more.
This pattern specifies how a store serves a byte stream through ordinary
paths.

## Paths

Given a stream at some handle path `{h}`:

| Path | Operation | Result |
|------|-----------|--------|
| `read {h}/at/{offset}/len/{n}` | Ranged read | `Bytes` (≤ n) |
| `read {h}/len` | Bytes so far | `Integer` |
| `read {h}/closed` | Terminal state | `Bool` |
| `write {h}/append` `Bytes` | Append | Returns the write path |
| `write {h}/at/{offset}` `Bytes` | Positioned write (random-access stores MAY) | Returns the write path |

Random-access stores (files) additionally follow the store conventions:
a `Null` write to `{h}` deletes it (which is how `O_TRUNC` is
expressed), and a `Bytes` write to `{h}` replaces its contents.

The `at/{offset}/len/{n}` shape matches the file-handle paths
`structfs-sys` already serves — one convention for files and streams.

## Read semantics (`read(2)`)

A ranged read **parks** until at least one byte past `offset` exists or
the stream is closed, then returns up to `n` bytes.

- **A non-empty result** may be shorter than `n`; the caller advances
  its offset by the bytes received and reads again.
- **An empty result means end-of-stream** — exactly the `read(2)`
  return-0 contract. Because terminality travels with the read, there is
  no close-out race between a data read and a separate "is it done?"
  read.
- **Offsets past the end clamp**: a stale cursor on a closed stream
  reads empty (EOF), never an error.

Cancellation follows the handle rules: releasing the handle fails parked
reads (`EINTR`-shaped), writes stay open for teardown.

## The offset is the cursor

There is no server-side read position. Every reader tracks its own
offset, so many readers can consume one stream independently, and a
retry re-reads the same range idempotently.

## Implementing it

This page specifies a path convention, not a type. Through 0.4,
`structfs_handles::ByteStream` was a reference buffer for it; it had no
callers and was removed in 0.5. Build the buffer from
`structfs_service::handles::Gate` (park a ranged read until bytes past its offset
exist or the stream closes, with `wait_until_cancellable` for the
release rule) and serve it under a `HandleStore`; the paths above are
then a thin match statement. For a *consuming* connection buffer rather
than a replayable history, use `DuplexStream` — see
[duplex-stream.md](duplex-stream.md).
