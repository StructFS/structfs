//! The in-memory reference state provider: commits, handles and retention.
//!
//! Outstanding handles are a [`HandleStore`] over [`StateProtocol`]: the store
//! owns ids (random decimal `u64`s), per-principal confinement, the per-view
//! and global handle and fault budgets, ageing, and owner
//! registration; this module owns what a handle *is* — a pinned snapshot, a
//! change cursor, or a committed-batch receipt — and the commit itself.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
};

use structfs_core_store::{DetachedFuture, Error, Path, PathComponent, Record, Value};
use structfs_serde_store::{from_value, to_value};
use structfs_service::handles::{
    CancelToken, Gate, HandleConfig, HandleCx, HandleProtocol, HandleStore, Opened,
};
use structfs_service::{OwnerHandle, Registration, ResourceKind, Service};
use tokio::time::Instant;

use crate::limits::{invalid, limit, size, validate, validate_shape, StateLimits};
use crate::paging::{flatten, project_change, snapshot_page, ChangePageBuilder, SizedNode};
use crate::{
    Change, ChangePage, Command, Descriptor, Fault, Mutation, ReadLimits, Reply, Request,
    SnapshotPage, Token,
};

pub(crate) struct History {
    pub(crate) change: Change,
    pub(crate) bytes: usize,
}

/// The grant a view attaches to every call: the subtree it exposes and
/// whether it may commit. The view's id is the caller's principal scope, so
/// two views granted the same subtree are still different principals.
pub(crate) struct Grant {
    pub(crate) base: Path,
    pub(crate) writable: bool,
}

/// A live handle: a pinned read (snapshot/observe/watch) or a committed batch
/// receipt. Its bytes are charged to the state's retention budget and to the
/// owner registration the handle store made for it.
pub(crate) struct Pinned {
    prefix: Path,
    pub(crate) descriptor: Descriptor,
    nodes: Vec<SizedNode>,
    snapshot_bytes: usize,
    limits: ReadLimits,
    expires: Instant,
    cancel: CancelToken,
}

pub(crate) struct Inner {
    pub(crate) root: Option<Value>,
    pub(crate) revision: u64,
    pub(crate) history: VecDeque<History>,
    history_bytes: usize,
    /// Bytes pinned by live handles; released through [`StateProtocol::close`].
    snapshot_bytes: usize,
    pub(crate) closed: bool,
}

/// In-memory durability only. Create a restricted `view` for each granted subtree.
/// Command payload paths are relative to that view, never global router paths.
pub struct State {
    pub(crate) inner: Mutex<Inner>,
    pub(crate) epoch: String,
    pub(crate) limits: StateLimits,
    pub(crate) owner: OwnerHandle,
    pub(crate) gate: Gate,
    pub(crate) handles: HandleStore<StateProtocol>,
    next_view: AtomicU64,
    lifetime: Mutex<Option<Registration>>,
}

/// What one evaluation of a handle read decided.
enum Step {
    /// A reply is ready.
    Reply(Result<Option<Record>, Error>),
    /// Nothing to report yet; park until a commit, release or expiry.
    Park,
}

/// Encode a typed reply the way every state read answers.
pub(crate) fn reply<T: serde::Serialize>(
    result: Result<T, Fault>,
) -> Result<Option<Record>, Error> {
    to_value(&match result {
        Ok(v) => Reply::Ok(v),
        Err(e) => Reply::Error(e),
    })
    .map(Record::parsed)
    .map(Some)
}

impl State {
    fn check_limits(limits: &StateLimits) -> Result<(), Error> {
        if limits.history_records == 0
            || limits.change_bytes == 0
            || limits.change_bytes > limits.history_bytes
            || limits.page_bytes
                < limits
                    .change_bytes
                    .saturating_add(crate::limits::PAGE_OVERHEAD)
            || limits.page_items == 0
            || limits.depth > 48
            || limits.handle_age.is_zero()
            || Instant::now().checked_add(limits.handle_age).is_none()
        {
            return Err(Error::invalid_argument("incompatible state limits"));
        }
        Ok(())
    }

