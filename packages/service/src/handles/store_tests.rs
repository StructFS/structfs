use super::*;
use crate::handles::gate::Gate;
use structfs_core_store::path;

/// A minimal append-only log with an atomic "items plus terminal status"
/// read, enough to exercise parked reads through the store.
#[derive(Default)]
struct Log {
    state: Mutex<(Vec<Value>, bool)>,
    gate: Gate,
}

impl Log {
    fn push(&self, value: Value) {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .0
            .push(value);
        self.gate.notify();
    }

    fn finish(&self) {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
        self.gate.notify();
    }

    fn is_done(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).1
    }

    /// Park until there are events past `seq` or the log is finished,
    /// then return them together with the terminal status.
    async fn read_from(&self, seq: u64, cancel: &CancelToken) -> Result<Value, Error> {
        self.gate
            .wait_until_cancellable(cancel, || {
                let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let (events, done) = &*state;
                if (events.len() as u64) <= seq && !*done {
                    return None;
                }
                let start = (seq as usize).min(events.len());
                let mut map = BTreeMap::new();
                map.insert("items".to_string(), Value::Array(events[start..].to_vec()));
                map.insert("next".to_string(), Value::Integer(events.len() as i64));
                map.insert(
                    "status".to_string(),
                    Value::from(if *done { "done" } else { "open" }),
                );
                Some(Value::Map(map))
            })
            .await
            .map_err(|c| c.into_error("stream handle released"))
    }
}

/// Test protocol: each handle is an event log. Writes to `push` append,
/// reads of `events/from/{n}` are atomic tail reads, reads of `status`
/// return open/done, writes to `done` finish the log. A request of `"bad"`
/// opens a fault instead of a handle; `"admit"` admits explicitly (charging
/// nothing) before the handle exists; `"fail"` admits and then fails.
struct StreamProtocol;

struct StreamHandle {
    log: Log,
    cancel: CancelToken,
}

impl HandleProtocol for StreamProtocol {
    type Handle = StreamHandle;

    fn open(&self, cx: HandleCx, request: Value) -> DetachedFuture<Opened<Self::Handle>> {
        Box::pin(async move {
            if request == Value::from("bad") {
                return Ok(Opened::Fault(Value::from("refused")));
            }
            if request == Value::from("admit") || request == Value::from("fail") {
                cx.admit(0)?;
                assert!(cx.admit(0).is_err(), "double admission is refused");
            }
            if request == Value::from("fail") {
                return Err(Error::invalid_argument("failed after admission"));
            }
            Ok(Opened::Handle(StreamHandle {
                log: Log::default(),
                cancel: cx.cancel,
            }))
        })
    }

    fn read(&self, handle: Arc<Self::Handle>, sub: Path) -> DetachedFuture<Option<Record>> {
        Box::pin(async move {
            if sub.len() == 3 && &sub[0] == "events" && &sub[1] == "from" {
                let seq: u64 = sub[2]
                    .parse()
                    .map_err(|_| Error::invalid_argument("bad cursor"))?;
                let page = handle.log.read_from(seq, &handle.cancel).await?;
                return Ok(Some(Record::parsed(page)));
            }
            if sub.len() == 1 && &sub[0] == "status" {
                let status = if handle.log.is_done() { "done" } else { "open" };
                return Ok(Some(Record::parsed(Value::from(status))));
            }
            Ok(Some(Record::parsed(Value::from("handle"))))
        })
    }

    fn write(&self, handle: Arc<Self::Handle>, sub: Path, data: Record) -> DetachedFuture<Path> {
        Box::pin(async move {
            if sub.len() == 1 && &sub[0] == "push" {
                let value = data.into_value(&NoCodec)?;
                handle.log.push(value);
                return Ok(sub);
            }
            if sub.len() == 1 && &sub[0] == "done" {
                handle.log.finish();
                return Ok(sub);
            }
            Err(Error::store("stream", "write", "unknown sub-path"))
        })
    }

    fn close(&self, handle: Arc<Self::Handle>) {
        handle.log.finish();
    }
}

fn store() -> HandleStore<StreamProtocol> {
    HandleStore::new(StreamProtocol)
}

fn configured(config: HandleConfig) -> HandleStore<StreamProtocol> {
    HandleStore::with_config(StreamProtocol, config)
}

fn parsed(v: impl Into<Value>) -> Record {
    Record::parsed(v.into())
}

