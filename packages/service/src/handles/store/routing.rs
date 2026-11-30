//! Routing reads and writes to the listing, the docs, a handle, or a fault.

use structfs_core_store::{
    DetachedFuture, DetachedReader, DetachedWriter, Error, NoCodec, Path, PathComponent, Record,
    Reference, Value,
};

#[cfg(feature = "runtime")]
use crate::{CallContext, Operation, Response};

use super::principal::{Caller, Principal};
use super::protocol::HandleProtocol;
use super::table::Visible;
use super::{handle_path, HandleStore, OUTSTANDING};

fn ready<T: Send + 'static>(result: Result<T, Error>) -> DetachedFuture<T> {
    Box::pin(async move { result })
}

/// The listing of a collection of handles: `{"items": [Reference, ...]}`,
/// one `Reference` per id to `outstanding/{id}`, typed `type_name`.
///
/// Read-consistent beneath the collection with [`Value::read_listing`]:
/// `outstanding/items/0` reads the first Reference, and the Reference's
/// target is the handle. Every `HandleStore`-backed store lists its handles
/// in this shape.
///
/// It is the one exception to the rule that listings keyed by name are maps
/// (name -> value or `Reference`, as `structfs-net`'s `tcp/conns` are): the
/// store's root reads as this same listing, and the root's names are
/// `docs`, `outstanding` and whatever a protocol serves beside them, not
/// handle ids. An id-keyed map there would list `{id}` children the root
/// does not serve (a handle lives at `outstanding/{id}`, never `{id}`), so
/// the ids go in one `items` array, which reads back at `items/{i}` beneath
/// the root and `outstanding` alike.
pub fn outstanding_listing(ids: impl IntoIterator<Item = u64>, type_name: &str) -> Value {
    let items = ids
        .into_iter()
        .map(|id| Reference::with_type(handle_path(id).to_string(), type_name).to_value())
        .collect();
    Value::Map([("items".to_string(), Value::Array(items))].into())
}

/// Split a handle path, `outstanding/{id}[/sub...]`, into the id and the
/// path below the handle.
///
/// `None` for any other shape: the `outstanding` listing itself, another
/// first component, or an id that is not the canonical decimal
/// ([`PathComponent::id_of`]: `outstanding/05` is no handle). `HandleStore`
/// (reads and writes), both HTTP brokers (handle and `meta/outstanding`
/// paths) and the handle conformance checks parse handle paths with this;
/// a store serving `outstanding/{id}` itself should too.
///
/// ```
/// use structfs_core_store::path;
/// use structfs_service::handles::parse_handle_path;
///
/// assert_eq!(
///     parse_handle_path(&path!("outstanding/5/response")),
///     Some((5, path!("response")))
/// );
/// assert_eq!(parse_handle_path(&path!("outstanding/5")), Some((5, path!(""))));
/// assert_eq!(parse_handle_path(&path!("outstanding/05")), None);
/// assert_eq!(parse_handle_path(&path!("outstanding")), None);
/// ```
pub fn parse_handle_path(path: &Path) -> Option<(u64, Path)> {
    if path.len() < 2 || &path[0] != OUTSTANDING {
        return None;
    }
    let id = PathComponent::id_of(&path[1])?;
    Some((id, path.slice(2, path.len())))
}

impl<P: HandleProtocol> HandleStore<P> {
    /// Read as `caller`: handles and faults of other principals are absent.
    ///
    /// The root and `outstanding` read as the caller's listing
    /// ([`outstanding_listing`]); `items/...` beneath either navigates it, and
    /// beneath `outstanding` any other name that is not a canonical id is
    /// `InvalidArgument`. A fault reads as its value, navigable like one.
    pub fn read_as(&self, caller: &Caller, from: &Path) -> DetachedFuture<Option<Record>> {
        let Some(first) = from.iter().next() else {
            return ready(Ok(Some(Record::parsed(self.listing(&caller.principal)))));
        };
        let rest = from.slice(1, from.len());
        match first {
            OUTSTANDING => match parse_handle_path(from) {
                Some((id, sub)) => self.read_handle(caller, id, sub),
                None => ready(
                    self.listing(&caller.principal)
                        .read_listing(&rest, |id| {
                            Error::invalid_argument(format!("invalid handle id '{id}'"))
                        })
                        .map(|value| value.map(Record::parsed)),
                ),
            },
            "docs" => ready(Ok(self
                .inner
                .protocol
                .docs()
                .and_then(|docs| docs.get(&rest).cloned())
                .map(Record::parsed))),
            // The root is the listing too: `items/...` navigates it.
            _ => ready(Ok(self
                .listing(&caller.principal)
                .get(from)
                .cloned()
                .map(Record::parsed))),
        }
    }

