# Byte Streams

Structured values cover most StructFS traffic, but `read(2)`-shaped
consumers need bytes. StructFS has two byte conventions, and which one a
store serves depends on what the bytes are:

| The resource | Convention | Paths | Used by |
|---|---|---|---|
| **Seekable**: a file, or a history any reader may re-read | this page | `at/{offset}/len/{n}`, `len`, `closed`, `append` | `structfs-sys` fs handles (their `at/` paths), the WASI shim's file fds (Isotope spec 09) |
| **Consuming**: a connection, pipe or console, where bytes read are gone | [duplex-stream.md](duplex-stream.md) | `rx/{max}`, `tx`, `shutdown`, `ready/{read,write,both}` | `structfs.binary_stream` (Isotope spec 14), network connections (spec 15) |

Use the seekable form when a reader needs an offset (to seek, to retry a
range, or to let many readers share one stream); use the consuming form
for transport, where buffers must be bounded and reclaimed. This page
specifies the seekable form.

## Paths

Given a stream at some handle path `{h}`:

| Path | Operation | Result |
|------|-----------|--------|
| `read {h}/at/{offset}/len/{n}` | Ranged read | `Bytes` (≤ n) |
| `read {h}/len` | Bytes so far | `Integer` |
| `read {h}/closed` | Terminal state | `Bool` |
| `write {h}/append` `Bytes` | Append | Returns the write path |
| `write {h}/at/{offset}` `Bytes` | Positioned write (random-access stores MAY) | Returns the write path |

`{offset}` and `{n}` are canonical decimals, like ids (`at/05` names
nothing). Random-access stores (files) additionally follow the store
conventions: a `Null` write to `{h}` deletes it (which is how `O_TRUNC`
is expressed), and a `Bytes` write to `{h}` replaces its contents.

## Read semantics (`read(2)`)

A ranged read of a growing stream **parks** until at least one byte past
`offset` exists or the stream is closed, then returns up to `n` bytes (a
file is complete, so its reads never park).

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
then a thin match statement. For a consuming connection buffer, use
`DuplexStream` ([duplex-stream.md](duplex-stream.md)).