fn slots(s: &HandleStore<StreamProtocol>) -> usize {
    s.inner.lock().slots.len()
}

fn as_(scope: u64) -> Caller {
    Caller::new(Principal::new(scope))
}

async fn open_as(s: &HandleStore<StreamProtocol>, caller: &Caller, request: &str) -> Path {
    s.write_as(caller, &path!(""), parsed(request))
        .await
        .unwrap()
}

#[tokio::test]
async fn passes_conformance() {
    let mut store = store();
    crate::handles::conformance::check_handle_conventions(&mut store, Value::from("request")).await;
    let mut random = configured(HandleConfig::default().with_random_ids());
    crate::handles::conformance::check_handle_conventions(&mut random, Value::from("request"))
        .await;
}

#[tokio::test]
async fn mint_returns_handle_path() {
    let mut s = store();
    let path = s.write_detached(&path!(""), parsed("req")).await.unwrap();
    assert_eq!(path.to_string(), "outstanding/0");

    let second = s.write_detached(&path!(""), parsed("req")).await.unwrap();
    assert_eq!(second.to_string(), "outstanding/1");
}

#[tokio::test]
async fn overwrite_is_conflict_and_unknown_overwrite_is_not_found() {
    let mut s = store();
    let path = s.write_detached(&path!(""), parsed("r")).await.unwrap();
    let err = s
        .write_detached(&path, parsed("clobber"))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Conflict { .. }));
    let err = s
        .write_detached(&path!("outstanding/99"), parsed("clobber"))
        .await
        .unwrap_err();
    assert!(err.is_not_found());
}

#[tokio::test]
async fn write_result_is_in_caller_namespace() {
    let mut s = store();
    let path = s.write_detached(&path!(""), parsed("r")).await.unwrap();
    let result = s
        .write_detached(&path.join(&path!("push")), parsed(1i64))
        .await
        .unwrap();
    assert_eq!(result.to_string(), format!("{}/push", path));
}

#[tokio::test]
async fn tail_read_through_store() {
    let mut s = store();
    let handle = s.write_detached(&path!(""), parsed("r")).await.unwrap();
    s.write_detached(&handle.join(&path!("push")), parsed(1i64))
        .await
        .unwrap();
    s.write_detached(&handle.join(&path!("done")), parsed(Value::Null))
        .await
        .unwrap();

    let record = s
        .read_detached(&handle.join(&path!("events/from/0")))
        .await
        .unwrap()
        .unwrap();
    let map = match record.as_value().unwrap() {
        Value::Map(m) => m.clone(),
        _ => panic!("expected envelope"),
    };
    assert_eq!(map.get("status"), Some(&Value::from("done")));
    assert!(matches!(map.get("items"), Some(Value::Array(a)) if a.len() == 1));
}

#[tokio::test]
async fn release_cancels_parked_reads() {
    let mut s = store();
    let handle = s.write_detached(&path!(""), parsed("r")).await.unwrap();

    // Park a tail read with no events.
    let mut reader = s.clone();
    let tail_path = handle.join(&path!("events/from/0"));
    let parked = tokio::spawn(async move { reader.read_detached(&tail_path).await });
    tokio::task::yield_now().await;

    // Release the handle: the parked read must fail with Cancelled.
    s.write_detached(&handle, parsed(Value::Null))
        .await
        .unwrap();
    let err = parked.await.unwrap().unwrap_err();
    assert!(err.is_cancelled());

    // Post-release reads see absence.
    assert!(s.read_detached(&handle).await.unwrap().is_none());
}

#[tokio::test]
async fn dropping_the_store_releases_live_handles() {
    let s = store();
    let handle_path = {
        let mut s = s.clone();
        s.write_detached(&path!(""), parsed("r")).await.unwrap()
    };

    // Detached futures don't hold the store: create the read future,
    // drop every store clone, and the parked read must cancel.
    let tail = handle_path.join(&path!("events/from/0"));
    let fut = {
        let mut reader = s.clone();
        reader.read_detached(&tail)
    };
    let parked = tokio::spawn(fut);
    tokio::task::yield_now().await;
    drop(s);

    let err = tokio::time::timeout(std::time::Duration::from_secs(5), parked)
        .await
        .expect("parked read never resolved after store drop")
        .unwrap()
        .unwrap_err();
    assert!(err.is_cancelled());
}