    /// Create a state owned by `owner`, returned shared.
    ///
    /// This is the only constructor, and the one exception to the
    /// "constructors return `Self`" convention: a `State` registers its own
    /// teardown and a retained-bytes reservation with `owner`, and that
    /// cleanup must reach the state through a weak `Arc` reference. A bare
    /// `State` would skip both.
    pub fn shared(
        owner: &OwnerHandle,
        initial: Option<Value>,
        limits: StateLimits,
    ) -> Result<Arc<Self>, Error> {
        Self::check_limits(&limits)?;
        if let Some(v) = &initial {
            validate(v, &limits).map_err(|e| Error::resource_limit(e.to_string()))?;
        }
        let reserved = limits
            .state_bytes
            .checked_mul(2)
            .and_then(|n| n.checked_add(limits.history_bytes))
            .and_then(|n| n.checked_add(limits.snapshot_bytes))
            .ok_or_else(|| Error::resource_limit("state reservation overflow"))?;
        // Handles and faults are bounded per view, across all of its owners
        // (`handles`), and globally (`max_handles`, `max_faults`; a full fault
        // table evicts from the view holding the most), age out after
        // `handle_age`,
        // and register their cleanup with the calling owner or, failing
        // that, the state's own owner.
        let config = HandleConfig::default()
            .with_handles(limits.handles)
            .with_max_handles(limits.max_handles)
            .with_faults(limits.handles)
            .with_max_faults(limits.max_faults)
            .with_random_ids()
            .with_max_age(limits.handle_age)
            .with_owner(owner.clone());
        let state = Arc::new_cyclic(|weak: &Weak<Self>| Self {
            inner: Mutex::new(Inner {
                root: initial,
                revision: 0,
                history: VecDeque::new(),
                history_bytes: 0,
                snapshot_bytes: 0,
                closed: false,
            }),
            epoch: uuid::Uuid::new_v4().to_string(),
            limits,
            owner: owner.clone(),
            gate: Gate::new(),
            handles: HandleStore::with_config(
                StateProtocol {
                    state: weak.clone(),
                },
                config,
            ),
            // Scope 0 is the handle store's anonymous principal; views start
            // at 1 so no view ever shares it.
            next_view: AtomicU64::new(1),
            lifetime: Mutex::new(None),
        });
        let weak = Arc::downgrade(&state);
        let registration =
            owner.register(ResourceKind::Retained, reserved, move || async move {
                if let Some(s) = weak.upgrade() {
                    s.close();
                }
                Ok(())
            })?;
        *state.lifetime.lock().unwrap_or_else(|e| e.into_inner()) = Some(registration);
        Ok(state)
    }

    /// Tear the state down: drop the tree and history, release every handle
    /// and fault, and refuse further commands.
    fn close(&self) {
        {
            let mut inner = self.lock();
            inner.closed = true;
            inner.root = None;
            inner.history.clear();
            inner.history_bytes = 0;
        }
        // Never under the state lock: releasing runs `StateProtocol::close`,
        // which takes it.
        self.handles.close();
        self.lock().snapshot_bytes = 0;
        self.gate.notify();
    }

    /// A restricted service over `base`. Every call creates a distinct
    /// principal: handles opened through one view are invisible to another,
    /// even one granted the same subtree.
    pub fn view(self: &Arc<Self>, base: Path, writable: bool) -> Arc<dyn Service> {
        let id = self.next_view.fetch_add(1, Ordering::Relaxed);
        Arc::new(crate::view::View::new(
            self.clone(),
            id,
            Arc::new(Grant { base, writable }),
        ))
    }

    pub fn token(&self) -> Token {
        self.token_at(self.lock().revision)
    }
    pub(crate) fn token_at(&self, revision: u64) -> Token {
        Token {
            epoch: self.epoch.clone(),
            revision,
        }
    }

    pub(crate) fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn check_token(&self, inner: &Inner, after: &Token) -> Result<(), Fault> {
        if after.epoch != self.epoch {
            return Err(Fault::EpochMismatch {
                current: self.token_at(inner.revision),
            });
        }
        if after.revision > inner.revision {
            return Err(invalid("future revision"));
        }
        let earliest = inner
            .history
            .front()
            .map_or(inner.revision, |h| h.change.token.revision - 1);
        if after.revision < earliest {
            return Err(Fault::CursorExpired {
                earliest: self.token_at(earliest),
            });
        }
        Ok(())
    }

    fn check_read_limits(&self, l: &ReadLimits) -> Result<(), Fault> {
        // Malformed whatever the state holds, not a capacity limit.
        if l.page_items == 0 {
            return Err(invalid("page must hold at least one item"));
        }
        if l.page_items > self.limits.page_items
            || l.page_bytes > self.limits.page_bytes
            || l.page_bytes
                < self
                    .limits
                    .change_bytes
                    .saturating_add(crate::limits::PAGE_OVERHEAD)
        {
            return Err(limit("incompatible page limits"));
        }
        Ok(())
    }

