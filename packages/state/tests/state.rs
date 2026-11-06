#![cfg(feature = "runtime")]
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use structfs_core_store::{path, Error, Record, Value};
use structfs_service::*;
use structfs_state::*;
fn setup(limits: StateLimits) -> (CleanupSupervisor, Owner, Arc<State>, StateClient, Client) {
    let supervisor = CleanupSupervisor::new(8).unwrap();
    let owner = supervisor
        .owner(
            OwnerLimits::default()
                .with_resources(512)
                .with_retained_bytes(64 << 20),
        )
        .unwrap();
    let state = State::shared(&owner.handle(), Some(Value::Map(BTreeMap::new())), limits).unwrap();
    let client = route(state.view(path!(""), true));
    (
        supervisor,
        owner,
        state,
        StateClient::new(client.clone()),
        client,
    )
}
fn route(service: Arc<dyn Service>) -> Client {
    Router::shared(vec![Mount::new(
        path!(""),
        path!(""),
        service,
        Arc::new(BudgetAdmission::new(
            CallBudget::<String>::shared(CallLimits::default()),
            "state",
        )),
    )])
    .unwrap()
    .client()
}
fn set(p: &str, v: Value) -> Mutation {
    Mutation::Set {
        path: p.into(),
        value: v,
    }
}
fn reads() -> ReadLimits {
    ReadLimits::default().with_page_items(1)
}
#[tokio::test]
async fn atomic_batches_conflicts_null_missing_and_occurrences() {
    let (_supervisor, owner, state, client, raw) = setup(StateLimits::default());
    let initial = state.token();
    let t = client
        .batch(
            Some(initial.clone()),
            vec![set("a", Value::Null), set("b", Value::Unsigned(u64::MAX))],
        )
        .await
        .unwrap();
    assert_eq!(t.revision, 1);
    assert_eq!(client.data(&path!("a")).await.unwrap(), Some(Value::Null));
    assert_eq!(client.data(&path!("missing")).await.unwrap(), None);
    assert!(matches!(
        client
            .batch(Some(initial), vec![set("b", 0i64.into())])
            .await,
        Err(ClientError::State(Fault::Conflict { .. }))
    ));
    assert!(client
        .batch(None, vec![set("c", 1i64.into()), set("b/x", 2i64.into())])
        .await
        .is_err());
    assert_eq!(client.data(&path!("c")).await.unwrap(), None);
    assert_eq!(state.token(), t);
    assert!(client.batch(None, vec![]).await.is_err());
    let again = client
        .batch(None, vec![set("a", Value::Null)])
        .await
        .unwrap();
    assert_eq!(again.revision, 2);
    assert!(raw
        .write(&path!("data/a"), Record::parsed(1i64.into()))
        .await
        .is_err());
    client
        .batch(None, vec![Mutation::Delete { path: "".into() }])
        .await
        .unwrap();
    assert_eq!(client.data(&path!("")).await.unwrap(), None);
    assert!(owner.join(Duration::from_secs(1)).await.is_quiescent());
}
#[tokio::test]
async fn observe_pins_snapshot_without_a_subscription_gap() {
    let (_s, owner, state, c, _) = setup(StateLimits::default());
    c.batch(
        None,
        vec![
            set("tree/x", 1i64.into()),
            set("tree/empty", Value::Array(vec![])),
        ],
    )
    .await
    .unwrap();
    let h = c
        .open(Command::Observe {
            prefix: "tree".into(),
            limits: reads(),
        })
        .await
        .unwrap();
    let start = h.describe().await.unwrap().token;
    c.batch(None, vec![set("tree/x", 2i64.into())])
        .await
        .unwrap();
    let mut offset = 0;
    let mut nodes = vec![];
    loop {
        let SnapshotPage { token, page, .. } = h.snapshot(offset).await.unwrap();
        assert_eq!(token, start);
        offset = page.next;
        nodes.extend(page.items);
        if page.done {
            break;
        }
    }
    assert!(nodes
        .iter()
        .any(|n| n.path == vec!["x"] && n.value == Value::Integer(1)));
    assert!(nodes
        .iter()
        .any(|n| n.path == vec!["empty"] && n.value == Value::Array(vec![])));
    let changes = h.changes(&start).await.unwrap();
    assert_eq!(changes.items.len(), 1);
    assert_eq!(changes.next, state.token());
    assert_eq!(changes.items[0].paths, vec![""]);
    assert!(owner.join(Duration::from_secs(1)).await.is_quiescent());
    assert!(h.snapshot(0).await.is_err());
}
#[tokio::test]
async fn expiry_future_epoch_filtering_and_atomic_history_pages() {
    let limits = StateLimits::default().with_history_records(2);
    let (_s, _o, state, c, _) = setup(limits);
    let start = state.token();
    let h = c
        .open(Command::Watch {
            prefix: "a".into(),
            after: start.clone(),
            limits: reads(),
        })
        .await
        .unwrap();
    c.batch(None, vec![set("b/x", 1i64.into())]).await.unwrap();
    let empty = h.changes(&start).await.unwrap();
    assert!(empty.items.is_empty());
    assert_eq!(empty.next.revision, 1);
    c.batch(None, vec![set("a/x", 1i64.into()), set("a/y", 2i64.into())])
        .await
        .unwrap();
    let p = h.changes(&empty.next).await.unwrap();
    assert_eq!(p.items.len(), 1);
    assert_eq!(p.next.revision, 2);
    c.batch(None, vec![set("a/z", 3i64.into())]).await.unwrap();
    assert!(
        matches!(h.changes(&start).await,Err(ClientError::State(Fault::CursorExpired{earliest})) if earliest.revision==1)
    );
    let future = Token::new(state.token().epoch, state.token().revision + 1);
    assert!(matches!(
        h.changes(&future).await,
        Err(ClientError::State(Fault::Invalid { .. }))
    ));
    let other = Token::new("different", state.token().revision);
    assert!(matches!(
        c.open(Command::Watch {
            prefix: "".into(),
            after: other,
            limits: reads()
        })
        .await,
        Err(ClientError::State(Fault::EpochMismatch { .. }))
    ));
}
#[tokio::test]
async fn grants_confine_payload_paths_and_snapshot_keys_are_lossless() {
    let (_s, _o, state, c, _) = setup(StateLimits::default());
    c.batch(
        None,
        vec![
            set("secret", 99i64.into()),
            set(
                "tenant",
                Value::Map(BTreeMap::from([(
                    "not/a/path".into(),
                    Value::Bytes(vec![0, 255]),
                )])),
            ),
        ],
    )
    .await
    .unwrap();
    let scoped = StateClient::new(route(state.view(path!("tenant"), true)));
    scoped
        .batch(None, vec![set("secret", 1i64.into())])
        .await
        .unwrap();
    assert_eq!(
        c.data(&path!("secret")).await.unwrap(),
        Some(Value::Integer(99))
    );
    assert!(scoped
        .batch(None, vec![set("../secret", 0i64.into())])
        .await
        .is_err());
    let h = scoped
        .open(Command::Snapshot {
            prefix: "".into(),
            limits: ReadLimits::default(),
        })
        .await
        .unwrap();
    let p = h.snapshot(0).await.unwrap();
    assert!(p
        .page
        .items
        .iter()
        .any(|n| n.path == vec!["not/a/path"] && n.value == Value::Bytes(vec![0, 255])));
    let read_only = StateClient::new(route(state.view(path!("tenant"), false)));
    assert!(read_only
        .batch(None, vec![set("", Value::Null)])
        .await
        .is_err());
}
#[tokio::test]
async fn handle_limits_request_cleanup_and_parked_read_cancellation() {
    // The owner-bound client and `c` are different principals in one view:
    // they share the view's budget of one (and the global ceiling of one).
    let (s, _o, state, c, raw) = setup(StateLimits::default().with_handles(1).with_max_handles(1));
    let request = s.owner(OwnerLimits::default()).unwrap();
    let scoped = StateClient::new(raw.owned_by(&request.handle()));
    let h = scoped
        .open(Command::Observe {
            prefix: "".into(),
            limits: reads(),
        })
        .await
        .unwrap();
    let token = state.token();
    assert!(c
        .open(Command::Snapshot {
            prefix: "".into(),
            limits: reads()
        })
        .await
        .is_err());
    let parked = tokio::spawn(async move { h.changes(&token).await });
    assert!(request.join(Duration::from_secs(1)).await.is_quiescent());
    assert!(parked.await.unwrap().is_err());
    assert!(c
        .open(Command::Snapshot {
            prefix: "".into(),
            limits: reads()
        })
        .await
        .is_ok());
}
#[tokio::test]
async fn size_and_page_rejections_leave_state_unchanged() {
    let (_s, _o, state, c, _) = setup(StateLimits::default().with_change_bytes(512));
    let t = state.token();
    let mutations = (0..20)
        .map(|i| set(&format!("key{i}/x"), 1i64.into()))
        .collect();
    assert!(matches!(
        c.batch(None, mutations).await,
        Err(ClientError::State(Fault::ResourceLimit { .. }))
    ));
    assert_eq!(state.token(), t);
    assert!(c
        .open(Command::Observe {
            prefix: "".into(),
            limits: ReadLimits::default()
                .with_page_bytes(128)
                .with_page_items(1)
        })
        .await
        .is_err());
    c.batch(None, vec![set("big", Value::String("x".repeat(70000)))])
        .await
        .unwrap();
    assert!(matches!(
        c.open(Command::Snapshot {
            prefix: "".into(),
            limits: ReadLimits::default()
        })
        .await,
        Err(ClientError::State(Fault::ResourceLimit { .. }))
    ));
}

