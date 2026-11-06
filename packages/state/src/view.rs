//! The `Service` surface over a [`State`]: one restricted subtree per view.

use std::collections::BTreeMap;
use std::sync::Arc;

use structfs_core_store::{path, Error, NoCodec, Path, Record, Reference, Value};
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

    fn capabilities(&self) -> Result<Value, Error> {
        to_value(&Capabilities {
            version: 1,
            durability: "memory".into(),
            max_change_bytes: self.state.limits.change_bytes,
            min_page_bytes: self.state.limits.change_bytes + crate::limits::PAGE_OVERHEAD,
            max_page_bytes: self.state.limits.page_bytes,
            max_page_items: self.state.limits.page_items,
        })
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

    /// Read the view: the root is the view's [`Capabilities`] (each field
    /// reads back beneath it), `data/...` the granted subtree, `operations`
    /// its write schema, and `outstanding/...` the caller's handles. Any
    /// other path reads as absent.
    async fn read(&self, context: CallContext, p: &Path) -> Result<Option<Record>, Error> {
        let rest = p.slice(1.min(p.len()), p.len());
        let node = match p.iter().next() {
            Some("data") => return self.data(&context, p),
            Some("outstanding") => {
                context.ensure_active()?;
                self.state.owner.ensure_open()?;
                return self.state.handles.read_as(&self.caller(context), p).await;
            }
            Some(OPERATIONS) => operations_schema(self.grant.writable).get(&rest).cloned(),
            _ => self.capabilities()?.get(p).cloned(),
        };
        Ok(node.map(Record::parsed))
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
            let handle = release_alias(&p, &data)?.unwrap_or(p);
            return self
                .state
                .handles
                .write_as(&self.caller(context), &handle, data)
                .await;
        }
        Err(Error::permission_denied(
            "state data is read only; use operations",
        ))
    }
}

const OPERATIONS: &str = "operations";

/// `outstanding/{id}/release` is the 0.4 spelling of a release: Null written
/// there is a Null write to `outstanding/{id}`. Anything else written there is
/// `InvalidArgument`. `None` for every other path.
fn release_alias(p: &Path, data: &Record) -> Result<Option<Path>, Error> {
    if p.len() != 3 || &p[2] != "release" {
        return Ok(None);
    }
    match data.as_value() {
        Some(Value::Null) => Ok(Some(p.slice(0, 2))),
        _ => Err(Error::invalid_argument(
            "outstanding/{id}/release accepts only Null; write Null to outstanding/{id}",
        )),
    }
}

/// What a read of the write-only `operations` path returns: the action it
/// performs. Its links resolve within the view.
fn operations_schema(writable: bool) -> Value {
    let commands: Vec<Value> = ["batch", "snapshot", "observe", "watch"]
        .into_iter()
        .filter(|command| writable || *command != "batch")
        .map(Value::from)
        .collect();
    let text = |s: &str| Value::String(s.into());
    Value::Map(BTreeMap::from([
        (
            "type".into(),
            Value::Map(BTreeMap::from([("name".into(), text("action"))])),
        ),
        ("method".into(), text("write")),
        (
            "target".into(),
            Reference::with_type(OPERATIONS, "action").to_value(),
        ),
        (
            "accepts".into(),
            Value::Map(BTreeMap::from([
                ("type".into(), text("state-request")),
                ("version".into(), Value::Integer(1)),
                ("op".into(), Value::Array(commands)),
            ])),
        ),
        (
            "returns".into(),
            Value::Map(BTreeMap::from([
                ("type".into(), text("state-handle")),
                (
                    "collection".into(),
                    Reference::with_type("outstanding", "collection").to_value(),
                ),
            ])),
        ),
    ]))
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