    fn read_handle(&self, caller: &Caller, id: u64, sub: Path) -> DetachedFuture<Option<Record>> {
        match self.inner.visible(&caller.principal, id) {
            Some(Visible::Handle(handle)) => self.inner.protocol.read(handle, sub),
            // A fault is a value: its sub-paths navigate it.
            Some(Visible::Fault(fault)) => ready(Ok(fault.get(&sub).cloned().map(Record::parsed))),
            // Unknown, released, expired or someone else's: absent.
            None => ready(Ok(None)),
        }
    }

    /// Write as `caller`: a root write opens a handle owned by the caller's
    /// principal; releases and handle writes reach only its own handles.
    pub fn write_as(&self, caller: &Caller, to: &Path, data: Record) -> DetachedFuture<Path> {
        if to.is_empty() {
            return match data.into_value(&NoCodec) {
                Ok(request) => super::open::open(self.inner.clone(), caller.clone(), request),
                Err(error) => ready(Err(error)),
            };
        }
        let Some((id, sub)) = parse_handle_path(to) else {
            return ready(Err(Error::not_found(to.clone())));
        };
        if sub.is_empty() {
            return self.write_handle_itself(&caller.principal, to, id, data);
        }
        let Some(Visible::Handle(handle)) = self.inner.visible(&caller.principal, id) else {
            return ready(Err(Error::not_found(to.clone())));
        };
        let fut = self.inner.protocol.write(handle, sub, data);
        // Protocol write results are handle-relative; express them in the
        // caller's namespace.
        Box::pin(async move {
            let rel = fut.await?;
            Ok(handle_path(id).join(&rel))
        })
    }

    /// A write to `outstanding/{id}` itself: Null releases, anything else
    /// conflicts with a visible handle or fault.
    fn write_handle_itself(
        &self,
        principal: &Principal,
        to: &Path,
        id: u64,
        data: Record,
    ) -> DetachedFuture<Path> {
        match data.into_value(&NoCodec) {
            Err(error) => ready(Err(error)),
            Ok(value) if value.is_null() => {
                let wait = self.inner.release(principal, id);
                let path = to.clone();
                Box::pin(async move {
                    wait.await?;
                    Ok(path)
                })
            }
            Ok(_) => ready(match self.inner.visible(principal, id) {
                Some(_) => Err(Error::conflict(format!(
                    "cannot overwrite outstanding handle {}; write Null to release it",
                    handle_path(id)
                ))),
                None => Err(Error::not_found(to.clone())),
            }),
        }
    }

    fn listing(&self, principal: &Principal) -> Value {
        outstanding_listing(
            self.inner.live_ids(principal),
            self.inner.protocol.handle_type(),
        )
    }
}

impl<P: HandleProtocol> DetachedReader for HandleStore<P> {
    fn read_detached(&mut self, from: &Path) -> DetachedFuture<Option<Record>> {
        self.read_as(&Caller::default(), from)
    }
}

impl<P: HandleProtocol> DetachedWriter for HandleStore<P> {
    fn write_detached(&mut self, to: &Path, data: Record) -> DetachedFuture<Path> {
        self.write_as(&Caller::default(), to, data)
    }
}

#[cfg(feature = "runtime")]
impl<P: HandleProtocol> crate::Service for HandleStore<P> {
    /// Serve a routed call in scope 0: callers bound to different owners are
    /// different principals (sharing scope 0's budget), and every other
    /// caller shares the anonymous one.
    fn call(&self, context: CallContext, operation: Operation) -> DetachedFuture<Response> {
        let caller = Caller::from_call(0, context);
        match operation {
            Operation::Read(path) => {
                let read = self.read_as(&caller, &path);
                Box::pin(async move { read.await.map(Response::Read) })
            }
            Operation::Write(path, data) => {
                let write = self.write_as(&caller, &path, data);
                Box::pin(async move { write.await.map(Response::Written) })
            }
        }
    }
}