    /// Open a handle for a command: the state half of [`HandleStore`]'s open.
    ///
    /// A rejected command becomes a typed fault reply, never an error, and
    /// takes no handle slot or owner registration. An accepted one is
    /// admitted — its principal's budget slot and its owner registration,
    /// charged with its pinned bytes — *before* anything is committed, so a
    /// refused admission cannot commit.
    ///
    /// The expensive half — canonical-encoding every mutation payload — runs
    /// before the state lock is taken. Under the lock the proposed tree is
    /// encoded exactly once, no matter how many mutations the batch carries.
    fn open(&self, cx: HandleCx, request: Value) -> Result<Opened<Pinned>, Error> {
        let Some(grant) = cx.caller.grant::<Grant>() else {
            return Err(Error::permission_denied(
                "state handles are opened through a view",
            ));
        };
        self.ensure_active(&cx)?;
        let request: Request = from_value(request)?;

        // Lock-free pre-flight. A malformed command is rejected here, before
        // it can touch the single state mutex at all.
        let precheck = self.precheck(&request, grant.writable);

        let mut inner = self.lock();
        if inner.closed {
            return Err(Error::cancelled("state closed"));
        }
        if let Err(fault) = precheck {
            return refused(fault);
        }
        let prepared = match self.prepare(&inner, &grant.base, request.command) {
            Ok(prepared) => prepared,
            Err(fault) => return refused(fault),
        };
        let expires = self.admit(&cx, &inner, prepared.bytes)?;
        let pinned = self.commit(&mut inner, prepared, expires, cx.cancel);
        drop(inner);
        self.gate.notify();
        Ok(Opened::Handle(pinned))
    }

    /// The opening call is still wanted and the state's owner still open.
    fn ensure_active(&self, cx: &HandleCx) -> Result<(), Error> {
        if let Some(call) = cx.caller.call() {
            call.ensure_active()?;
            if let Some(owner) = call.owner() {
                owner.ensure_open()?;
            }
        }
        self.owner.ensure_open()
    }

    /// Validate a command against the current state and prepare what opening
    /// it pins (and, for a batch, commits).
    fn prepare(&self, inner: &Inner, base: &Path, command: Command) -> Result<Prepared, Fault> {
        let current = self.token_at(inner.revision);
        let read = |relative, limits, snapshot, after| ReadSpec {
            relative,
            limits,
            snapshot,
            after,
        };
        match command {
            Command::Batch {
                expected,
                mutations,
            } => self.prepare_batch(inner, base, &current, expected, mutations),
            Command::Snapshot { prefix, limits } => {
                self.prepare_read(inner, base, read(prefix, limits, true, None), &current)
            }
            Command::Observe { prefix, limits } => {
                let after = Some(current.clone());
                self.prepare_read(inner, base, read(prefix, limits, true, after), &current)
            }
            Command::Watch {
                prefix,
                after,
                limits,
            } => self.prepare_read(
                inner,
                base,
                read(prefix, limits, false, Some(after)),
                &current,
            ),
        }
    }

    /// Admit a prepared handle — the retention budget, the view's handle
    /// budget, the global ceiling, then the owner registration — before
    /// anything is committed. Returns when the handle ages out.
    fn admit(&self, cx: &HandleCx, inner: &Inner, bytes: usize) -> Result<Instant, Error> {
        if bytes
            > self
                .limits
                .total_snapshot_bytes
                .saturating_sub(inner.snapshot_bytes)
        {
            return Err(Error::overloaded("retained handle bytes"));
        }
        let expires = cx
            .expires()
            .map(Instant::from_std)
            .ok_or_else(|| Error::resource_limit("handle age overflow"))?;
        cx.admit(bytes)?;
        // Admission can race a cancellation or an owner close; re-check
        // before committing.
        self.ensure_active(cx)?;
        Ok(expires)
    }