#[tokio::test(start_paused = true)]
async fn handle_age_expires_even_a_parked_watch_without_commits() {
    let (_s, _o, state, c, _) = setup(
        StateLimits::default()
            .with_handles(1)
            .with_handle_age(Duration::from_secs(2)),
    );
    let start = state.token();
    let h = c
        .open(Command::Watch {
            prefix: "".into(),
            after: start.clone(),
            limits: reads(),
        })
        .await
        .unwrap();
    let read = tokio::spawn(async move { h.changes(&start).await });
    tokio::time::advance(Duration::from_secs(3)).await;
    assert!(matches!(
        read.await.unwrap(),
        Err(ClientError::State(Fault::Closed))
    ));
    assert!(c
        .open(Command::Snapshot {
            prefix: "".into(),
            limits: reads()
        })
        .await
        .is_ok());
}
#[tokio::test]
async fn receipt_admission_failure_cannot_commit_and_projection_is_immutable() {
    use structfs_core_store::Reader;
    let (s, _o, state, c, raw) = setup(StateLimits::default());
    let request = s
        .owner(
            OwnerLimits::default()
                .with_resources(1)
                .with_retained_bytes(65536),
        )
        .unwrap();
    let denied = StateClient::new(raw.owned_by(&request.handle()));
    let before = state.token();
    assert!(denied
        .batch(None, vec![set("x", 1i64.into())])
        .await
        .is_err());
    assert_eq!(state.token(), before);
    c.batch(None, vec![set("x", Value::Unsigned(u64::MAX))])
        .await
        .unwrap();
    let h = c
        .open(Command::Snapshot {
            prefix: "".into(),
            limits: reads(),
        })
        .await
        .unwrap();
    let mut projection = h.projection(1 << 20, 100).await.unwrap();
    c.batch(None, vec![set("x", 2i64.into())]).await.unwrap();
    h.close().await.unwrap();
    assert_eq!(
        projection.read(&path!("x")).unwrap().unwrap().as_value(),
        Some(&Value::Unsigned(u64::MAX))
    );
    assert_eq!(projection.token.revision, 1);
}
#[tokio::test]
async fn concurrent_conditional_batches_have_one_winner_and_no_partial_publication() {
    let (_s, _o, state, c, _) = setup(StateLimits::default());
    let token = state.token();
    let (a, b) = tokio::join!(
        c.batch(Some(token.clone()), vec![set("a/x", 1i64.into())]),
        c.batch(Some(token), vec![set("b/x", 1i64.into())])
    );
    assert_eq!(usize::from(a.is_ok()) + usize::from(b.is_ok()), 1);
    assert_eq!(state.token().revision, 1);
    let present = usize::from(c.data(&path!("a")).await.unwrap().is_some())
        + usize::from(c.data(&path!("b")).await.unwrap().is_some());
    assert_eq!(present, 1);
}

