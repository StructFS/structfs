//! The `Service` surface over a [`State`]: one restricted subtree per view.

use std::sync::Arc;

use structfs_core_store::{path, Error, NoCodec, Path, Record, Value};
use structfs_serde_store::to_value;
use structfs_service::handles::Caller;
use structfs_service::{CallContext, Operation, Response, Service};

use crate::limits::validate;
use crate::provider::{Grant, State};
use crate::Capabilities;

pub(crate) struct View {
    state: Arc<State>,
    /// This view's principal scope in the state's handle store.
    id: u64,
    grant: Arc<Grant>,
}

impl View {
    pub(crate) fn new(state: Arc<State>, id: u64, grant: Arc<Grant>) -> Self {
        Self { state, id, grant }
    }

    /// The caller: this view (plus the owner the call is bound to, if any),
    /// carrying the view's grant to the handle protocol.
    fn caller(&self, context: CallContext) -> Caller {
        Caller::from_call(self.id, context).with_grant(self.grant.clone())
    }

    fn capabilities(&self) -> Result<Option<Record>, Error> {
        to_value(&Capabilities {
            version: 1,
            durability: "memory".into(),
            max_change_bytes: self.state.limits.change_bytes,
            min_page_bytes: self.state.limits.change_bytes + crate::limits::PAGE_OVERHEAD,
            max_page_bytes: self.state.limits.page_bytes,
            max_page_items: self.state.limits.page_items,
        })
        .map(Record::parsed)
        .map(Some)
    }

    fn data(&self, context: &CallContext, p: &Path) -> Result<Option<Record>, Error> {
        context.ensure_active()?;
        self.state.owner.ensure_open()?;
        let inner = self.state.lock();
        Ok(inner
            .root
            .as_ref()
            .and_then(|v| v.get(&self.grant.base.join(&p.slice(1, p.len()))))
            .cloned()
            .map(Record::parsed))
    }

    async fn read(&self, context: CallContext, p: &Path) -> Result<Option<Record>, Error> {
        if p.is_empty() {
            return self.capabilities();
        }
        if &p[0] == "data" {
            return self.data(&context, p);
        }
        if &p[0] != "outstanding" {
            return Err(Error::permission_denied("state read surface"));
        }
        context.ensure_active()?;
        self.state.owner.ensure_open()?;
        self.state.handles.read_as(&self.caller(context), p).await
    }

    async fn write(&self, context: CallContext, p: Path, data: Record) -> Result<Path, Error> {
        context.ensure_active()?;
        self.state.owner.ensure_open()?;
        if p == path!("operations") {
            let value = data.into_value(&NoCodec)?;
            // Bound before recursive Serde conversion; arbitrary Raw records fail.
            validate(&value, &self.state.limits.envelope())
                .map_err(|e| Error::resource_limit(e.to_string()))?;
            return self
                .state
                .handles
                .write_as(&self.caller(context), &path!(""), Record::parsed(value))
                .await;
        }
        if p.len() >= 2 && &p[0] == "outstanding" {
            // `outstanding/{id}/release` is the 0.4 spelling of a release.
            let (handle, data) = if p.len() == 3 && &p[2] == "release" {
                (p.slice(0, 2), Record::parsed(Value::Null))
            } else {
                (p, data)
            };
            let caller = self.caller(context);
            if handle.len() == 2 && matches!(data.as_value(), Some(Value::Null)) {
                self.check_release(&caller, &handle)?;
            }
            return self.state.handles.write_as(&caller, &handle, data).await;
        }
        Err(Error::permission_denied(
            "state data is read only; use operations",
        ))
    }

    /// Releasing one's own committed-batch receipt needs a writable view.
    /// Anything else — a pinned read, a fault, someone else's handle, an
    /// unknown id — is the handle store's business (and a silent no-op when
    /// it is not the caller's).
    fn check_release(&self, caller: &Caller, handle: &Path) -> Result<(), Error> {
        if self.grant.writable {
            return Ok(());
        }
        let Ok(id) = handle[1].parse::<u64>() else {
            return Ok(());
        };
        match self.state.handles.handle_for(&caller.principal, id) {
            Some(pinned) if pinned.descriptor.committed => Err(Error::permission_denied(
                "releasing a write receipt requires a writable view",
            )),
            _ => Ok(()),
        }
    }
}

impl Service for View {
    fn call(
        &self,
        context: CallContext,
        operation: Operation,
    ) -> structfs_core_store::DetachedFuture<Response> {
        let this = Self::new(self.state.clone(), self.id, self.grant.clone());
        Box::pin(async move {
            match operation {
                Operation::Read(p) => this.read(context, &p).await.map(Response::Read),
                Operation::Write(p, r) => this.write(context, p, r).await.map(Response::Written),
                _ => Err(Error::invalid_argument("unsupported operation kind")),
            }
        })
    }
}
