# The Meta Lens Pattern

A **lens** in StructFS is a virtual prefix over a shared namespace that provides
added functionality. The **meta lens** exposes introspective information about
paths accessible in a given store.

## Properties

### Prefix Separation

The meta lens occupies a `meta/` prefix within the store's namespace. For any
path `P` that the store handles, `meta/P` returns information *about* that path
rather than returning the actual data *at* that path.

```
/ctx/sys/fs/handles/0       -> file content (data)
/ctx/sys/fs/meta/handles/0  -> path affordances (meta)
```

### Structural Consistency

The meta lens mirrors the structure of the underlying namespace. If `P` is a
valid path, then `meta/P` returns metadata for that path. If `P` is invalid,
`meta/P` returns an appropriate error or null.

## Suffix Meta vs Prefix Meta

Some stores use a suffix pattern (`path/meta`) for metadata about the underlying
data. The prefix pattern (`meta/path`) serves a different purpose:

- **Suffix meta**: Properties of the data (file size, modification time)
- **Prefix meta**: Properties of the path itself (what operations work, what to expect)

These are orthogonal. A file handle might have both:
- `handles/0/meta` - the file is 4096 bytes, last modified yesterday
- `meta/handles/0` - this path is readable and writable, position affects reads

## Case Study: FsStore

The filesystem store provides an example of how meta lens might work in practice.

### Without Meta

```
/ctx/sys/fs/
    open              # write {path, mode} -> handle path
    handles/
        0             # read/write file content
        0/position    # current seek position
        0/meta        # file size, is_file, is_dir (suffix pattern)
        0/close       # write to close
```

### With Meta

```
/ctx/sys/fs/meta/
    open              # what does open accept?
    handles/
        0             # what can I do with this handle?
        0/position    # what is position? can I write to it?
```

Reading `meta/handles/0` might return:

```json
{
  "readable": true,
  "writable": true,
  "state": {
    "position": 1024,
    "encoding": "utf8"
  },
  "fields": {
    "position": "read/write integer, current offset",
    "meta": "read-only file properties",
    "close": "write to close handle"
  }
}
```

### Writable Meta

If `meta/handles/0/position` is writable, writing to it seeks the file. The meta
lens becomes both introspection and a control interface for path-level state.

```
write /ctx/sys/fs/meta/handles/0/position 500
```

This is consistent with StructFS's two-verb model: if something is observable
via read, it can be modified via write.

## The `blocking` Attribute

A meta descriptor should declare whether reads of a path may
legitimately **park** (wait for data), alongside `readable`/`writable`:

```json
{"readable": true, "writable": false, "blocking": true}
```

Without this, callers cannot distinguish a parked read from a wedged
store, and end up with one oversized global timeout covering every
operation (a lesson from deployments: a mailbox read that parks for
minutes forced a ten-minute deadline onto everything). With it, callers
set tight deadlines on immediate paths and long or infinite ones only
where the store says parking is part of the contract. Featherweight's
`/iso/meta` implements this shape.

## The `consuming` Attribute

A descriptor should also declare whether a read **takes something away**
— whether a later read can no longer see what this one returned:

```json
{"readable": true, "writable": false, "blocking": true, "consuming": false}
```