#[tokio::test]
async fn abandoned_release_future_still_releases_without_a_tombstone() {
    // Unsupervised cleanup finishes inside `close`, so the release takes
    // effect when the Null write is issued — even if its future is dropped
    // before the first poll — and leaves nothing behind in the table.
    let mut s = store();
    let handle = s.write_detached(&path!(""), parsed("r")).await.unwrap();
    assert_eq!(slots(&s), 1);

    let kept = s.get_handle(0).unwrap();
    drop(s.write_detached(&handle, parsed(Value::Null)));
    assert_eq!(s.live_handles(), 0);
    assert!(kept.log.is_done(), "close ran");
    assert_eq!(slots(&s), 0, "no tombstone");

    let next = s.write_detached(&path!(""), parsed("r2")).await.unwrap();
    assert_eq!(slots(&s), 1);
    assert_eq!(next.to_string(), "outstanding/1");
}

#[tokio::test]
async fn externally_cancelled_handles_are_closed_and_reaped() {
    // A protocol may share the store's token with something that cancels it
    // on its own schedule. No Null write ever arrives for such a handle, so
    // the sweep must run `close` itself and reclaim the entry.
    let mut s = store();
    let path = s.write_detached(&path!(""), parsed("r")).await.unwrap();
    let handle = s.get_handle(0).unwrap();
    handle.cancel.cancel();
    assert_eq!(s.live_handles(), 0);
    assert!(s.read_detached(&path).await.unwrap().is_none());
    assert!(!handle.log.is_done(), "close has not run yet");

    s.write_detached(&path!(""), parsed("r2")).await.unwrap();
    assert!(handle.log.is_done(), "the sweep ran the protocol's close");
    let table = s.inner.lock();
    assert_eq!(table.slots.len(), 1);
    assert!(!table.slots.contains_key(&0));
}

#[tokio::test]
async fn release_is_idempotent() {
    let mut s = store();
    let handle = s.write_detached(&path!(""), parsed("r")).await.unwrap();
    s.write_detached(&handle, parsed(Value::Null))
        .await
        .unwrap();
    // Second release of the same handle is a no-op, not an error.
    s.write_detached(&handle, parsed(Value::Null))
        .await
        .unwrap();
    // Releasing a handle that never existed is also fine.
    s.write_detached(&path!("outstanding/999"), parsed(Value::Null))
        .await
        .unwrap();
}

#[tokio::test]
async fn listing_tracks_live_handles() {
    let mut s = store();
    let a = s.write_detached(&path!(""), parsed("a")).await.unwrap();
    let _b = s.write_detached(&path!(""), parsed("b")).await.unwrap();

    let listing = s
        .read_detached(&path!("outstanding"))
        .await
        .unwrap()
        .unwrap();
    let items = match listing.as_value().unwrap() {
        Value::Map(m) => match m.get("items").unwrap() {
            Value::Array(a) => a.len(),
            _ => panic!(),
        },
        _ => panic!(),
    };
    assert_eq!(items, 2);

    s.write_detached(&a, parsed(Value::Null)).await.unwrap();
    assert_eq!(s.live_handles(), 1);
}

#[tokio::test]
async fn unknown_paths_absent() {
    let mut s = store();
    assert!(s
        .read_detached(&path!("outstanding/42"))
        .await
        .unwrap()
        .is_none());
    assert!(s
        .read_detached(&path!("something/else"))
        .await
        .unwrap()
        .is_none());
    let err = s
        .write_detached(&path!("outstanding/42/push"), parsed(1i64))
        .await
        .unwrap_err();
    assert!(err.is_not_found());
    let err = s
        .write_detached(&path!("elsewhere"), parsed(1i64))
        .await
        .unwrap_err();
    assert!(err.is_not_found());
}

#[test]
fn handle_path_component_is_valid() {
    let p = HandleStore::<StreamProtocol>::handle_path(7);
    assert_eq!(p.to_string(), "outstanding/7");
}

