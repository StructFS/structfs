//! Call paths: routing reads and writes to a block over the server
//! protocol, and [`AssemblyRequest`], one client's cancellable scope on a
//! persistent assembly.

use std::sync::Arc;
use std::time::Duration;

use structfs_core_store::{Error, Path, Record, Value};

use super::{AssemblyInstance, RtCtx};
use crate::block::{BlockCell, BlockId};
use crate::protocol::{decode_read_response, decode_write_response};

impl RtCtx {
    /// Route a read to a block via the server protocol.
    pub(crate) async fn call_read(
        self: &Arc<Self>,
        cell: &Arc<BlockCell>,
        path: Path,
    ) -> std::result::Result<Option<Value>, Error> {
        decode_read_response(self.call(cell, "read", path, Value::Null, None).await?)
    }

    /// Route a write to a block via the server protocol.
    pub(crate) async fn call_write(
        self: &Arc<Self>,
        cell: &Arc<BlockCell>,
        path: Path,
        data: Value,
    ) -> std::result::Result<Path, Error> {
        decode_write_response(self.call(cell, "write", path, data, None).await?)
    }

    /// One server-protocol call, inside the runtime's execution scope when
    /// it has one. `prepaid` is an admission already charged by the router;
    /// otherwise the call is charged to the shared budget here.
    pub(crate) async fn call(
        self: &Arc<Self>,
        cell: &Arc<BlockCell>,
        op: &'static str,
        path: Path,
        data: Value,
        prepaid: Option<structfs_service::Lease>,
    ) -> std::result::Result<Value, Error> {
        let live = self.call_live(cell, op, path, data, prepaid);
        match self.execution_scope() {
            Some(scope) => scope.run(live).await,
            None => live.await,
        }
    }

    pub(crate) fn admit_route(
        &self,
        key: &BlockId,
        path: &Path,
        data: Option<&Record>,
    ) -> std::result::Result<structfs_service::Lease, Error> {
        self.call_budget.acquire_record(key, path, data)
    }

    async fn call_live(
        self: &Arc<Self>,
        cell: &Arc<BlockCell>,
        op: &'static str,
        path: Path,
        data: Value,
        prepaid: Option<structfs_service::Lease>,
    ) -> std::result::Result<Value, Error> {
        // A caller cannot tell what's behind the path: dead blocks are
        // "temporarily unavailable", nothing more.
        if cell.state().is_terminal() {
            return Err(Error::overloaded("store temporarily unavailable"));
        }
        let charge = match prepaid {
            Some(lease) => lease,
            None => self.call_budget.acquire(&cell.admission_id, &path, &data)?,
        };
        self.ensure_started(cell)
            .map_err(|e| Error::store("runtime", "start", e.to_string()))?;

        // Under simulation, a block-thread caller parks through the
        // turnstile: the enqueue registered it against the token, the
        // callee's respond makes it runnable during the callee's turn,
        // and there is no wall-clock timeout — a wedge is a detected
        // deadlock, not a timing accident.
        if let (Some(turnstile), Some(me)) = (self.turnstile(), crate::turnstile::current_block()) {
            let rx = cell.enqueue_owned(op, path, data, charge);
            // A dependency on the callee: this park arms deadlock.
            turnstile.park(&me, crate::turnstile::ParkKind::Call);
            let response = rx.await;
            turnstile.wait_turn(&me).await;
            return response.map_err(|_| Error::overloaded("store temporarily unavailable"));
        }
        let timeout = self.timeout;
        let rx = cell.enqueue_owned(op, path, data, charge);
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(response)) => Ok(response),
            // Sender dropped: the block reached a terminal state.
            Ok(Err(_)) => Err(Error::overloaded("store temporarily unavailable")),
            Err(_) => Err(Error::deadline_exceeded(format!(
                "no response within {timeout:?}"
            ))),
        }
    }
}

/// One client's operations on a persistent assembly. Dropping this owner
/// cancels its pending calls, not the instance or other clients. This does not
/// undo guest effects or attribute the guest's internal CPU to this request.
pub struct AssemblyRequest {
    assembly: Arc<AssemblyInstance>,
    scope: crate::ExecutionScope,
    budget: Arc<crate::CallBudget>,
}
impl AssemblyRequest {
    /// Cancel this client's in-flight calls. Not a stop verb: the request
    /// owns no resources of its own (the instance does), so there is nothing
    /// to `close` or `join`; pending and later calls fail `Cancelled`.
    pub fn cancel(&self) {
        self.scope.cancel();
    }
    pub fn budget(&self) -> &Arc<crate::CallBudget> {
        &self.budget
    }
    pub async fn read(&self, path: Path) -> std::result::Result<Option<Value>, Error> {
        self.scope
            .run(async {
                let _charge =
                    self.budget
                        .acquire(&self.assembly.public.admission_id, &path, &Value::Null)?;
                self.assembly.read(path).await
            })
            .await
    }
    pub async fn write(&self, path: Path, data: Value) -> std::result::Result<Path, Error> {
        self.scope
            .run(async {
                let _charge =
                    self.budget
                        .acquire(&self.assembly.public.admission_id, &path, &data)?;
                self.assembly.write(path, data).await
            })
            .await
    }
}
impl Drop for AssemblyRequest {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl AssemblyInstance {
    /// Start a request scope without changing the persistent instance's scope.
    /// Runtime admission is charged separately, so this local budget has no
    /// parent and cannot replace or bypass the runtime's shared budget.
    pub fn request(
        self: &Arc<Self>,
        timeout: Duration,
        limits: crate::CallLimits,
    ) -> AssemblyRequest {
        AssemblyRequest {
            assembly: self.clone(),
            scope: crate::ExecutionScope::new(timeout),
            budget: crate::CallBudget::shared(limits),
        }
    }
}