#[tokio::test]
async fn command_envelopes_do_not_consume_the_state_tree_depth_allowance() {
    let (_s, _o, state, c, _) = setup(StateLimits::default().with_depth(2));
    let allowed = Value::Map(BTreeMap::from([(
        "a".into(),
        Value::Map(BTreeMap::from([("b".into(), Value::Null)])),
    )]));
    c.batch(None, vec![set("", allowed)]).await.unwrap();
    let before = state.token();
    assert!(matches!(
        c.batch(None, vec![set("a/b/c", Value::Null)]).await,
        Err(ClientError::State(Fault::ResourceLimit { .. }))
    ));
    assert_eq!(state.token(), before);
}

async fn submit(raw: &Client, command: Command) -> structfs_core_store::Path {
    raw.write(
        &path!("operations"),
        Record::parsed(structfs_serde_store::to_value(&Request::new(command)).unwrap()),
    )
    .await
    .unwrap()
}
/// The reply a handle path reads as; `None` when the handle is absent
/// (released, aged out, unknown, or another principal's).
async fn reply(raw: &Client, handle: &structfs_core_store::Path) -> Option<Reply<Descriptor>> {
    raw.read(handle).await.unwrap().map(|record| {
        structfs_serde_store::from_value(record.into_value(&structfs_core_store::NoCodec).unwrap())
            .unwrap()
    })
}