    /// Apply an admitted command: commit a batch into the tree and history,
    /// charge the pinned bytes, and build the handle.
    fn commit(
        &self,
        inner: &mut Inner,
        prepared: Prepared,
        expires: Instant,
        cancel: CancelToken,
    ) -> Pinned {
        if let Some((root, history)) = prepared.commit {
            inner.root = root;
            inner.revision = history.change.token.revision;
            inner.history_bytes += history.bytes;
            inner.history.push_back(history);
            while inner.history.len() > self.limits.history_records
                || inner.history_bytes > self.limits.history_bytes
            {
                let Some(evicted) = inner.history.pop_front() else {
                    break;
                };
                inner.history_bytes -= evicted.bytes;
            }
        }
        inner.snapshot_bytes += prepared.bytes;
        Pinned {
            prefix: prepared.prefix,
            descriptor: prepared.descriptor,
            nodes: prepared.nodes,
            snapshot_bytes: prepared.bytes,
            limits: prepared.limits,
            expires,
            cancel,
        }
    }

    /// Everything that can be decided without the state lock: protocol
    /// version, write permission, batch shape, and the shape and canonical
    /// size of each mutation payload.
    fn precheck(&self, request: &Request, writable: bool) -> Result<(), Fault> {
        if request.version != 1 {
            return Err(invalid("unsupported state protocol version"));
        }
        let Command::Batch { mutations, .. } = &request.command else {
            return Ok(());
        };
        if !writable {
            return Err(invalid("view is read only"));
        }
        if mutations.is_empty() {
            return Err(invalid("empty batch"));
        }
        if mutations.len() > self.limits.mutations {
            return Err(limit("batch count"));
        }
        for mutation in mutations {
            if let Mutation::Set { value, .. } = mutation {
                validate_shape(value, &self.limits)?;
                if size(value)? > self.limits.state_bytes {
                    return Err(limit("state bytes"));
                }
            }
        }
        Ok(())
    }

    fn prepare_batch(
        &self,
        inner: &Inner,
        base: &Path,
        current: &Token,
        expected: Option<Token>,
        mutations: Vec<Mutation>,
    ) -> Result<Prepared, Fault> {
        if let Some(expected) = expected {
            if expected.epoch != self.epoch {
                return Err(Fault::EpochMismatch {
                    current: current.clone(),
                });
            }
            if &expected != current {
                return Err(Fault::Conflict {
                    current: current.clone(),
                });
            }
        }
        let revision = inner
            .revision
            .checked_add(1)
            .ok_or_else(|| limit("revision exhausted"))?;
        let mut root = inner.root.clone();
        let mut touched = BTreeSet::new();
        for mutation in mutations {
            let relative = parse_relative(mutation.path())?;
            let target = base.join(&relative);
            if target.len() > self.limits.depth {
                return Err(limit("mutation path depth"));
            }
            // Conservative parent invalidation also covers array index shifts.
            touched.insert(target.slice(0, target.len().saturating_sub(1)).to_string());
            match mutation {
                Mutation::Set { value, .. } => {
                    root.get_or_insert_with(|| Value::Map(BTreeMap::new()))
                        .set(&target, value)
                        .map_err(|_| invalid("set traversal"))?;
                }
                Mutation::Delete { .. } => {
                    if target.is_empty() {
                        root = None;
                    } else if let Some(v) = &mut root {
                        v.remove(&target).map_err(|_| invalid("delete traversal"))?;
                    }
                }
            }
        }
        // Once, on the proposed tree — not once per mutation. Each mutation's
        // own payload was already bounded before the lock was taken, so the
        // intermediate trees are bounded too.
        if let Some(v) = &root {
            validate(v, &self.limits)?;
        }
        let change = Change {
            token: self.token_at(revision),
            paths: touched.into_iter().collect(),
        };
        let bytes = size(&change)?;
        if bytes > self.limits.change_bytes {
            return Err(limit("atomic change record"));
        }
        Ok(Prepared {
            descriptor: Descriptor {
                token: change.token.clone(),
                snapshot: false,
                watch: false,
                committed: true,
            },
            prefix: base.clone(),
            nodes: vec![],
            bytes: size(&base.to_string())?.saturating_add(crate::limits::PAGE_OVERHEAD),
            limits: ReadLimits::default(),
            commit: Some((root, History { change, bytes })),
        })
    }

