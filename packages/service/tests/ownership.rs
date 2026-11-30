#![cfg(feature = "runtime")]
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use structfs_core_store::{
    path, DetachedFuture, DetachedReader, DetachedWriter, Error, MemoryStore, Path, Record, Value,
};
use structfs_service::handles::{
    CancelToken, HandleConfig, HandleCx, HandleProtocol, HandleStore, Opened,
};
use structfs_service::*;
const WAIT: Duration = Duration::from_secs(2);
fn mount(service: Arc<dyn Service>, budget: Arc<CallBudget>) -> Mount {
    Mount::new(
        path!("svc"),
        path!(""),
        service,
        Arc::new(BudgetAdmission::new(budget, "svc")),
    )
}
#[tokio::test]
async fn owner_drop_closes_admission_and_supervisor_joins_cleanup_once() {
    let supervisor = CleanupSupervisor::new(1).unwrap();
    let owner = supervisor.owner(OwnerLimits::default()).unwrap();
    let handle = owner.handle();
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let (send, recv) = tokio::sync::oneshot::channel();
    let registration = handle
        .register(ResourceKind::Registration, 4, move || async move {
            c.fetch_add(1, Ordering::SeqCst);
            recv.await.unwrap();
            Ok(())
        })
        .unwrap();
    drop(owner);
    assert!(handle.track(ResourceKind::Task, 0).is_err());
    assert!(supervisor.owner(OwnerLimits::default()).is_err());
    registration.close();
    let report = supervisor.join(Duration::ZERO).await;
    assert!(!report[0].is_quiescent());
    assert_eq!(report[0].remaining[0].bytes, 4);
    send.send(()).unwrap();
    let report = supervisor.join(WAIT).await;
    assert!(report[0].is_quiescent());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(supervisor.owner(OwnerLimits::default()).is_err());
}
#[tokio::test]
async fn bounded_resources_and_children_do_not_cancel_unrelated_owners() {
    let supervisor = CleanupSupervisor::new(4).unwrap();
    let parent = supervisor
        .owner(
            OwnerLimits::default()
                .with_resources(1)
                .with_retained_bytes(4),
        )
        .unwrap();
    let child = parent
        .handle()
        .child(&supervisor, OwnerLimits::default())
        .unwrap();
    let independent = supervisor.owner(OwnerLimits::default()).unwrap();
    let task = child
        .handle()
        .spawn(|cancel| async move {
            cancel.cancelled().await;
            Ok(())
        })
        .unwrap();
    assert!(parent.handle().track(ResourceKind::Provider, 0).is_err());
    parent.close();
    assert!(child.handle().track(ResourceKind::Provider, 0).is_err());
    assert!(parent.join(WAIT).await.is_quiescent());
    assert!(child
        .handle()
        .report()
        .remaining
        .iter()
        .all(|r| r.id != task));
    assert!(independent.handle().ensure_open().is_ok());
    let retained = independent
        .handle()
        .track(ResourceKind::Retained, 4)
        .unwrap();
    assert!(!independent.join(Duration::ZERO).await.is_quiescent());
    drop(retained);
    assert!(independent.join(WAIT).await.is_quiescent());
}
#[tokio::test]
async fn task_panics_and_failed_cleanup_are_reported_until_reconciled() {
    let supervisor = CleanupSupervisor::new(1).unwrap();
    let owner = supervisor.owner(OwnerLimits::default()).unwrap();
    let handle = owner.handle();
    let task = handle
        .spawn(|_| async {
            panic!("provider panic");
            #[allow(unreachable_code)]
            Ok(())
        })
        .unwrap();
    let cleanup = handle
        .register(ResourceKind::Registration, 7, || async {
            Err(Error::store("test", "release", "unknown outcome"))
        })
        .unwrap();
    owner.close();
    tokio::time::timeout(WAIT, async {
        while handle.report().failures != 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let report = owner.join(Duration::ZERO).await;
    assert!(!report.is_quiescent());
    assert_eq!(report.remaining.len(), 2);
    assert!(report.remaining.iter().all(|r| r.failed));
    handle.acknowledge_failure(task).unwrap();
    handle.acknowledge_failure(cleanup.id()).unwrap();
    assert!(owner.join(WAIT).await.is_quiescent());
    assert!(handle.acknowledge_failure(task).is_err());
}
#[tokio::test]
async fn revocation_applies_to_cloned_clients_and_replacement_mounts() {
    let supervisor = CleanupSupervisor::new(1).unwrap();
    let owner = supervisor.owner(OwnerLimits::default()).unwrap();
    let router = Router::shared(vec![]).unwrap();
    let budget = CallBudget::shared(CallLimits::default());
    let provider = Arc::new(ImmediateStore::new(MemoryStore::new()));
    let registration = router
        .register(&owner.handle(), mount(provider.clone(), budget.clone()))
        .unwrap();
    let client = router
        .client()
        .scoped(&path!("svc"), Permissions::READ_WRITE);
    client
        .write(&path!("x"), Record::parsed(1i64.into()))
        .await
        .unwrap();
    let clone = client.clone();
    registration.close();
    assert!(clone.read(&path!("x")).await.is_err());
    registration.join(WAIT).await;
    let replacement = router
        .register(&owner.handle(), mount(provider, budget.clone()))
        .unwrap();
    assert_ne!(registration.id(), replacement.id());
    drop(registration);
    assert!(clone.read(&path!("x")).await.unwrap().is_some());
    assert!(owner.join(WAIT).await.is_quiescent());
    assert!(clone.read(&path!("x")).await.is_err());
    assert_eq!(budget.usage().calls, 0);
}
struct Noncooperative {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}
impl Service for Noncooperative {
    fn call(&self, context: CallContext, _: Operation) -> DetachedFuture<Response> {
        let release = self.release.clone();
        let started = self.started.clone();
        let owner = context.owner().unwrap().clone();
        owner
            .spawn(move |_| async move {
                let _context = context;
                started.notify_one();
                release.notified().await;
                Ok(())
            })
            .unwrap();
        Box::pin(std::future::pending())
    }
}
#[tokio::test]
async fn abandoned_provider_work_stays_owned_and_charged_after_caller_returns() {
    let supervisor = CleanupSupervisor::new(1).unwrap();
    let owner = supervisor.owner(OwnerLimits::default()).unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let budget = CallBudget::shared(CallLimits::default());
    let client = Router::shared(vec![mount(
        owner.handle().service(Arc::new(Noncooperative {
            started: started.clone(),
            release: release.clone(),
        })),
        budget.clone(),
    )])
    .unwrap()
    .client();
    let call = tokio::spawn(async move { client.read(&path!("svc/x")).await });
    started.notified().await;
    call.abort();
    let _ = call.await;
    let report = owner.join(Duration::ZERO).await;
    assert_eq!(report.remaining.len(), 2); // provider reservation and supervised task
    assert_eq!(budget.usage().calls, 1);
    release.notify_one();
    assert!(owner.join(WAIT).await.is_quiescent());
    assert_eq!(budget.usage().calls, 0);
}
#[tokio::test]
async fn tail_backpressure_cursor_errors_terminal_pages_and_close() {
    let supervisor = CleanupSupervisor::new(1).unwrap();
    let owner = supervisor.owner(OwnerLimits::default()).unwrap();
    let tail = Arc::new(OwnedTail::new(&owner.handle(), 2, 4).unwrap());
    let cancel = CancelToken::new();
    assert_eq!(tail.push(vec![1, 2]).unwrap(), 0);
    assert_eq!(tail.push(vec![3, 4]).unwrap(), 1);
    assert!(matches!(tail.push(vec![5]), Err(Error::Overloaded { .. })));
    let first = tail.read(0, 1, &cancel).await.unwrap();
    assert_eq!(first.next, 1);
    assert!(!first.done);
    tail.acknowledge(1).unwrap();
    assert!(tail.read(0, 1, &cancel).await.is_err());
    assert!(tail.read(3, 1, &cancel).await.is_err());
    assert_eq!(tail.push(vec![5]).unwrap(), 2);
    tail.finish();
    assert!(!tail.read(1, 1, &cancel).await.unwrap().done);
    assert!(tail.read(2, 1, &cancel).await.unwrap().done);
    assert!(tail.push(vec![]).is_err());
    assert!(owner.join(WAIT).await.is_quiescent());
    assert!(tail.read(2, 1, &cancel).await.is_err());
}
#[tokio::test]
async fn owner_close_wakes_parked_tail_reader() {
    let supervisor = CleanupSupervisor::new(1).unwrap();
    let owner = supervisor.owner(OwnerLimits::default()).unwrap();
    let tail = Arc::new(OwnedTail::new(&owner.handle(), 1, 4).unwrap());
    let read = tokio::spawn(async move { tail.read(0, 1, &CancelToken::new()).await });
    assert!(owner.join(WAIT).await.is_quiescent());
    assert!(read.await.unwrap().is_err());
}

#[tokio::test]
async fn tail_argument_errors_are_invalid_argument_or_conflict_not_capacity() {
    let supervisor = CleanupSupervisor::new(1).unwrap();
    let owner = supervisor.owner(OwnerLimits::default()).unwrap();
    assert!(matches!(
        OwnedTail::new(&owner.handle(), 0, 4),
        Err(Error::InvalidArgument { .. })
    ));
    let tail = OwnedTail::new(&owner.handle(), 2, 4).unwrap();
    let cancel = CancelToken::new();
    assert!(matches!(
        tail.read(0, 0, &cancel).await,
        Err(Error::InvalidArgument { .. })
    ));
    // A well-formed cursor outside the retained range does not fit the
    // tail's state: Conflict, before and after the range moves.
    assert!(matches!(
        tail.read(9, 1, &cancel).await,
        Err(Error::Conflict { .. })
    ));
    assert!(matches!(tail.acknowledge(9), Err(Error::Conflict { .. })));
    tail.push(vec![1, 2, 3, 4]).unwrap();
    // Capacity stays capacity.
    assert!(matches!(tail.push(vec![5]), Err(Error::Overloaded { .. })));
    tail.acknowledge(1).unwrap();
    assert!(matches!(
        tail.read(0, 1, &cancel).await,
        Err(Error::Conflict { .. })
    ));
    assert!(matches!(tail.acknowledge(0), Err(Error::Conflict { .. })));
}

#[tokio::test]
async fn request_client_ownership_is_monotonic_and_does_not_revoke_shared_service() {
    let supervisor = CleanupSupervisor::new(3).unwrap();
    let service = supervisor.owner(OwnerLimits::default()).unwrap();
    let request = supervisor.owner(OwnerLimits::default()).unwrap();
    let unrelated = supervisor.owner(OwnerLimits::default()).unwrap();
    let router = Router::shared(vec![]).unwrap();
    let budget = CallBudget::shared(CallLimits::default());
    let _registration = router
        .register(
            &service.handle(),
            mount(
                Arc::new(ImmediateStore::new(MemoryStore::new())),
                budget.clone(),
            ),
        )
        .unwrap();
    let caller = router.client().owned_by(&request.handle());
    request.close();
    let attempted_escape = caller
        .owned_by(&unrelated.handle())
        .scoped(&path!("svc"), Permissions::READ_WRITE)
        .with_context(CallContext::default());
    assert!(attempted_escape
        .read(&path!("x"))
        .await
        .unwrap_err()
        .is_cancelled());
    assert_eq!(budget.metrics().admitted, 0);
    assert!(router
        .client()
        .owned_by(&unrelated.handle())
        .read(&path!("svc/x"))
        .await
        .is_ok());
    assert!(service.handle().ensure_open().is_ok());
    assert!(supervisor
        .join(WAIT)
        .await
        .iter()
        .all(CloseReport::is_quiescent));
}

#[tokio::test]
async fn abandoned_close_future_does_not_abandon_cleanup() {
    let supervisor = CleanupSupervisor::new(1).unwrap();
    let owner = supervisor.owner(OwnerLimits::default()).unwrap();
    let handle = owner.handle();
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = tokio::sync::oneshot::channel();
    let registration = handle
        .register(ResourceKind::Registration, 1, || async move {
            started.send(()).unwrap();
            wait.await.unwrap();
            Ok(())
        })
        .unwrap();
    let closing = tokio::spawn(async move { registration.join(WAIT).await });
    ready.await.unwrap();
    closing.abort();
    let _ = closing.await;
    assert_eq!(handle.report().remaining.len(), 1);
    release.send(()).unwrap();
    assert!(owner.join(WAIT).await.is_quiescent());
}

/// An asynchronous open of a remote resource, through the one owner-supervised
/// open path (`HandleStore` under an owner): it admits — registering cleanup
/// with the owner, charging `bytes` — before its effect, then waits for the
/// remote side to commit. `join` counts cleanups.
struct Allocating {
    bytes: usize,
    effects: Arc<AtomicUsize>,
    cleaned: Arc<AtomicUsize>,
    proceed: Arc<tokio::sync::Notify>,
}
impl HandleProtocol for Allocating {
    type Handle = u64;
    fn open(&self, cx: HandleCx, _: Value) -> DetachedFuture<Opened<u64>> {
        let (bytes, effects, proceed) = (self.bytes, self.effects.clone(), self.proceed.clone());
        Box::pin(async move {
            cx.admit(bytes)?;
            effects.fetch_add(1, Ordering::SeqCst);
            // Opening the remote handle has committed and cannot be interrupted.
            proceed.notified().await;
            Ok(Opened::Handle(42))
        })
    }
    fn read(&self, h: Arc<u64>, _: Path) -> DetachedFuture<Option<Record>> {
        Box::pin(async move { Ok(Some(Record::parsed(Value::Unsigned(*h)))) })
    }
    fn write(&self, _: Arc<u64>, sub: Path, _: Record) -> DetachedFuture<Path> {
        Box::pin(async move { Ok(sub) })
    }
    fn join(&self, _: Arc<u64>) -> DetachedFuture<()> {
        let cleaned = self.cleaned.clone();
        Box::pin(async move {
            cleaned.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
    }
}
fn allocating(owner: &OwnerHandle, bytes: usize) -> HandleStore<Allocating> {
    HandleStore::with_config(
        Allocating {
            bytes,
            effects: Arc::default(),
            cleaned: Arc::default(),
            proceed: Arc::default(),
        },
        HandleConfig::default().with_owner(owner.clone()),
    )
}

#[tokio::test]
async fn opening_a_handle_reserves_cleanup_before_dispatch_and_survives_lost_delivery() {
    let supervisor = CleanupSupervisor::new(1).unwrap();
    let owner = supervisor
        .owner(
            OwnerLimits::default()
                .with_resources(1)
                .with_retained_bytes(8),
        )
        .unwrap();
    let mut store = allocating(&owner.handle(), 8);
    let probe = store.clone();
    let probe = probe.protocol();
    let caller = tokio::spawn(store.write_detached(&path!(""), Record::parsed(Value::Null)));
    while probe.effects.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    // The registration holds the owner's only resource slot.
    assert!(owner.handle().track(ResourceKind::Task, 0).is_err());
    caller.abort();
    let _ = caller.await;
    let report = owner.join(Duration::ZERO).await;
    assert_eq!(report.remaining.len(), 1);
    assert_eq!(report.remaining[0].bytes, 8);
    assert_eq!(report.remaining[0].kind, ResourceKind::Handle);
    // The late reply lands with the owner, which joins what it opened.
    probe.proceed.notify_one();
    assert!(supervisor.join(WAIT).await[0].is_quiescent());
    assert_eq!(probe.cleaned.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn owned_open_rejects_before_effect_and_delivered_handles_are_revocable() {
    let supervisor = CleanupSupervisor::new(2).unwrap();
    let denied = supervisor
        .owner(
            OwnerLimits::default()
                .with_resources(0)
                .with_retained_bytes(0),
        )
        .unwrap();
    let mut store = allocating(&denied.handle(), 0);
    assert!(store
        .write_detached(&path!(""), Record::parsed(Value::Null))
        .await
        .is_err());
    assert_eq!(store.protocol().effects.load(Ordering::SeqCst), 0);
    let owner = supervisor.owner(OwnerLimits::default()).unwrap();
    let mut store = allocating(&owner.handle(), 0);
    store.protocol().proceed.notify_one();
    let handle = store
        .write_detached(&path!(""), Record::parsed(Value::Null))
        .await
        .unwrap();
    let read = store.read_detached(&handle).await.unwrap().unwrap();
    assert_eq!(read.as_value(), Some(&Value::Unsigned(42)));
    assert!(owner.join(WAIT).await.is_quiescent());
    assert_eq!(store.protocol().cleaned.load(Ordering::SeqCst), 1);
    assert!(store.read_detached(&handle).await.unwrap().is_none());
}

#[tokio::test]
async fn capacity_reclamation_preserves_unfinished_owners() {
    let supervisor = CleanupSupervisor::new(2).unwrap();
    let pending = supervisor.owner(OwnerLimits::default()).unwrap();
    let retained = pending.handle().track(ResourceKind::Task, 8).unwrap();
    let completed = supervisor.owner(OwnerLimits::default()).unwrap();
    assert!(completed.join(WAIT).await.is_quiescent());
    assert!(!pending.join(Duration::ZERO).await.is_quiescent());

    // Admission may reclaim completed scopes, but outstanding cleanup still
    // consumes one of the supervisor's two slots.
    let replacement = supervisor.owner(OwnerLimits::default()).unwrap();
    assert_eq!(supervisor.reports().len(), 2);
    assert!(supervisor.owner(OwnerLimits::default()).is_err());
    drop(retained);
    assert!(pending.join(WAIT).await.is_quiescent());
    let next = supervisor.owner(OwnerLimits::default()).unwrap();
    assert_eq!(supervisor.reports().len(), 2);
    assert!(replacement.join(WAIT).await.is_quiescent());
    assert!(next.join(WAIT).await.is_quiescent());
}

#[tokio::test]
async fn capacity_reclamation_preserves_unacknowledged_failures() {
    let supervisor = CleanupSupervisor::new(1).unwrap();
    let owner = supervisor.owner(OwnerLimits::default()).unwrap();
    let registration = owner
        .handle()
        .register(ResourceKind::Registration, 0, || async {
            Err(Error::conflict("cleanup failed"))
        })
        .unwrap();
    assert!(!owner.join(Duration::from_millis(20)).await.is_quiescent());
    assert!(supervisor.owner(OwnerLimits::default()).is_err());
    owner
        .handle()
        .acknowledge_failure(registration.id())
        .unwrap();
    assert!(supervisor.owner(OwnerLimits::default()).is_ok());
}

#[tokio::test]
async fn tail_batches_are_atomic_and_read_pages_bound_payload_bytes() {
    let supervisor = CleanupSupervisor::new(1).unwrap();
    let owner = supervisor.owner(OwnerLimits::default()).unwrap();
    let tail = OwnedTail::new(&owner.handle(), 3, 16).unwrap();
    assert_eq!(
        tail.push_batch(vec![b"one".to_vec(), b"two".to_vec()])
            .unwrap(),
        0..2
    );
    assert!(tail
        .push_batch(vec![b"third".to_vec(), b"fourth".to_vec()])
        .is_err());
    tail.finish();
    let page = tail
        .read_bounded(0, 3, 3, &CancelToken::new())
        .await
        .unwrap();
    assert_eq!(page.items, vec![b"one".to_vec()]);
    assert_eq!(page.next, 1);
    assert!(!page.done);
    let page = tail
        .read_bounded(1, 3, 3, &CancelToken::new())
        .await
        .unwrap();
    assert!(page.done);
    assert_eq!(page.next, 2);
    assert!(tail
        .read_bounded(0, 3, 2, &CancelToken::new())
        .await
        .is_err());
}