#[tokio::test]
async fn views_cannot_read_or_release_each_others_handles_or_faults() {
    let (_s, _o, state, _c, raw) = setup(StateLimits::default());
    let handle = submit(
        &raw,
        Command::Observe {
            prefix: "".into(),
            limits: reads(),
        },
    )
    .await;
    let fault = submit(
        &raw,
        Command::Batch {
            expected: None,
            mutations: vec![],
        },
    )
    .await;
    // Same subtree, different grant: a different principal.
    let neighbour = route(state.view(path!(""), true));
    let read_only = route(state.view(path!(""), false));
    let unknown = structfs_core_store::Path::parse("outstanding/12345").unwrap();
    for intruder in [&neighbour, &read_only] {
        for id in [&handle, &fault] {
            // Another view's handle reads exactly like an unknown one.
            assert!(reply(intruder, id).await.is_none());
            assert!(reply(intruder, &unknown).await.is_none());
            // A foreign release succeeds as a no-op, exactly like releasing
            // an unknown id, so it reveals nothing — and changes nothing.
            // (Both the release write and its 0.4 `release` spelling.)
            intruder
                .write(id, Record::parsed(Value::Null))
                .await
                .unwrap();
            intruder
                .write(&id.join(&path!("release")), Record::parsed(Value::Null))
                .await
                .unwrap();
        }
    }
    neighbour
        .write(&unknown, Record::parsed(Value::Null))
        .await
        .unwrap();
    // Both survive, and the fault stays readable (repeatably) by its owner.
    assert!(matches!(reply(&raw, &handle).await, Some(Reply::Ok(_))));
    for _ in 0..2 {
        assert!(matches!(
            reply(&raw, &fault).await,
            Some(Reply::Error(Fault::ResourceLimit { .. }))
        ));
    }
    raw.write(&fault, Record::parsed(Value::Null))
        .await
        .unwrap();
    assert!(reply(&raw, &fault).await.is_none());
}

#[tokio::test]
async fn state_views_pass_the_handle_store_conformance_suite() {
    let (_s, _o, _state, _c, raw) = setup(StateLimits::default());
    let request = structfs_serde_store::to_value(&Request::new(Command::Snapshot {
        prefix: "".into(),
        limits: reads(),
    }))
    .unwrap();
    let mut store = Arc::new(raw);
    structfs_service::handles::conformance::check_handle_conventions_at(
        &mut store,
        &path!("operations"),
        request,
    )
    .await;
}

#[tokio::test]
async fn handle_ids_are_random_decimal_u64s_and_listed_per_view() {
    let (_s, _o, state, c, raw) = setup(StateLimits::default());
    let a = submit(
        &raw,
        Command::Snapshot {
            prefix: "".into(),
            limits: reads(),
        },
    )
    .await;
    let b = submit(
        &raw,
        Command::Snapshot {
            prefix: "".into(),
            limits: reads(),
        },
    )
    .await;
    let (x, y): (u64, u64) = (a[1].parse().unwrap(), b[1].parse().unwrap());
    assert_ne!(x.wrapping_add(1), y);
    let listed = raw
        .read(&path!("outstanding"))
        .await
        .unwrap()
        .unwrap()
        .into_value(&structfs_core_store::NoCodec)
        .unwrap();
    let Value::Map(listed) = listed else {
        panic!("listing is a map")
    };
    let Some(Value::Array(items)) = listed.get("items") else {
        panic!("listing has items")
    };
    assert_eq!(items.len(), 2);
    for path in [&a, &b] {
        let link = structfs_core_store::Reference::with_type(path.to_string(), "state-handle");
        assert!(items.contains(&link.to_value()));
    }
    // Another view sees none of them.
    let other = route(state.view(path!(""), true));
    let empty = other
        .read(&path!("outstanding"))
        .await
        .unwrap()
        .unwrap()
        .into_value(&structfs_core_store::NoCodec)
        .unwrap();
    assert_eq!(
        empty,
        Value::Map(BTreeMap::from([("items".into(), Value::Array(vec![]))]))
    );
    drop(c);
}

