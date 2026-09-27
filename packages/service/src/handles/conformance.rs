//! Conformance checks for the handle-store protocol.
//!
//! Run these from a handle store's test suite to certify it follows the
//! `outstanding/{id}` rules — whether it's built on
//! [`HandleStore`](super::HandleStore) or hand-rolled. Each check panics with
//! a descriptive message on violation.
//!
//! Handles are opened by a write to the *mint path*: the store root for
//! [`check_handle_conventions`], or any path for
//! [`check_handle_conventions_at`] (a state view opens handles by writing to
//! `operations`). Handle paths are `outstanding/{id}` relative to the store,
//! with a decimal `u64` id, whatever the mint path.

use structfs_core_store::{DetachedStore, Error, Path, PathComponent, Record, Value};

/// Run every handle-protocol check against a store that opens handles on a
/// root write.
///
/// `request` is a value the store accepts as a mint request.
pub async fn check_handle_conventions<S: DetachedStore>(store: &mut S, request: Value) {
    check_handle_conventions_at(store, &Path::parse("").unwrap(), request).await;
}

/// Run every handle-protocol check against a store that opens handles on a
/// write to `mint`.
pub async fn check_handle_conventions_at<S: DetachedStore>(
    store: &mut S,
    mint: &Path,
    request: Value,
) {
    check_mint_returns_handle_path(store, mint, request.clone()).await;
    check_overwrite_conflicts(store, mint, request.clone()).await;
    check_release_and_absence(store, mint, request.clone()).await;
    check_release_idempotent(store, mint, request.clone()).await;
    check_ids_have_one_spelling(store, mint, request).await;
}

/// A write to `mint` opens a handle at `outstanding/{id}`, readable while live.
pub async fn check_mint_returns_handle_path<S: DetachedStore>(
    store: &mut S,
    mint: &Path,
    request: Value,
) {
    let path = store
        .write_detached(mint, Record::parsed(request))
        .await
        .expect("mint write failed");
    assert!(
        path.len() == 2 && &path[0] == "outstanding" && PathComponent::id_of(&path[1]).is_some(),
        "mint must return outstanding/{{id}} with a canonical decimal id, got: {}",
        path
    );
    let record = store
        .read_detached(&path)
        .await
        .expect("handle read failed");
    assert!(record.is_some(), "a live handle must be readable");
}

/// A non-Null write directly to a handle is a conflict.
pub async fn check_overwrite_conflicts<S: DetachedStore>(
    store: &mut S,
    mint: &Path,
    request: Value,
) {
    let path = store
        .write_detached(mint, Record::parsed(request))
        .await
        .expect("mint write failed");
    let err = store
        .write_detached(&path, Record::parsed(Value::from("clobber")))
        .await
        .expect_err("overwriting a live handle must fail");
    assert!(
        matches!(err, Error::Conflict { .. }),
        "handle overwrite must be Error::Conflict, got: {}",
        err
    );
}

/// A Null write releases the handle; released handles read as absent.
pub async fn check_release_and_absence<S: DetachedStore>(
    store: &mut S,
    mint: &Path,
    request: Value,
) {
    let path = store
        .write_detached(mint, Record::parsed(request))
        .await
        .expect("mint write failed");
    store
        .write_detached(&path, Record::parsed(Value::Null))
        .await
        .expect("Null write must release the handle");
    let record = store
        .read_detached(&path)
        .await
        .expect("post-release read failed");
    assert!(record.is_none(), "a released handle must read as absent");
}

/// Releasing twice, or releasing an unknown handle, is a no-op.
pub async fn check_release_idempotent<S: DetachedStore>(
    store: &mut S,
    mint: &Path,
    request: Value,
) {
    let path = store
        .write_detached(mint, Record::parsed(request))
        .await
        .expect("mint write failed");
    store
        .write_detached(&path, Record::parsed(Value::Null))
        .await
        .expect("first release failed");
    store
        .write_detached(&path, Record::parsed(Value::Null))
        .await
        .expect("double release must be a no-op");
    store
        .write_detached(
            &Path::parse("outstanding/18446744073709551614").unwrap(),
            Record::parsed(Value::Null),
        )
        .await
        .expect("releasing an unknown handle must be a no-op");
}

/// A handle has one address: a non-canonical spelling of its id (`05`,
/// `+5`) names no handle. Reading it is absent or `InvalidArgument`, and a
/// Null write to it does not release the handle.
pub async fn check_ids_have_one_spelling<S: DetachedStore>(
    store: &mut S,
    mint: &Path,
    request: Value,
) {
    let path = store
        .write_detached(mint, Record::parsed(request))
        .await
        .expect("mint write failed");
    for spelling in [format!("0{}", &path[1]), format!("+{}", &path[1])] {
        let Ok(alias) = Path::parse(&format!("outstanding/{spelling}")) else {
            continue;
        };
        match store.read_detached(&alias).await {
            Ok(None) | Err(Error::InvalidArgument { .. }) => {}
            Ok(Some(_)) => panic!("{alias} must not address handle {path}"),
            Err(other) => panic!("reading {alias} must be absent or InvalidArgument, got {other}"),
        }
        // Whether the store refuses it or ignores it, the write must not
        // reach the live handle.
        let _ = store
            .write_detached(&alias, Record::parsed(Value::Null))
            .await;
        let live = store
            .read_detached(&path)
            .await
            .expect("handle read failed");
        assert!(live.is_some(), "a Null write to {alias} released {path}");
    }
    store
        .write_detached(&path, Record::parsed(Value::Null))
        .await
        .expect("release failed");
}
