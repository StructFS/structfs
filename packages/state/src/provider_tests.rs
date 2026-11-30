use super::*;
use crate::limits::counter;
use crate::view::View;
use structfs_core_store::path;
use structfs_service::{CallContext, CleanupSupervisor, Operation, Owner, OwnerLimits, Response};

fn set(path: &str, value: Value) -> Mutation {
    Mutation::Set {
        path: path.into(),
        value,
    }
}

async fn state_with(initial: Value, limits: StateLimits) -> (Owner, Arc<State>) {
    let supervisor = CleanupSupervisor::new(1).unwrap();
    let owner = supervisor
        .owner(OwnerLimits::default().with_resources(4096))
        .unwrap();
    let state = State::shared(&owner.handle(), Some(initial), limits).unwrap();
    // Keep the supervisor alive for the owner's lifetime.
    std::mem::forget(supervisor);
    (owner, state)
}
async fn state(limits: StateLimits) -> (Owner, Arc<State>) {
    state_with(Value::Map(BTreeMap::new()), limits).await
}

async fn try_submit(view: &Arc<dyn Service>, request: Request) -> Result<Path, Error> {
    let record = Record::parsed(to_value(&request).unwrap());
    match view
        .call(
            CallContext::default(),
            Operation::Write(path!("operations"), record),
        )
        .await?
    {
        Response::Written(path) => Ok(path),
        _ => panic!("write answered with a read"),
    }
}
async fn submit(view: &Arc<dyn Service>, request: Request) -> Path {
    try_submit(view, request).await.unwrap()
}
async fn read(view: &Arc<dyn Service>, path: &Path) -> Option<Value> {
    match view
        .call(CallContext::default(), Operation::Read(path.clone()))
        .await
        .unwrap()
    {
        Response::Read(record) => record.map(|r| r.into_value(&NoCodec).unwrap()),
        _ => panic!("read answered with a write"),
    }
}
async fn release(view: &Arc<dyn Service>, path: &Path) -> Result<(), Error> {
    view.call(
        CallContext::default(),
        Operation::Write(path.clone(), Record::parsed(Value::Null)),
    )
    .await
    .map(|_| ())
}
/// The fault a handle path reads as, if it is one.
async fn fault(view: &Arc<dyn Service>, path: &Path) -> Option<Fault> {
    let value = read(view, path).await?;
    match from_value::<Reply<Descriptor>>(value).unwrap() {
        Reply::Error(fault) => Some(fault),
        _ => None,
    }
}
use structfs_core_store::NoCodec;

fn empty_batch() -> Request {
    // Rejected by the pre-flight check.
    Request::new(Command::Batch {
        expected: None,
        mutations: vec![],
    })
}
fn snapshot() -> Request {
    Request::new(Command::Snapshot {
        prefix: String::new(),
        limits: ReadLimits::default(),
    })
}

#[tokio::test]
async fn revision_overflow_fails_before_commit() {
    let (_owner, state) = state_with(Value::Null, StateLimits::default()).await;
    let (me, other) = (state.view(path!(""), true), state.view(path!(""), true));
    state.lock().revision = u64::MAX;
    let id = submit(
        &me,
        Request::new(Command::Batch {
            expected: None,
            mutations: vec![set("", 1i64.into())],
        }),
    )
    .await;
    {
        let inner = state.lock();
        assert_eq!(inner.root, Some(Value::Null));
        assert_eq!(inner.revision, u64::MAX);
    }
    // The rejected command left a readable fault but no handle at all.
    assert_eq!(state.handles.live_handles(), 0);
    assert!(matches!(
        fault(&me, &id).await,
        Some(Fault::ResourceLimit { .. })
    ));
    // Faults are readable only by their principal, and repeatably.
    assert!(read(&other, &id).await.is_none());
    assert!(fault(&me, &id).await.is_some());
}