#[tokio::test]
async fn a_noisy_view_cannot_evict_another_views_conflict() {
    let (_s, _o, state, c, _) = setup(StateLimits::default().with_handles(4));
    let stale = state.token();
    c.batch(None, vec![set("x", 1i64.into())]).await.unwrap();
    let conflicted = c
        .open(Command::Batch {
            expected: Some(stale),
            mutations: vec![set("x", 2i64.into())],
        })
        .await;
    assert!(matches!(
        conflicted,
        Err(ClientError::State(Fault::Conflict { .. }))
    ));
    // Hold a conflict fault on the raw surface while a neighbour floods.
    let raw = route(state.view(path!(""), true));
    let mine = submit(
        &raw,
        Command::Batch {
            expected: Some(Token::new("other-epoch", 0)),
            mutations: vec![set("x", 3i64.into())],
        },
    )
    .await;
    let noisy = route(state.view(path!(""), true));
    for _ in 0..64 {
        submit(
            &noisy,
            Command::Batch {
                expected: None,
                mutations: vec![],
            },
        )
        .await;
    }
    assert!(matches!(
        reply(&raw, &mine).await,
        Some(Reply::Error(Fault::EpochMismatch { .. }))
    ));
}

#[tokio::test]
async fn changes_rejects_a_token_from_another_epoch() {
    let (_s, _o, state, c, _) = setup(StateLimits::default());
    let h = c
        .open(Command::Watch {
            prefix: "".into(),
            after: state.token(),
            limits: reads(),
        })
        .await
        .unwrap();
    let foreign = Token::new("another-epoch", state.token().revision);
    assert!(matches!(
        h.changes(&foreign).await,
        Err(ClientError::State(Fault::EpochMismatch { .. }))
    ));
    // A token from the granted epoch still pages normally.
    let start = state.token();
    c.batch(None, vec![set("x", 1i64.into())]).await.unwrap();
    assert_eq!(h.changes(&start).await.unwrap().items.len(), 1);
}

#[tokio::test]
async fn conventional_writes_translate_without_changing_internal_state_semantics() {
    let (_supervisor, owner, _, client, _) = setup(StateLimits::default());
    client
        .batch(None, vec![set("a", Value::Null)])
        .await
        .unwrap();
    assert_eq!(client.data(&path!("a")).await.unwrap(), Some(Value::Null));
    client.write(&path!("a"), Value::Null).await.unwrap();
    assert_eq!(client.data(&path!("a")).await.unwrap(), None);
    client.write(&path!("a"), Value::Bool(true)).await.unwrap();
    assert_eq!(
        client.data(&path!("a")).await.unwrap(),
        Some(Value::Bool(true))
    );
    assert!(owner.join(Duration::from_secs(1)).await.is_quiescent());
}

fn bad_batch() -> Command {
    Command::Batch {
        expected: None,
        mutations: vec![],
    }
}

#[tokio::test]
async fn one_view_with_many_owners_shares_its_handle_budget() {
    let (s, _o, state, _c, raw) = setup(StateLimits::default().with_handles(2).with_max_handles(4));
    let snapshot = || Command::Snapshot {
        prefix: "".into(),
        limits: reads(),
    };
    // Spreading opens over many owners does not multiply the view's share.
    let (mut held, mut owners) = (vec![], vec![]);
    for _ in 0..5 {
        let owner = s.owner(OwnerLimits::default()).unwrap();
        let client = StateClient::new(raw.owned_by(&owner.handle()));
        match client.open(snapshot()).await {
            Ok(handle) => held.push(handle),
            Err(ClientError::Transport(e)) => assert!(matches!(e, Error::Overloaded { .. })),
            Err(other) => panic!("unexpected {other}"),
        }
        owners.push(owner);
    }
    assert_eq!(held.len(), 2);
    // ...so it cannot starve another view of its own share.
    let other = StateClient::new(route(state.view(path!(""), true)));
    for _ in 0..2 {
        held.push(other.open(snapshot()).await.unwrap());
    }
}