#[tokio::test]
async fn handles_answer_only_to_their_principal() {
    let s = store();
    let (me, other) = (as_(1), as_(2));
    let mine = open_as(&s, &me, "r").await;
    // Another principal sees absence: reads, sub-path writes, overwrites.
    assert!(s.read_as(&other, &mine).await.unwrap().is_none());
    assert!(s
        .write_as(&other, &mine.join(&path!("push")), parsed(1i64))
        .await
        .unwrap_err()
        .is_not_found());
    assert!(s
        .write_as(&other, &mine, parsed("clobber"))
        .await
        .unwrap_err()
        .is_not_found());
    // A foreign release is a silent no-op that changes nothing.
    s.write_as(&other, &mine, parsed(Value::Null))
        .await
        .unwrap();
    assert!(s.read_as(&me, &mine).await.unwrap().is_some());
    assert!(s.handle_for(&me.principal, 0).is_some());
    assert!(s.handle_for(&other.principal, 0).is_none());
    // Listings are per principal too.
    let listing = |caller: Caller| {
        let s = s.clone();
        async move {
            let record = s.read_as(&caller, &path!("")).await.unwrap().unwrap();
            match record.as_value().unwrap() {
                Value::Map(m) => m["items"].clone(),
                _ => panic!(),
            }
        }
    };
    assert_eq!(listing(other.clone()).await, Value::Array(vec![]));
    assert_eq!(
        listing(me.clone()).await,
        Value::Array(vec![Value::from(mine.to_string())])
    );
    // Owner-bound callers in the same scope are distinct principals.
    let bound = Caller::new(Principal::new(1).with_owner(9));
    assert!(s.read_as(&bound, &mine).await.unwrap().is_none());
    s.write_as(&me, &mine, parsed(Value::Null)).await.unwrap();
    assert!(s.read_as(&me, &mine).await.unwrap().is_none());
}

#[tokio::test]
async fn budgets_are_per_principal_and_global() {
    let s = configured(HandleConfig::default().with_handles(2).with_max_handles(3));
    let (greedy, me, third) = (as_(1), as_(2), as_(3));
    let first = open_as(&s, &greedy, "r").await;
    open_as(&s, &greedy, "r").await;
    // The greedy principal is refused once it holds its own budget...
    assert!(matches!(
        s.write_as(&greedy, &path!(""), parsed("r")).await,
        Err(Error::Overloaded { .. })
    ));
    // ...while another principal still gets a handle.
    open_as(&s, &me, "r").await;
    // The global ceiling bounds the sum across principals.
    assert!(matches!(
        s.write_as(&third, &path!(""), parsed("r")).await,
        Err(Error::Overloaded { .. })
    ));
    // Refused opens leave nothing behind, and a release frees a slot.
    assert_eq!(slots(&s), 3);
    s.write_as(&greedy, &first, parsed(Value::Null))
        .await
        .unwrap();
    open_as(&s, &third, "r").await;
}

#[tokio::test]
async fn faults_are_readable_values_that_take_no_handle_slot() {
    let s = configured(HandleConfig::default().with_handles(1).with_faults(2));
    let (me, other) = (as_(1), as_(2));
    let fault = open_as(&s, &me, "bad").await;
    for sub in [path!(""), path!("status"), path!("events/from/0")] {
        // Readable repeatably, at any sub-path, by its principal only.
        let record = s.read_as(&me, &fault.join(&sub)).await.unwrap().unwrap();
        assert_eq!(record.as_value(), Some(&Value::from("refused")));
        assert!(s
            .read_as(&other, &fault.join(&sub))
            .await
            .unwrap()
            .is_none());
    }
    // Faults cannot be overwritten or written below.
    assert!(matches!(
        s.write_as(&me, &fault, parsed("x")).await,
        Err(Error::Conflict { .. })
    ));
    assert!(s
        .write_as(&me, &fault.join(&path!("push")), parsed(1i64))
        .await
        .unwrap_err()
        .is_not_found());
    // Many faults do not consume the single handle slot.
    for _ in 0..8 {
        open_as(&s, &me, "bad").await;
    }
    assert_eq!(s.inner.lock().faults.count_for(&me.principal), 2);
    let handle = open_as(&s, &me, "r").await;
    assert!(s.read_as(&me, &handle).await.unwrap().is_some());
    // The first fault was evicted by the principal's own later faults, and
    // a foreign principal's release of a live fault changes nothing.
    assert!(s.read_as(&me, &fault).await.unwrap().is_none());
    let latest = open_as(&s, &me, "bad").await;
    s.write_as(&other, &latest, parsed(Value::Null))
        .await
        .unwrap();
    assert!(s.read_as(&me, &latest).await.unwrap().is_some());
    s.write_as(&me, &latest, parsed(Value::Null)).await.unwrap();
    assert!(s.read_as(&me, &latest).await.unwrap().is_none());
}

