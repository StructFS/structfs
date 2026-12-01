# structfs-service

The StructFS async substrate: handle stores and parking primitives, native async
providers, scoped cloneable clients, component-wise routing, explicit ownership
with supervised cleanup, and shared call admission. This crate does not depend on
Featherweight or Wasmtime. It absorbs the former `structfs-handles` crate (last
published as 0.4.0): every handles item lives in `structfs_service::handles`
under its old name.

## Layout and features

- `handles` — `HandleStore`/`HandleProtocol` (`outstanding/{id}` scaffolding),
  `Gate`/`CancelToken` (lost-wakeup-proof parking and cancellation),
  `DuplexStream`, and the `conformance` checks. Portable.
- `Page` (root) — the one page envelope, `{items, next, done}`. Portable.
- The root service layer — `Service`, `Router`, `Client`, `CallContext`,
  owners and supervisors, `CallBudget`, adapters, `OwnedTail` — needs the
  default `runtime` feature (Tokio `rt` and `time`).

With `default-features = false` the crate builds for `wasm32-unknown-unknown`
using only Tokio's `sync` primitives.

## Handle stores

`HandleStore` owns the `outstanding/{id}` lifecycle: a root write opens a handle
(the protocol's asynchronous `open`), reads and writes below
`outstanding/{id}` reach the protocol, a non-Null write to a live handle is
`Conflict`, and a Null write releases it (cancel, `close`, then `join`). The
root and `outstanding` read as the caller's listing, `{"items": [Reference,
...]}` (`outstanding_listing`, shared with the HTTP brokers), and the listing
is read-consistent: `outstanding/items/0` reads the first `Reference`, whose
target is the handle. Every protocol also gets, through `HandleConfig`:

- **confinement**: each handle and fault belongs to the `Principal` (a scope,
  plus the owner's `OwnerKey`) that opened it; other principals see absence and
  their releases are silent no-ops. Name the caller with `read_as`/`write_as`;
  the detached store traits act anonymously, and the `Service` impl uses the
  call's owner in scope 0. Owner keys are unique authority (a dedicated,
  non-saturating counter), unlike the diagnostic `OwnerHandle::id`;
- **budgets**, counted per **scope** across all of its owners (so one grant
  shared by many owners holds one grant's share) and globally: live handles
  (`handles`, `max_handles`) and faults (`faults`, `max_faults`). A scope over
  its fault bound evicts its own oldest; a full fault table evicts the oldest
  fault of the scope holding the most — never from a scope holding fewer than
  the inserting scope, and from the inserter itself on a tie. Every store is
  bounded by default (64 handles and 64 faults per
  scope, 1024 handles and 256 faults per store; `DEFAULT_*`);
- **typed faults**: `open` may return `Opened::Fault(value)`, readable (and
  navigable, like any value) at the returned path by its principal until
  released or aged out, without taking a handle slot or owner registration;
- **random ids**: decimal `u64`s from the OS CSPRNG (`getrandom`) instead of a
  counter, collision-checked. On `wasm32-unknown-unknown`, which has no
  randomness source without embedder configuration, a random-id store refuses
  to open handles rather than mint guessable ids;
- with `runtime`, **call context** in `HandleCx` (owner, deadline,
  cancellation, and a provider-defined grant), **ageing** (`max_age`), and
  **owner-supervised cleanup**: a handle opened by an owner-bound caller (or in a
  store configured `with_owner`) registers `close` + `join` with that owner, so
  cleanup is joined even when release futures or the store are dropped, and an
  owner close releases the handle. `HandleCx::admit(bytes)` lets a protocol take
  its budget slot and owner registration at its own commit point;
- with `runtime`, **joined shutdown**: `close()` releases everything without
  blocking, and `join(timeout)` closes and then awaits the joins of
  unsupervised handles nobody else awaited (those the store closed itself, and
  releases whose future was dropped), returning a `JoinReport`.

`Gate` and `CancelToken` support parked reads: park until a predicate holds, with
the enable-before-check ordering that makes a racing wakeup impossible to lose.
Use `DuplexStream` for bounded consuming binary streams; its `StreamStore` reads
the advisory readiness at its root and treats any unknown path as absent. The
`conformance` module
validates custom handle implementations (`check_handle_conventions_at` takes a
mint path for stores, like a state view, that open handles elsewhere than the
root).

## Services and routing

Mount a `Service` with an explicit provider base and admission policy, build a
`Router`, and obtain a `Client`. Client scopes and read/write permissions only
attenuate authority. Returned write paths must remain inside both the provider
grant and the client scope. Unwired paths return permission denied.

`DetachedProvider` releases its dispatch mutex before awaiting provider I/O.
`ImmediateStore` explicitly opts into short synchronous work on the caller's
thread. `BlockingStore` uses Tokio's blocking executor and retains admission
leases until running work finishes, even if the caller cancels. Its `close()`
closes admission and `join(timeout)` waits for that work; cancellation is not
rollback.

`CallContext` propagates request identity, cancellation, and deadlines. Providers
that start work outside their returned future must retain its lease and own and
join that work. Use `CleanupSupervisor`, a unique `Owner`, and cloneable `OwnerHandle`s to
register cleanup before exposing a handle and supervise work with `spawn`.
`close()` requests cleanup without blocking; `join(timeout)` waits and reports
remaining work. Cancellation is not completion.

Constructors return `Self`; wrap values in `Arc` yourself. `Router` and
`CallBudget` also offer `shared()`, exactly `Arc::new(new(..))`.
`structfs_state::State::shared` is the exception: it is the only `State`
constructor because it also registers the state's teardown with its owner.

`CallBudget` is shared with Featherweight and supports immutable budget ancestry
and live limit changes. `calls_per_block` and `bytes_per_block` bound each
admission key, which may identify a native provider or client partition as well
as a block. Bytes measure request weight, not RSS or retained response buffers.
`CallLimits` is `#[non_exhaustive]`: build it from `default()` and the `with_*`
setters.

`Router::register` adds owned mounts with immediate revocation. `Client::owned_by`
binds calls to a request lifetime without revoking the shared service. Owner
constraints survive client cloning, scoping, and metadata changes.

Asynchronous handle creation has one implementation: a `HandleStore` supervised
by an owner (`HandleConfig::with_owner`, or a caller bound with
`Client::owned_by`). The protocol's `open` calls `HandleCx::admit(bytes)` before
its effect, which registers cleanup with the owner; if the caller abandons the
open after that, the owner finishes it and then runs the protocol's `close` and
`join`, which are the host-owned release.

Keep the supervisor and Tokio runtime alive through shutdown. Cleanup errors and
panics remain reported and charged until the host reconciles them explicitly.

## Owned tails

`OwnedTail` bounds items and bytes, rejects full writes, pages terminal state
atomically (as a `Page<Vec<u8>>`), and reclaims acknowledged entries. Owner close
releases retained storage and wakes readers. `OwnedTail::push_batch` accepts a
whole batch atomically or rejects it. `read_bounded` limits response payload
bytes as well as item count. Encoding and consumer-copy budgets remain separate.
Run `cargo run -p structfs-service --example typed_tail` for typed events,
two-reader acknowledgement, backpressure, terminal status and a bounded encoded
response.

## Version and support

This README describes 0.6.0, which supports Rust 1.96+. Read the
[0.6 migration guide](https://github.com/StructFS/structfs/blob/main/docs/migration-0.6.md)
(or the [0.5 guide](https://github.com/StructFS/structfs/blob/main/docs/migration-0.5.md)
from 0.4) before upgrading, and see the [platform matrix](../../docs/platforms.md) for
tested combinations.