#[tokio::test]
async fn fault_budgets_are_per_principal_and_faults_survive_until_released() {
    let (_owner, state) = state(StateLimits::default().with_handles(2)).await;
    let (me, other) = (state.view(path!(""), true), state.view(path!(""), true));
    let mine = submit(&me, empty_batch()).await;
    // A noisy neighbour floods its own fault budget many times over.
    let mut theirs = vec![];
    for _ in 0..64 {
        theirs.push(submit(&other, empty_batch()).await);
    }
    // The neighbour holds at most its own budget; my fault is untouched.
    let mut held = 0;
    for path in &theirs {
        held += usize::from(fault(&other, path).await.is_some());
    }
    assert_eq!(held, 2);
    assert!(fault(&me, &mine).await.is_some());
    // The neighbour cannot erase it either: its release is a silent no-op,
    // indistinguishable from releasing an unknown id.
    release(&other, &mine).await.unwrap();
    assert!(fault(&me, &mine).await.is_some());
    release(&me, &mine).await.unwrap();
    assert!(read(&me, &mine).await.is_none());
    // A read-only view may release its own faults.
    let read_only = state.view(path!(""), false);
    let refused = submit(&read_only, empty_batch()).await;
    assert!(matches!(
        fault(&read_only, &refused).await,
        Some(Fault::Invalid { .. })
    ));
    release(&read_only, &refused).await.unwrap();
    assert!(read(&read_only, &refused).await.is_none());
}

#[tokio::test]
async fn malformed_requests_fault_invalid_not_resource_limit() {
    let (_owner, state) = state(StateLimits::default()).await;
    let view = state.view(path!(""), true);
    // An empty batch and a zero-item page are malformed whatever the state
    // holds: Fault::Invalid, not a capacity limit.
    let empty = submit(&view, empty_batch()).await;
    assert!(matches!(
        fault(&view, &empty).await,
        Some(Fault::Invalid { .. })
    ));
    let zero_page = submit(
        &view,
        Request::new(Command::Snapshot {
            prefix: String::new(),
            limits: ReadLimits::default().with_page_items(0),
        }),
    )
    .await;
    assert!(matches!(
        fault(&view, &zero_page).await,
        Some(Fault::Invalid { .. })
    ));
}

#[tokio::test]
async fn a_page_kind_the_handle_does_not_serve_reads_as_absent() {
    let (_owner, state) = state(StateLimits::default()).await;
    let view = state.view(path!(""), true);
    let snapshot = submit(&view, snapshot()).await;
    let watch = submit(
        &view,
        Request::new(Command::Watch {
            prefix: String::new(),
            after: state.token(),
            limits: ReadLimits::default(),
        }),
    )
    .await;
    assert!(read(&view, &snapshot.join(&path!("snapshot/0")))
        .await
        .is_some());
    assert!(read(&view, &snapshot.join(&path!("changes/0")))
        .await
        .is_none());
    assert!(read(&view, &watch.join(&path!("snapshot/0")))
        .await
        .is_none());
    // One spelling per cursor still holds on a page kind it does not serve.
    let err = view
        .call(
            CallContext::default(),
            Operation::Read(watch.join(&path!("snapshot/05"))),
        )
        .await
        .err()
        .expect("a non-canonical cursor is refused");
    assert!(matches!(err, Error::InvalidArgument { .. }), "{err}");
}

#[tokio::test]
async fn many_principals_cannot_grow_faults_past_the_global_cap() {
    let (_owner, state) = state(StateLimits::default().with_handles(4).with_max_faults(8)).await;
    let first_view = state.view(path!(""), true);
    let first = submit(&first_view, empty_batch()).await;
    // One fault each from many distinct principals: every one is within
    // its own budget, so only the global cap can hold the line.
    let mut faults = vec![];
    for _ in 1..=100 {
        let view = state.view(path!(""), true);
        let path = submit(&view, empty_batch()).await;
        faults.push((view, path));
    }
    let mut readable = 0;
    for (view, path) in &faults {
        readable += usize::from(fault(view, path).await.is_some());
    }
    assert_eq!(readable, 8);
    // The globally oldest went first, and reads as absent like any
    // released handle.
    assert!(read(&first_view, &first).await.is_none());
}

#[tokio::test]
async fn one_principal_cannot_starve_another_of_handles() {
    let (_owner, state) = state(StateLimits::default().with_handles(2).with_max_handles(3)).await;
    let (greedy, me, third) = (
        state.view(path!(""), true),
        state.view(path!(""), true),
        state.view(path!(""), true),
    );
    // The greedy principal fills its own budget and is then refused...
    for _ in 0..2 {
        submit(&greedy, snapshot()).await;
    }
    assert!(matches!(
        try_submit(&greedy, snapshot()).await,
        Err(Error::Overloaded { .. })
    ));
    // ...while another principal still gets a handle.
    submit(&me, snapshot()).await;
    // The global ceiling still bounds the sum across principals.
    assert!(matches!(
        try_submit(&third, snapshot()).await,
        Err(Error::Overloaded { .. })
    ));
    assert_eq!(state.handles.live_handles(), 3);
}

