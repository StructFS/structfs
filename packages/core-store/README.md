# structfs-core-store

Validated paths, Values, Records, read/write traits and store composition.

## Usage

Use `Reader`/`Writer` for synchronous stores; enable `async` for async traits.
`path!` validates literal components at compile time. `Value` preserves signed
and unsigned integers, bytes and floats; `Record` can forward unparsed bytes.
Mounts and overlays compose stores without adding persistence or transaction guarantees.

## Version and support

This README describes 0.6.0, which supports Rust 1.96+. See the [API documentation](https://docs.rs/structfs-core-store)
for compiled examples and full contracts.
Read the [0.6 migration guide](https://github.com/StructFS/structfs/blob/main/docs/migration-0.6.md)
(or the [0.5 guide](https://github.com/StructFS/structfs/blob/main/docs/migration-0.5.md) from 0.4) before upgrading
code or persisted data. The [release procedure](https://github.com/StructFS/structfs/blob/main/docs/releasing.md)
describes package, platform and feature verification.

## Construction and shared clients

MemoryStore::from_entries builds snapshots without replaying writes. It preserves
Null and empty containers and rejects duplicate/overlapping explicit paths.
MemoryStore::root returns Option<&Value>; imported Null can be present, while an
ordinary Null write deletes. Store conventions describe exposed behavior, not a
restriction on every internal representation.

Key addressing: every map key `k` has exactly one address, the component
`PathComponent::encode(k)`; `PathComponent::key_of` is its inverse, and every
`Value` path method (`get`, `get_mut`, `set`, `remove`) resolves keys through
it, so MemoryStore reads, writes, deletes and `read_children` names agree.

Read consistency: every key (or index) a read lists reads back beneath it,
either equal or abbreviated by a `Reference` whose target reads the same;
references never dangle. Lens stores build the node and serve the rest of the
path with `Value::get`. `conformance::check_read_consistency` certifies it
for any `Reader` (reference targets are read, by default only inside the
checked root; `check_read_consistency_with` takes a read budget and scope).

With `async`, SharedReader and SharedWriter provide object-safe shared access with
owned arguments and Send + 'static futures. DetachedShared holds its mutex only
while constructing an operation. Acceptance and future-drop semantics remain
provider-specific. matches_prefix_suffix and PathPattern::matches allocate nothing.

Array element `i` has the one address `i` (`01` addresses nothing), and
elements keep their addresses: writing `Null` deletes only an array's last
element (`Conflict` otherwise; rewrite the array).

`ChildNames` projects names-only discovery onto reads at
`{offset}/{limit}/{target}`, the target spelled as one component
(`ChildNames::address`), returning `{names, next}`; the page's fields read
beneath that address. Mount it at the provider
boundary before async/service adapters. Page count and name-byte limits bound
responses; large providers should override `Reader::read_children_page` to avoid
materializing all names. MemoryStore pages directly. Cursors do not pin snapshots.

`Masked` redacts every read that reaches a masked path: the path itself, its
descendants (the mask's own subtree) and ancestors (the mask in place of the
content); names and existence stay visible. `Cascade` is an overlay mount: a
live lower store that is never written, under a copy-on-write `Layer` of sets,
deletes and opaque or transparent maps. The layer is a value
(`Layer::to_value`/`Layer::from_value`, and serde): `Cascade::persisted`
keeps it at a path in any store, writing each change there before the
cascade shows it, so overrides and deletes survive a restart (durably over
a `structfs-json-store` `BackedStore` with `Durability::Synced`), and
`Layer::write_to` commits it into a store.
`OverlayStore` lists mount points in the reads of their parents (as
`Reference`s) and refuses to put a store and a redirect at the same path.
`LazyRecord` serializes initialization; decode failures are retryable and the
first successful codec determines the cached value.
