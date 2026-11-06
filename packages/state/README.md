# structfs-state

An in-memory revisioned tree with conditional atomic batches, pinned snapshots,
and bounded observation, plus the versioned capability-profile schemas. It
absorbs the former `structfs-profiles` crate (last published as 0.4.0) as the
`profiles` module.

The default `runtime` feature (named after, and enabling, `structfs-service`'s
`runtime`) provides `State`, `StateClient`, owner-bound server handles, and the
profile host pieces (`profiles::Profiled`, `profiles::HeadlessHost`/`Session`,
`profiles::OperationHandle`). Disable default features for the portable
request/reply types and profile schemas used by Wasm guests.

## Revisioned state

Create `State::shared` under a `structfs-service` owner, then mount
`state.view(base, writable)` to grant a subtree. The view exposes read-only
`data`, versioned writes to `operations`, and opaque `outstanding` handles.
Command paths are relative to the view. Use a request-owned client so abandoned
handles are cleaned up.

A view is read-consistent: every key a read lists reads back beneath it. The
root reads as the view's `Capabilities` (`read version` is its `version`),
`operations` reads as the schema of the write it accepts, `outstanding` lists
the caller's live handles as `{"items": [Reference, ...]}`, and a handle's
reply navigates (`outstanding/{id}/status`, `outstanding/{id}/value/token`).
Any other path reads as absent. Snapshot offsets and change revisions are
canonical decimals (`snapshot/05` is `InvalidArgument`).

The outstanding handles are a `structfs_service::handles::HandleStore`, and a
view passes that store's conformance suite (minting at `operations`): handle ids
are random decimal `u64`s, a non-Null write to a handle is `Conflict`, and a
Null write to `outstanding/{id}` releases it (a Null write to
`outstanding/{id}/release` is still accepted; any other value there is
`InvalidArgument`). Released, aged-out, unknown and foreign handles read as
absent; `StateClient` reports them as `Fault::Closed`.

Handles belong to the view they were opened through (plus the owner, for a
client bound with `owned_by`). Clients sharing one view without an owner share
its handles by design: the view is the grant. For isolation between blocks or
tenants, call `state.view()` once per block or tenant. Another view's handle
reads as absent and releasing it is a silent no-op, exactly like an unknown id.

Rejected commands return a readable typed fault without using a handle slot or
owner registration. Budgets are per view, shared by every owner bound to it:
each view holds at most `limits.handles` live handles and `limits.handles`
faults, however many owners its clients are bound to, so a view cannot
multiply its share by spreading calls over owners. The whole state holds at
most `limits.max_handles` live handles and `limits.max_faults` faults. A view
over its fault bound drops its own oldest fault; a full fault table drops the
oldest fault of the view holding the most — never from a view holding fewer
than the inserting view, and from the inserter itself on a tie. A dropped
fault reads as absent, as does one
that has aged out (`handle_age`) or been released.

`observe` creates a pinned snapshot and watch cursor atomically. Changes carry
commit tokens and conservative subtree invalidations. Pages advance across
filtered commits, and expired history returns a typed `CursorExpired` fault.
Full history evicts old records without blocking writers. Batches that cannot
fit an atomic change record are rejected before commit.

Snapshots page preorder nodes, including empty container skeletons and arbitrary
map keys. Both page types use `structfs_service::Page` (`items`, `next`,
`done`); a `SnapshotPage` adds the snapshot's `token` beside them on the wire.
`StateHandle::projection` materializes a bounded immutable `Reader` for
synchronous rendering. Snapshot/handle storage, age, and page sizes are bounded.
Release is explicit and idempotent; owner cleanup and expiry handle abandonment.

This provider promises memory durability only. Cancellation after commit does not
undo a batch, and clients never automatically retry a potentially committed write.

## Capability profiles

`profiles` holds versioned state, operation, binary-stream, interactive,
configuration, and process capability declarations. `meta/profiles` discovery
(`Profiled`) is read-only and does not invoke effects. A declaration names its
support level; fixture-only process behavior never implies an OS sandbox or a
production process adapter. `Profiled` lives here, not in `structfs-service`,
because it validates and serves this module's `Declaration` schema.

Sessions (`HeadlessHost::open`) reserve exclusive presentation surfaces under
explicit owners. Input uses session identity and consecutive sequence numbers;
queue admission, processed input, and rendered state revision are separate
acknowledgments. Full queues reject admission without advancing sequence.
Repeated equal keys remain separate events. Input bytes are logical UTF-8
payload weight plus 64 bytes of metadata and session identity per event.

Operation handles reserve result capacity before invoking a callback.
Cancellation is a request; `joined` reports actual completion. Release clears
retained results while noncooperative work stays charged until joined. The
granting application registers the returned handle path. Callback working memory
remains its provider's responsibility.

These are optional store contracts above StructFS core. Stores define and enforce
their functional, consistency and durability semantics; the runtime transports
operations and results. `CommitAck` is one store-level acknowledgment convention,
not a required write result or a runtime persistence mechanism. Its validator
checks field consistency, not persistence.