    fn prepare_read(
        &self,
        inner: &Inner,
        base: &Path,
        spec: ReadSpec,
        current: &Token,
    ) -> Result<Prepared, Fault> {
        let ReadSpec {
            relative,
            limits,
            snapshot,
            after,
        } = spec;
        self.check_read_limits(&limits)?;
        if let Some(t) = &after {
            self.check_token(inner, t)?;
        }
        let prefix = base.join(&parse_relative(&relative)?);
        let nodes = if snapshot {
            flatten(
                inner.root.as_ref().and_then(|v| v.get(&prefix)),
                &self.limits,
            )?
        } else {
            vec![]
        };
        let bytes = nodes
            .iter()
            .fold(0usize, |n, node| n.saturating_add(node.bytes))
            .saturating_add(size(&prefix.to_string())?)
            .saturating_add(crate::limits::PAGE_OVERHEAD);
        if bytes > self.limits.snapshot_bytes
            || bytes
                > self
                    .limits
                    .total_snapshot_bytes
                    .saturating_sub(inner.snapshot_bytes)
        {
            return Err(limit("snapshot retention"));
        }
        for node in &nodes {
            if node.bytes.saturating_add(crate::limits::PAGE_OVERHEAD) > limits.page_bytes {
                return Err(limit("snapshot node cannot fit page"));
            }
        }
        Ok(Prepared {
            descriptor: Descriptor {
                token: after.clone().unwrap_or_else(|| current.clone()),
                snapshot,
                watch: after.is_some(),
                committed: false,
            },
            prefix,
            nodes,
            bytes,
            limits,
            commit: None,
        })
    }

    /// Serve a read below a handle, parking a caught-up change read until a
    /// commit, the handle's release, or its expiry.
    async fn read_handle(&self, handle: &Pinned, sub: &Path) -> Result<Option<Record>, Error> {
        if let Step::Reply(reply) = self.step(handle, sub)? {
            return reply;
        }
        // The gate re-runs `step` on every commit with enable-before-check
        // ordering, so a commit racing the evaluation is never lost.
        let parked =
            self.gate
                .wait_until_cancellable(&handle.cancel, || match self.step(handle, sub) {
                    Ok(Step::Park) => None,
                    Ok(Step::Reply(reply)) => Some(reply),
                    Err(error) => Some(Err(error)),
                });
        tokio::select! { biased;
            // Expiry, even with no commit to wake the gate: absent, like any
            // aged-out handle.
            _ = tokio::time::sleep_until(handle.expires) => Ok(None),
            reply = parked => match reply {
                Ok(reply) => reply,
                // Released while parked: absent, like any released handle.
                Err(_released) => Ok(None),
            },
        }
    }

    /// Evaluate one handle read against the current state.
    ///
    /// Everything here is synchronous and holds the state lock only for the
    /// duration of the evaluation; parking happens outside, on the state's
    /// gate, so the enable-before-check ordering is the gate's problem and not
    /// a hand-rolled `Notify` dance.
    fn step(&self, handle: &Pinned, sub: &Path) -> Result<Step, Error> {
        self.owner.ensure_open()?;
        if handle.cancel.is_cancelled() || handle.expires <= Instant::now() {
            return Ok(Step::Reply(Ok(None)));
        }
        let inner = self.lock();
        if inner.closed {
            return Ok(Step::Reply(Ok(None)));
        }
        let is_page = sub.len() == 2 && matches!(&sub[0], "snapshot" | "changes");
        if !is_page {
            // The handle itself is its descriptor reply, navigable like any
            // value: `status`, `value/token/revision`, ...
            let described = to_value(&Reply::<Descriptor>::Ok(handle.descriptor.clone()))?;
            return Ok(Step::Reply(Ok(described
                .get(sub)
                .cloned()
                .map(Record::parsed))));
        }
        // One spelling per cursor: `05` is not cursor 5.
        let cursor = PathComponent::id_of(&sub[1]).ok_or_else(|| {
            Error::invalid_argument(format!(
                "state cursor must be a canonical decimal, got '{}'",
                &sub[1]
            ))
        })?;

        if &sub[0] == "snapshot" && handle.descriptor.snapshot {
            return Ok(Step::Reply(reply::<SnapshotPage>(snapshot_page(
                &handle.descriptor.token,
                &handle.nodes,
                cursor,
                &handle.limits,
            ))));
        }
        // A page kind this handle does not list reads as absent.
        if &sub[0] != "changes" || !handle.descriptor.watch {
            return Ok(Step::Reply(Ok(None)));
        }
        if cursor < handle.descriptor.token.revision {
            return Ok(Step::Reply(reply::<ChangePage>(Err(invalid(
                "cursor precedes watch grant",
            )))));
        }
        // The path carries only a revision, so this checks retention and
        // future cursors; the epoch of the caller's token is compared by
        // `StateHandle::changes` against the epoch it was granted.
        if let Err(e) = self.check_token(&inner, &self.token_at(cursor)) {
            return Ok(Step::Reply(reply::<ChangePage>(Err(e))));
        }
        match self.change_page(&inner, handle, cursor)? {
            Some(page) => Ok(Step::Reply(reply(Ok(page)))),
            None => Ok(Step::Park),
        }
    }