#[tokio::test]
async fn random_ids_are_unguessable_decimal_u64s() {
    let s = configured(HandleConfig::default().with_random_ids());
    let a = open_as(&s, &Caller::default(), "r").await;
    let b = open_as(&s, &Caller::default(), "bad").await;
    let a: u64 = a[1].parse().unwrap();
    let b: u64 = b[1].parse().unwrap();
    assert_ne!(a.wrapping_add(1), b, "ids are not a counter");
    assert_ne!(a, b);
}

#[tokio::test]
async fn explicit_admission_and_failed_opens_leave_no_slot() {
    let s = configured(HandleConfig::default().with_handles(1));
    let me = as_(1);
    assert!(matches!(
        s.write_as(&me, &path!(""), parsed("fail")).await,
        Err(Error::InvalidArgument { .. })
    ));
    assert_eq!(slots(&s), 0);
    let admitted = open_as(&s, &me, "admit").await;
    assert!(s.read_as(&me, &admitted).await.unwrap().is_some());
}

#[tokio::test]
async fn abandoned_open_frees_its_admitted_slot() {
    struct Stalled;
    impl HandleProtocol for Stalled {
        type Handle = ();
        fn open(&self, cx: HandleCx, _: Value) -> DetachedFuture<Opened<()>> {
            Box::pin(async move {
                cx.admit(0)?;
                std::future::pending::<()>().await;
                Ok(Opened::Handle(()))
            })
        }
        fn read(&self, _: Arc<()>, _: Path) -> DetachedFuture<Option<Record>> {
            Box::pin(async { Ok(None) })
        }
        fn write(&self, _: Arc<()>, sub: Path, _: Record) -> DetachedFuture<Path> {
            Box::pin(async move { Ok(sub) })
        }
    }
    let mut s = HandleStore::with_config(Stalled, HandleConfig::default().with_handles(1));
    // An unpolled open does nothing at all.
    drop(s.write_detached(&path!(""), parsed("r")));
    assert!(s.inner.lock().slots.is_empty());
    // A polled-then-abandoned open gives its admitted slot back.
    let opening = s.write_detached(&path!(""), parsed("r"));
    let _ = tokio::time::timeout(std::time::Duration::from_millis(10), opening).await;
    assert!(s.inner.lock().slots.is_empty());
}

#[tokio::test]
async fn close_releases_everything_and_refuses_new_opens() {
    let mut s = store();
    let handle = s.write_detached(&path!(""), parsed("r")).await.unwrap();
    let fault = s.write_detached(&path!(""), parsed("bad")).await.unwrap();
    let kept = s.get_handle(0).unwrap();
    s.close();
    assert!(kept.log.is_done());
    assert!(s.read_detached(&handle).await.unwrap().is_none());
    assert!(s.read_detached(&fault).await.unwrap().is_none());
    assert!(s
        .write_detached(&path!(""), parsed("r"))
        .await
        .unwrap_err()
        .is_cancelled());
}

#[cfg(feature = "runtime")]
mod runtime {
    use super::*;
    use crate::{CallContext, CleanupSupervisor, OwnerLimits, Service};
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn handles_and_faults_age_out() {
        let s = configured(
            HandleConfig::default()
                .with_handles(1)
                .with_max_age(Duration::from_secs(2)),
        );
        let me = as_(1);
        let handle = open_as(&s, &me, "r").await;
        let fault = open_as(&s, &me, "bad").await;
        let kept = s.get_handle(0).unwrap();
        tokio::time::advance(Duration::from_secs(3)).await;
        assert!(s.read_as(&me, &handle).await.unwrap().is_none());
        assert!(s.read_as(&me, &fault).await.unwrap().is_none());
        // The expired handle no longer holds the principal's only slot, and
        // the next open's sweep closes it.
        open_as(&s, &me, "r").await;
        assert!(kept.log.is_done());
    }