The mailbox, stdin, a connection's received bytes and a listener's
accepted connections are consuming; a clock, an entropy source or a
readiness path is not (each read samples afresh). A path that is
`blocking` and not `consuming` can be waited on without losing data,
which is what an Isotope watch (`/iso/watches`, spec 09) requires — and
exactly what it checks: Featherweight reads the target's descriptor on
the store the path reaches, at `meta/<path there>` (through a sub-tree
grant, the grant's base is part of that path), and arms the watch only
when it says `blocking: true` and `consuming: false`. A store with no
meta lens (its `meta` does not read as a map), or no descriptor at the
path, cannot be watched; a path named `ready` that declares itself
consuming is refused, and a path named anything at all that declares
itself blocking and non-consuming is watchable. By convention readiness
paths end in `ready` or `ready/{interest}`, and declare it.

## Opting In

`meta` is a convention, not a reserved name: a key-value store may hold
a user key called `meta`, and an HTTP client store turns any read into a
request. So a runtime must not treat every store's `meta` as a lens.
Featherweight asks a host store only when the host vouches for it
(`HostStore::with_meta_lens`; `fw` does for its `$net` providers); a
store without the flag declares nothing — its operations are recorded
whole, and a watch on it is refused ("the mount declares no meta lens").
Another Block is always asked: it declares its own paths, serving the
lens like any Request.

## The `template` Attribute

A descriptor may name the **template** it describes:

```json
{"blocking": true, "consuming": false, "class": "input", "template": "tcp/conns/{id}/ready/read"}
```

Naming it is a promise: every path the template matches has this
descriptor. A runtime that consults descriptors per operation caches on
it — Featherweight keeps one descriptor per mount and template (at most
256), matching later paths against the cached templates with each
placeholder standing for any one component and the most specific
template winning (the most literal components; the earliest cached among
equals), so `resolve/{name}` serves every name. Because the promise
covers every path the template matches, a cached template is not asked
past: once `resolve/{name}` is cached, `resolve/static` is answered by it
and its own descriptor is never read. Overlapping templates must
therefore agree; a more specific one that declares something different
is honoured only if it is learned first, which depends on which path a
Block touches first. A descriptor without `template` is cached
for its own path only. Past 256 templates a descriptor is not cached, is
not used to classify, and cannot back a watch (`ResourceLimit`). While a
Block is recorded, each cached descriptor is also pinned into the
transcript, and a replay classifies by those pins alone (Isotope spec 12).

## The `class` Attribute

A descriptor may name the path's **determinism class** (Isotope spec 12):
what its characteristic operation means to a recording.

```json
{"readable": true, "writable": false, "blocking": false, "consuming": true, "class": "input", "template": "tcp/conns/{id}/rx/{max}"}
```

- `input`: the operation reads the world — the answer is what a replay
  must supply (`accept`, `rx/{max}`, `recv`, `resolve`, a node's state).
- `effect`: the operation acts on the world — its acknowledgement is
  recorded and replayed, its payload optional, and it is never
  re-executed on replay (`listen`, `connect`, `bind`, `tx`, `send`,
  `shutdown`). Closing a handle is a Null write to its `input` node,
  recorded as every `input` write is: its acknowledgement and payload
  digest.
- `observation`: looking without touching; outside the recording (the
  network's host-side `structfs_net::Observer` declares it, and is never
  mounted in a Block's namespace — see spec 12 for the proof obligation).

The class is load-bearing: the store declares, the recording runtime
obeys (spec 12, *Classes Declared by Stores*). Featherweight reads the
class of every operation a transcribed Block makes on an opted-in
host-store mount (cached by `template`, pinned into the transcript as it
is learned; a replay reads the pins, never the store) and records:

- `observation` — nothing; the operation is served live, under replay
  too, so it needs its mount mounted then (otherwise it fails as the
  live operation would);
- `effect` — a write's acknowledgement and payload digest, and its
  payload only when asked (`RuntimeConfig::with_effect_payloads`,
  `fw --record-effects`); reads are recorded whole;
- `input`, or no class — reads whole, writes as their acknowledgement and
  payload digest, as before.

A path that declares no class costs nothing new: it is recorded as an
`input`, as every operation was before classes were read. `structfs-net` serves
the class on every template of the network profile (Isotope spec 15).

## Open Questions

This pattern is exploratory. Some things we don't know yet:

- Should meta responses have a consistent schema, or is freeform adequate?
- How should meta interact with overlay stores that compose multiple sub-stores?
- Is `meta/meta/P` meaningful?
- Should meta paths be enumerable?

The FS implementation will help answer these questions empirically.