#[tokio::test]
async fn handles_answer_only_to_their_principal() {
    let (_owner, state) = state(StateLimits::default()).await;
    let me = Arc::new(View::new(
        state.clone(),
        100,
        Arc::new(Grant {
            base: path!(""),
            writable: true,
        }),
    )) as Arc<dyn Service>;
    let other = state.view(path!(""), true);
    let receipt = submit(
        &me,
        Request::new(Command::Batch {
            expected: None,
            mutations: vec![set("x", 1i64.into())],
        }),
    )
    .await;
    // Ids are random decimal u64s, not a counter.
    let second = submit(&me, snapshot()).await;
    let (a, b): (u64, u64) = (receipt[1].parse().unwrap(), second[1].parse().unwrap());
    assert_ne!(a.wrapping_add(1), b);
    assert!(read(&other, &receipt).await.is_none());
    // A foreign release is a no-op, exactly like an unknown id.
    release(&other, &receipt).await.unwrap();
    assert!(read(&me, &receipt).await.is_some());
    release(&me, &second).await.unwrap();
    assert!(read(&me, &second).await.is_none());
    // The 0.4 `release` spelling still releases, but only with Null.
    assert!(matches!(
        me.call(
            CallContext::default(),
            Operation::Write(
                receipt.join(&path!("release")),
                Record::parsed(Value::from(true))
            )
        )
        .await,
        Err(Error::InvalidArgument { .. })
    ));
    assert!(read(&me, &receipt).await.is_some());
    release(&me, &receipt.join(&path!("release")))
        .await
        .unwrap();
    assert!(read(&me, &receipt).await.is_none());
    // Unknown ids are a no-op.
    release(&other, &path!("outstanding/12345")).await.unwrap();
    // Handles cannot be overwritten.
    let live = submit(&me, snapshot()).await;
    assert!(matches!(
        me.call(
            CallContext::default(),
            Operation::Write(live, Record::parsed(Value::from("clobber")))
        )
        .await,
        Err(Error::Conflict { .. })
    ));
}

#[tokio::test]
async fn rejected_commands_do_not_consume_handle_slots() {
    // The handle budget is one. Sixty-four malformed batches must not
    // make the sixty-fifth legitimate reader wait out the handle age.
    let (_owner, state) = state(StateLimits::default().with_handles(1)).await;
    let view = state.view(path!(""), true);
    for _ in 0..64 {
        submit(&view, empty_batch()).await;
    }
    assert_eq!(state.handles.live_handles(), 0);
    // A legitimate reader still gets the single slot.
    submit(&view, snapshot()).await;
    assert_eq!(state.handles.live_handles(), 1);
}

#[tokio::test]
async fn batch_size_does_not_multiply_whole_tree_encoding() {
    let (_owner, state) = state(StateLimits::default()).await;
    let view = state.view(path!(""), true);
    // A tree big enough that re-encoding it per mutation would dominate.
    let wide = Value::Map(
        (0..200)
            .map(|i| (format!("k{i}"), Value::String("x".repeat(64))))
            .collect(),
    );
    submit(
        &view,
        Request::new(Command::Batch {
            expected: None,
            mutations: vec![set("tree", wide)],
        }),
    )
    .await;
    let tree_bytes = size(state.lock().root.as_ref().unwrap()).unwrap();
    assert!(tree_bytes > 10_000, "tree should be large: {tree_bytes}");

    let mutations: Vec<_> = (0..32)
        .map(|i| set(&format!("n{i}"), 1i64.into()))
        .collect();
    counter::reset();
    submit(
        &view,
        Request::new(Command::Batch {
            expected: None,
            mutations,
        }),
    )
    .await;
    let encoded = counter::encoded_bytes();
    // One whole-tree encoding, plus small per-mutation payloads and the
    // change record. Quadratic behaviour would be ~32 tree encodings.
    assert!(
        encoded < tree_bytes * 3,
        "32 mutations encoded {encoded} bytes against a {tree_bytes}-byte tree"
    );
}

#[tokio::test]
async fn released_handles_return_their_pinned_bytes() {
    let (_owner, state) = state(StateLimits::default()).await;
    let view = state.view(path!(""), true);
    let handle = submit(&view, snapshot()).await;
    assert!(state.lock().snapshot_bytes > 0);
    release(&view, &handle).await.unwrap();
    assert_eq!(state.lock().snapshot_bytes, 0);
}