    #[tokio::test]
    async fn owner_bound_calls_are_distinct_principals_and_supervised() {
        let supervisor = CleanupSupervisor::new(4).unwrap();
        let a = supervisor.owner(OwnerLimits::default()).unwrap();
        let b = supervisor.owner(OwnerLimits::default()).unwrap();
        let store = Arc::new(store());
        let routed = crate::Router::shared(vec![crate::Mount::new(
            path!(""),
            path!(""),
            store.clone() as Arc<dyn Service>,
            Arc::new(crate::BudgetAdmission::new(
                crate::CallBudget::<String>::shared(crate::CallLimits::default()),
                "handles",
            )),
        )])
        .unwrap()
        .client();
        let (client_a, client_b) = (routed.owned_by(&a.handle()), routed.owned_by(&b.handle()));
        let handle = client_a.write(&path!(""), parsed("r")).await.unwrap();
        assert!(client_a.read(&handle).await.unwrap().is_some());
        assert!(client_b.read(&handle).await.unwrap().is_none());
        assert!(routed.read(&handle).await.unwrap().is_none());
        // Closing the opener's owner releases (and closes) its handle.
        let kept = store.get_handle(0).unwrap();
        assert!(a.join(Duration::from_secs(1)).await.is_quiescent());
        assert!(kept.log.is_done());
        assert_eq!(store.live_handles(), 0);
        drop(b);
    }

    #[tokio::test]
    async fn call_context_reaches_open() {
        struct Echo;
        impl HandleProtocol for Echo {
            type Handle = u64;
            fn open(&self, cx: HandleCx, _: Value) -> DetachedFuture<Opened<u64>> {
                let id = cx.caller.call().map_or(0, |c| c.request_id);
                let granted = cx.caller.grant::<&'static str>().copied();
                Box::pin(async move {
                    assert_eq!(granted, Some("view"));
                    Ok(Opened::Handle(id))
                })
            }
            fn read(&self, h: Arc<u64>, _: Path) -> DetachedFuture<Option<Record>> {
                Box::pin(async move { Ok(Some(Record::parsed(Value::Unsigned(*h)))) })
            }
            fn write(&self, _: Arc<u64>, sub: Path, _: Record) -> DetachedFuture<Path> {
                Box::pin(async move { Ok(sub) })
            }
        }
        let s = HandleStore::new(Echo);
        let call = CallContext::default();
        let request_id = call.request_id;
        let caller = Caller::from_call(5, call).with_grant(Arc::new("view"));
        let handle = s
            .write_as(&caller, &path!(""), parsed(Value::Null))
            .await
            .unwrap();
        let record = s.read_as(&caller, &handle).await.unwrap().unwrap();
        assert_eq!(record.as_value(), Some(&Value::Unsigned(request_id)));
    }

