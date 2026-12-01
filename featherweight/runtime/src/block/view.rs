//! [`BlockView`]: the read-only face of a block that embedders and native
//! blocks see.

use std::sync::Arc;

use structfs_core_store::Value;

use super::{BlockCell, BlockId, BlockState, FailurePolicy, ShutdownMode};

/// A read-only view of one block instance: identity, lifecycle, shutdown
/// status, and accounting. Cheap to clone. Nothing reachable through it can
/// change the block — lifecycle transitions, mailbox traffic, and responses
/// belong to the runtime.
#[derive(Clone)]
pub struct BlockView(pub(crate) Arc<BlockCell>);

impl BlockView {
    /// The block's local name within its assembly.
    pub fn name(&self) -> &str {
        &self.0.name
    }

    /// The block's runtime-assigned identity.
    pub fn id(&self) -> &BlockId {
        &self.0.id
    }

    /// The failure policy from the assembly definition.
    pub fn failure_policy(&self) -> FailurePolicy {
        self.0.failure
    }

    /// Current lifecycle state.
    pub fn state(&self) -> BlockState {
        self.0.state()
    }

    /// The last recorded failure message, if any.
    pub fn last_error(&self) -> Option<String> {
        self.0.last_error()
    }

    /// The typed error the block's run failed with, when the runtime knows
    /// its type: a wasm driver's [`crate::RuntimeError`] (a refused seek, a
    /// trap, an exhausted backstop), or a refusal before the block started
    /// such as [`crate::RuntimeError::ReplayKeyMismatch`]. Its `Display` is
    /// [`Self::last_error`]. `None` for a block that has not failed, or
    /// whose failure is known only as a message.
    pub fn last_failure(&self) -> Option<std::sync::Arc<crate::RuntimeError>> {
        self.0.last_failure()
    }

    /// The exit code: what the block declared via `shutdown/complete`,
    /// defaulting to 0 for a clean stop and 1 for failure.
    pub fn exit_code(&self) -> i64 {
        self.0.exit_code()
    }

    /// Terminal-status envelope: `{name, state, code}`.
    pub fn status_value(&self) -> Value {
        self.0.status_value()
    }

    /// The interface the block declared at `iso/self/interface`, if any.
    pub fn interface(&self) -> Option<Value> {
        self.0.interface()
    }

    /// Outstanding response identities and queued mailbox events.
    pub fn pending_counts(&self) -> (usize, usize) {
        self.0.pending_counts()
    }

    /// A snapshot of the block's measured execution usage. The meter is
    /// retained after teardown, so this remains valid for a stopped block.
    pub fn usage(&self) -> crate::ExecutionUsage {
        self.0.usage.snapshot()
    }

    /// The block's signal/timer event budget.
    pub fn event_budget(&self) -> crate::CallBudgetSnapshot {
        self.0.events.snapshot()
    }

    /// Whether shutdown has been requested.
    pub fn shutdown_requested(&self) -> bool {
        self.0.shutdown_requested()
    }

    /// The requested shutdown mode, if any.
    pub fn shutdown_mode(&self) -> Option<ShutdownMode> {
        self.0.shutdown_mode()
    }

    /// Whether the block wrote `iso/shutdown/complete`.
    pub fn shutdown_complete(&self) -> bool {
        self.0.shutdown_complete()
    }

    /// Whether immediate shutdown cancelled the block. Cooperative native
    /// blocks poll this between units of work.
    pub fn is_cancelled(&self) -> bool {
        self.0.cancel.is_cancelled()
    }

    /// Whether the block runs under the deterministic scheduler.
    pub fn simulated(&self) -> bool {
        self.0.simulated()
    }

    /// Park until the block reaches a terminal state.
    pub async fn wait_terminal(&self) {
        self.0.wait_terminal().await
    }
}

impl std::fmt::Debug for BlockView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockView")
            .field("name", &self.0.name)
            .field("id", &self.0.id)
            .field("state", &self.state())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_view_reads_without_mutating() {
        let cell = Arc::new(BlockCell::keyed("kv", FailurePolicy::Isolate, "demo/kv"));
        cell.record_error("boom");
        let view = BlockView(cell.clone());
        assert_eq!(view.name(), "kv");
        assert_eq!(view.id().as_str(), "block:demo/kv");
        assert_eq!(view.failure_policy(), FailurePolicy::Isolate);
        assert_eq!(view.state(), BlockState::Created);
        assert_eq!(view.last_error().as_deref(), Some("boom"));
        assert_eq!(view.pending_counts(), (0, 0));
        assert!(!view.is_cancelled());
        assert!(!view.usage().finished);
        cell.request_shutdown(ShutdownMode::Immediate);
        assert!(view.is_cancelled());
        assert!(view.shutdown_requested());
        assert_eq!(view.state(), BlockState::Stopped);
    }

    #[tokio::test]
    async fn the_view_mirrors_status_and_shutdown() {
        let cell = Arc::new(BlockCell::new("svc", FailurePolicy::FailFast));
        let view = BlockView(cell.clone());
        assert!(!view.simulated());
        assert_eq!(view.interface(), None);
        cell.set_interface(Value::from("iface"));
        assert_eq!(view.interface(), Some(Value::from("iface")));
        assert_eq!(view.event_budget().usage.calls, 0);
        assert_eq!(view.shutdown_mode(), None);
        assert!(!view.shutdown_complete());
        cell.set_state(BlockState::Running);
        cell.request_shutdown(ShutdownMode::Graceful);
        assert_eq!(view.shutdown_mode(), Some(ShutdownMode::Graceful));
        assert_eq!(view.state(), BlockState::Stopping);
        cell.mark_shutdown_complete(7);
        assert!(view.shutdown_complete());
        cell.set_state(BlockState::Stopped);
        view.wait_terminal().await;
        assert_eq!(view.exit_code(), 7);
        let Value::Map(status) = view.status_value() else {
            panic!("expected map")
        };
        assert_eq!(status.get("name"), Some(&Value::from("svc")));
        assert_eq!(status.get("code"), Some(&Value::Integer(7)));
        let debug = format!("{view:?}");
        assert!(
            debug.contains("svc") && debug.contains("Stopped"),
            "{debug}"
        );
    }
}