    /// Assemble a change page, or `None` when the caller is already current
    /// and should park.
    fn change_page(
        &self,
        inner: &Inner,
        handle: &Pinned,
        cursor: u64,
    ) -> Result<Option<ChangePage>, Error> {
        let mut builder = ChangePageBuilder::new(self.token_at(cursor), handle.limits.clone());
        for history in inner
            .history
            .iter()
            .filter(|c| c.change.token.revision > cursor)
        {
            match project_change(&history.change, &handle.prefix) {
                // A commit this handle cannot see still advances the cursor,
                // so a filtered watch does not rescan the same history.
                None => builder.skip_to(history.change.token.clone()),
                Some(change) => {
                    let fitted = builder
                        .push(change)
                        .map_err(|e| Error::resource_limit(e.to_string()))?;
                    if !fitted {
                        break;
                    }
                }
            }
        }
        if builder.cursor().revision != cursor {
            return Ok(Some(builder.finish()));
        }
        if cursor < inner.revision {
            // Every retained commit is invisible to this handle, yet the
            // cursor cannot advance: the page budget cannot fit even one.
            return Err(Error::resource_limit("change page"));
        }
        Ok(None)
    }
}

/// A rejected command's typed reply, recorded by the handle store as a fault.
fn refused(fault: Fault) -> Result<Opened<Pinned>, Error> {
    Ok(Opened::Fault(to_value(&Reply::<Descriptor>::Error(fault))?))
}

/// The state's handle protocol: opening runs a command, reading pages a
/// pinned snapshot or parks on the change stream, closing returns the
/// handle's pinned bytes.
pub(crate) struct StateProtocol {
    state: Weak<State>,
}

impl HandleProtocol for StateProtocol {
    type Handle = Pinned;

    fn open(&self, cx: HandleCx, request: Value) -> DetachedFuture<Opened<Pinned>> {
        let state = self.state.clone();
        // All work happens when the future is polled; the command has no
        // await point, so it commits (or not) in a single poll.
        Box::pin(async move {
            match state.upgrade() {
                Some(state) => state.open(cx, request),
                None => Err(Error::cancelled("state closed")),
            }
        })
    }

    fn read(&self, handle: Arc<Pinned>, sub: Path) -> DetachedFuture<Option<Record>> {
        let state = self.state.clone();
        Box::pin(async move {
            match state.upgrade() {
                Some(state) => state.read_handle(&handle, &sub).await,
                None => Ok(None),
            }
        })
    }

    fn handle_type(&self) -> &str {
        "state-handle"
    }

    fn write(&self, _handle: Arc<Pinned>, sub: Path, _data: Record) -> DetachedFuture<Path> {
        Box::pin(async move {
            Err(Error::permission_denied(format!(
                "state handles are read only (write Null to the handle to release it): {sub}"
            )))
        })
    }

    fn close(&self, handle: Arc<Pinned>) {
        if let Some(state) = self.state.upgrade() {
            let mut inner = state.lock();
            inner.snapshot_bytes = inner.snapshot_bytes.saturating_sub(handle.snapshot_bytes);
            drop(inner);
            state.gate.notify();
        }
    }
}

fn parse_relative(s: &str) -> Result<Path, Fault> {
    Path::parse(s).map_err(|_| invalid("invalid relative path"))
}

/// A snapshot, observe or watch command, as [`State::prepare_read`] takes it.
struct ReadSpec {
    /// Prefix relative to the view's base.
    relative: String,
    limits: ReadLimits,
    /// Pin the subtree's nodes (snapshot/observe) or not (watch).
    snapshot: bool,
    /// The change cursor, for observe and watch.
    after: Option<Token>,
}

struct Prepared {
    descriptor: Descriptor,
    prefix: Path,
    nodes: Vec<SizedNode>,
    bytes: usize,
    limits: ReadLimits,
    commit: Option<(Option<Value>, History)>,
}

#[cfg(test)]
#[path = "provider_tests.rs"]
mod tests;