    #[tokio::test]
    async fn open_abandoned_after_admission_is_finished_closed_and_joined_by_the_owner() {
        let supervisor = CleanupSupervisor::new(1).unwrap();
        let owner = supervisor.owner(OwnerLimits::default()).unwrap();
        let counts = Counts::default();
        let proceed = Arc::new(tokio::sync::Notify::new());
        let mut s = HandleStore::with_config(
            Counting {
                counts: counts.clone(),
                gate: Some(proceed.clone()),
            },
            HandleConfig::default().with_owner(owner.handle()),
        );
        // Poll the open until it has admitted and parked, then abandon it.
        let mut minting = s.write_detached(&path!(""), parsed("r"));
        std::future::poll_fn(|cx| {
            assert!(minting.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(counts.admitted(), 1);
        drop(minting);
        assert!(s.inner.lock().slots.is_empty(), "the id is freed");
        assert_eq!(counts.closes(), 0, "the open has not finished yet");
        assert!(!owner.handle().report().remaining.is_empty());
        // The owner finishes the open, then closes and joins its handle.
        proceed.notify_one();
        assert!(owner.join(Duration::from_secs(1)).await.is_quiescent());
        assert_eq!((counts.closes(), counts.joins()), (1, 1));
        assert_eq!(s.live_handles(), 0);
    }
}

#[cfg(feature = "runtime")]
#[tokio::test]
async fn an_open_that_panics_after_admission_is_not_handed_to_the_owner() {
    struct Panicking;
    impl HandleProtocol for Panicking {
        type Handle = ();
        fn open(&self, cx: HandleCx, _: Value) -> DetachedFuture<Opened<()>> {
            Box::pin(async move {
                cx.admit(0)?;
                panic!("injected open panic");
            })
        }
        fn read(&self, _: Arc<()>, _: Path) -> DetachedFuture<Option<Record>> {
            Box::pin(async { Ok(None) })
        }
        fn write(&self, _: Arc<()>, sub: Path, _: Record) -> DetachedFuture<Path> {
            Box::pin(async move { Ok(sub) })
        }
    }
    let supervisor = crate::CleanupSupervisor::new(1).unwrap();
    let owner = supervisor.owner(crate::OwnerLimits::default()).unwrap();
    let mut s = HandleStore::with_config(
        Panicking,
        HandleConfig::default().with_owner(owner.handle()),
    );
    let minting = tokio::spawn(s.write_detached(&path!(""), parsed("r")));
    assert!(minting.await.unwrap_err().is_panic());
    // The panicked future was discarded, not repolled by the owner's cleanup
    // (which would fail with "resumed after panicking"), and the id is freed.
    let report = owner.join(std::time::Duration::from_secs(1)).await;
    assert!(report.is_quiescent());
    assert_eq!(report.failures, 0);
    assert!(s.inner.lock().slots.is_empty());
}

/// Close/join counters for [`Counting`].
#[derive(Clone, Default)]
struct Counts(Arc<[std::sync::atomic::AtomicUsize; 3]>);

impl Counts {
    fn bump(&self, i: usize) {
        self.0[i].fetch_add(1, Ordering::SeqCst);
    }
    fn admitted(&self) -> usize {
        self.0[0].load(Ordering::SeqCst)
    }
    fn closes(&self) -> usize {
        self.0[1].load(Ordering::SeqCst)
    }
    fn joins(&self) -> usize {
        self.0[2].load(Ordering::SeqCst)
    }
}

/// Opens `()` handles, counting admissions, closes and joins. With a gate,
/// the open admits explicitly and then parks until the gate is notified.
struct Counting {
    counts: Counts,
    gate: Option<Arc<tokio::sync::Notify>>,
}

impl HandleProtocol for Counting {
    type Handle = ();
    fn open(&self, cx: HandleCx, _: Value) -> DetachedFuture<Opened<()>> {
        let counts = self.counts.clone();
        let gate = self.gate.clone();
        Box::pin(async move {
            if let Some(gate) = gate {
                cx.admit(0)?;
                counts.bump(0);
                gate.notified().await;
            }
            Ok(Opened::Handle(()))
        })
    }
    fn read(&self, _: Arc<()>, _: Path) -> DetachedFuture<Option<Record>> {
        Box::pin(async { Ok(None) })
    }
    fn write(&self, _: Arc<()>, sub: Path, _: Record) -> DetachedFuture<Path> {
        Box::pin(async move { Ok(sub) })
    }
    fn close(&self, _: Arc<()>) {
        self.counts.bump(1);
    }
    fn join(&self, _: Arc<()>) -> DetachedFuture<()> {
        let counts = self.counts.clone();
        Box::pin(async move {
            counts.bump(2);
            Ok(())
        })
    }
}

#[tokio::test]
async fn refused_implicit_admission_closes_and_joins_the_opened_handle() {
    let counts = Counts::default();
    let s = HandleStore::with_config(
        Counting {
            counts: counts.clone(),
            gate: None,
        },
        HandleConfig::default().with_handles(0),
    );
    assert!(matches!(
        s.write_as(&Caller::default(), &path!(""), parsed("r"))
            .await,
        Err(Error::Overloaded { .. })
    ));
    assert_eq!((counts.closes(), counts.joins()), (1, 1));
    assert_eq!(counts.admitted(), 0, "admitted implicitly, by the store");
    assert!(s.inner.lock().slots.is_empty());
}

#[cfg(feature = "runtime")]
#[tokio::test(start_paused = true)]
async fn reading_an_aged_out_handle_closes_it() {
    let counts = Counts::default();
    let s = HandleStore::with_config(
        Counting {
            counts: counts.clone(),
            gate: None,
        },
        HandleConfig::default().with_max_age(std::time::Duration::from_secs(1)),
    );
    let handle = s
        .write_as(&Caller::default(), &path!(""), parsed("r"))
        .await
        .unwrap();
    tokio::time::advance(std::time::Duration::from_secs(2)).await;
    assert!(s
        .read_as(&Caller::default(), &handle)
        .await
        .unwrap()
        .is_none());
    assert_eq!(counts.closes(), 1, "the read reaped it");
    assert!(s.inner.lock().slots.is_empty());
}