#[tokio::test]
async fn a_noisy_multi_owner_view_cannot_evict_another_views_fault() {
    let (s, _o, state, _c, _raw) = setup(StateLimits::default().with_handles(8).with_max_faults(8));
    let quiet = route(state.view(path!(""), true));
    let kept = submit(&quiet, bad_batch()).await;
    let noisy = route(state.view(path!(""), true));
    for _ in 0..32 {
        let owner = s.owner(OwnerLimits::default()).unwrap();
        submit(&noisy.owned_by(&owner.handle()), bad_batch()).await;
        // Faults hold no owner registration: closing the owner keeps them.
        assert!(owner.join(Duration::from_secs(1)).await.is_quiescent());
    }
    assert!(matches!(
        reply(&quiet, &kept).await,
        Some(Reply::Error(Fault::ResourceLimit { .. }))
    ));
}

/// A sync `Reader` over a routed client, for the read-consistency check.
/// Use it on a blocking thread of a multi-thread runtime.
struct Blocking(Client, tokio::runtime::Handle);
impl structfs_core_store::Reader for Blocking {
    fn read(
        &mut self,
        from: &structfs_core_store::Path,
    ) -> Result<Option<Record>, structfs_core_store::Error> {
        self.1.block_on(self.0.read(from))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_view_with_open_handles_and_faults_is_read_consistent() {
    let (_s, _o, _state, c, raw) = setup(StateLimits::default());
    c.batch(None, vec![set("tree/x", 1i64.into())])
        .await
        .unwrap();
    let observed = submit(
        &raw,
        Command::Observe {
            prefix: "tree".into(),
            limits: reads(),
        },
    )
    .await;
    let snapshot = submit(
        &raw,
        Command::Snapshot {
            prefix: "".into(),
            limits: reads(),
        },
    )
    .await;
    let fault = submit(&raw, bad_batch()).await;
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let mut view = Blocking(raw, runtime);
        for root in [
            path!(""),
            path!("operations"),
            path!("outstanding"),
            path!("data"),
            observed,
            snapshot,
            fault,
        ] {
            structfs_core_store::conformance::check_read_consistency(&mut view, &root, 8);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn every_listed_key_reads_back_and_cursors_have_one_spelling() {
    let (_s, _o, state, _c, raw) = setup(StateLimits::default());
    let value = |path: &str| {
        let raw = raw.clone();
        let path = structfs_core_store::Path::parse(path).unwrap();
        async move {
            raw.read(&path)
                .await
                .map(|r| r.map(|r| r.into_value(&structfs_core_store::NoCodec).unwrap()))
        }
    };
    // The root's capabilities read back field by field.
    assert_eq!(value("version").await.unwrap(), Some(Value::Integer(1)));
    assert_eq!(value("nope").await.unwrap(), None);
    // The write-only `operations` reads as its schema.
    assert_eq!(
        value("operations/method").await.unwrap(),
        Some(Value::from("write"))
    );
    // A handle's reply navigates.
    let handle = submit(
        &raw,
        Command::Snapshot {
            prefix: "".into(),
            limits: reads(),
        },
    )
    .await;
    let at = |sub: &str| format!("{handle}/{sub}");
    assert_eq!(value(&at("status")).await.unwrap(), Some(Value::from("ok")));
    assert_eq!(
        value(&at("value/token/revision")).await.unwrap(),
        Some(structfs_serde_store::to_value(&state.token().revision).unwrap())
    );
    assert_eq!(value(&at("bogus")).await.unwrap(), None);
    assert!(value(&at("snapshot/0")).await.unwrap().is_some());
    for cursor in ["snapshot/00", "snapshot/x", "changes/007"] {
        assert!(matches!(
            value(&at(cursor)).await,
            Err(Error::InvalidArgument { .. })
        ));
    }
    // A fault navigates too.
    let fault = submit(&raw, bad_batch()).await;
    assert_eq!(
        value(&format!("{fault}/status")).await.unwrap(),
        Some(Value::from("error"))
    );
    assert_eq!(
        value(&format!("{fault}/value/kind")).await.unwrap(),
        Some(Value::from("resource_limit"))
    );
}
