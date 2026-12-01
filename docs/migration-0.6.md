# Migrating to 0.6

This guide covers upgrading from 0.5.0 to **0.6.0** (not yet published; until
it is, depend on this repository by `path` or `git`). `namecode` is unchanged
and stays at 0.2.0. The [CHANGELOG](../CHANGELOG.md) lists every change; this
guide covers only the breaking ones, crate by crate in the CHANGELOG's order.
Only the `Cascade` change is visible to the compiler; the rest change what
reads, writes and errors return.

## core-store: `Cascade` is an overlay mount

`Cascade<A, B>` (a writable primary store over a fallback, with an in-memory
set of hidden fallback paths) is replaced by `Cascade<L>`: a live lower
`Reader` that is never written, under a copy-on-write `Layer` the cascade
holds. The layer records sets and deletes, and is serde-serialisable, so
deletes survive a restart (in 0.5.0 a deleted default came back when the
cascade was rebuilt).

```rust
// 0.5.0: writes went to a primary store; deletes lived in memory only.
let mut config = Cascade::new(MemoryStore::new(), defaults);
config.write(&path!("font"), Record::parsed(Value::Null))?;
let (overrides, defaults) = config.into_inner();

// 0.6.0: the layer holds sets and deletes, and persists.
let mut config = Cascade::new(defaults);
config.write(&path!("font"), Record::parsed(Value::Null))?;
let saved = serde_json::to_string(config.layer())?;
let (_layer, defaults) = config.into_parts();
let config = Cascade::with_layer(defaults, serde_json::from_str(&saved)?);
```

| 0.5.0 | 0.6.0 |
| --- | --- |
| `Cascade::new(primary, fallback)` | `Cascade::new(lower)`, or `Cascade::with_layer(lower, layer)` to restore saved edits |
| `into_inner()` → `(primary, fallback)` | `into_parts()` → `(layer, lower)` |
| Detached impls over a `DetachedShared` fallback | Wrap the cascade in `Shared` (`DetachedShared` itself stays) |

A whole-map write is opaque (keys the lower store gains beneath it later stay
hidden); a deep write is transparent (they show). To migrate a primary store
holding existing overrides, write each of its *leaf* values through the new
cascade at its path: writing a whole map would be opaque and hide the
defaults beneath it. `Layer::apply` squashes a layer onto a snapshot,
`Layer::write_to` commits it into a store, and `Cascade::revert` drops the
layer's edits beneath a path.

## json_store

| Read | 0.5.0 | 0.6.0 |
| --- | --- | --- |
| `LogStore` `entries/from/{n}`, `n > len` | empty tail, `next: len` | `Conflict` (the cursor is past the end) |

A consumer that pages a log already starts from a cursor it was given (`0` or
a previous `next`) and is unaffected.

## service

| 0.5.0 | 0.6.0 |
| --- | --- |
| `StreamReadiness` reported `eof` after a reset | `eof` stays unset after a reset; check `reset` for a torn-down receive side |
| `StreamStore` `tx`, `shutdown` read as absent | Read as their action schema |
| `OwnedTail` cursor before the retained range or past its end | `Conflict` (a zero-item page stays `InvalidArgument`) |

## state

| Read or write | 0.5.0 | 0.6.0 |
| --- | --- | --- |
| A page kind the handle does not serve (`changes/{n}` on a snapshot handle, `snapshot/{n}` on a watch) | `PermissionDenied` | absent |
| An empty batch, a zero-item page | `Fault::ResourceLimit` | `Fault::Invalid` |
| `Session` controls `input`, `processed`, `presented`, `release` | `PermissionDenied` | their action schema |
| `OperationHandle` controls `cancel`, `release` | `PermissionDenied` | their action schema |
| Paths beneath `status`, and unknown paths, on a `Session` or `OperationHandle` | `PermissionDenied` | `status` navigates; unknown paths are absent |

Code matching `Fault::ResourceLimit` to detect an empty batch matches
`Fault::Invalid` instead.

## http: `HttpClientStore`

| 0.5.0 | 0.6.0 |
| --- | --- |
| Read of a non-JSON body → Null | The body's text, as a string |
| A `_N_…` path component sent as its literal spelling | Sent as the key it spells, percent-encoded (`items.json` is reached through its encoded component) |
| A component spelling no name, `.`, `..`, or a name holding a separator | `InvalidArgument` |
| A request's `authorization` header beside a default `Authorization` | Overrides it (header names ignore case) |
| One header named twice in different cases | `InvalidArgument` (`Error::DuplicateHeader`); nothing is sent |

Callers that relied on a Null read to detect a non-JSON body check for a
string instead.

## sys

| 0.5.0 | 0.6.0 |
| --- | --- |
| `ProcStore::rooted(env)` `proc/self/cwd`, `args`, `exe` | cwd `/`, args `[]`, no `exe` (no host path leaks) |
| Write to a `read` fs handle | `PermissionDenied`, before any I/O |
| `at/{offset}` write to an `append` handle | `Conflict`, before any I/O (O_APPEND would silently append it) |
| A failed handle read (`ResourceLimit`, invalid UTF-8) advanced the cursor | The cursor stays where it was |
| Read of `handles/{id}/close` → `PermissionDenied` | Its action schema |

Open the handle with the mode you write with (`write` for positioned writes,
`append` for appends); use `rooted` only where cwd and arguments should not
be visible.

## Featherweight: `fw`

`fw --replay` with `-p`/`--publish` or `--allow-connect` is a usage error: a
replay mounts the network unmounted, so these flags have nothing to grant.
Drop them from replay command lines.
