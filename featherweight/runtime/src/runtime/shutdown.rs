//! One-deadline assembly shutdown and the [`ShutdownReport`] it returns.

use std::time::Duration;

use super::AssemblyInstance;
use crate::block::{BlockId, ShutdownMode};

/// What a shutdown left behind.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct ShutdownReport {
    /// Registrations whose execution tasks have not been joined. Retain host
    /// reservations until a subsequent shutdown reports an empty list.
    pub remaining: Vec<BlockId>,
    /// Owned provider work and cleanup that may outlive guest execution.
    pub providers: Vec<structfs_service::CloseReport>,
}
impl ShutdownReport {
    pub fn complete(&self) -> bool {
        self.remaining.is_empty() && self.providers.iter().all(|p| p.is_quiescent())
    }
}

impl AssemblyInstance {
    /// Synchronously request graceful shutdown of every block. Parked
    /// mailbox reads unblock immediately; use [`AssemblyInstance::shutdown`]
    /// to also wait and escalate.
    pub fn request_shutdown(&self) {
        for cell in self.all_cells() {
            cell.request_shutdown(ShutdownMode::Graceful);
        }
    }

    /// Shut the assembly down
    /// ([spec 05](https://github.com/StructFS/structfs/blob/main/isotope/spec/05-lifecycle.md))
    /// within one deadline, `timeout` from now, for the whole tree.
    ///
    /// Every block is asked to stop gracefully. Blocks still running at
    /// the halfway point are escalated to immediate shutdown (their parked
    /// reads fail and running guests are interrupted). Driver tasks and
    /// provider cleanup are then joined until the deadline. Whatever has
    /// not been joined by then is reported, not waited for: retain host
    /// reservations until a later `shutdown` reports [`ShutdownReport::complete`].
    pub async fn shutdown(&self, timeout: Duration) -> ShutdownReport {
        let _shutdown = self.shutdown_lock.lock().await;
        let start = tokio::time::Instant::now();
        let deadline = start + timeout;
        let escalate_at = start + timeout / 2;
        let cells = self.all_cells();
        for cell in &cells {
            cell.request_shutdown(ShutdownMode::Graceful);
        }
        for cell in &cells {
            let _ = tokio::time::timeout_at(escalate_at, cell.wait_terminal()).await;
        }
        for cell in &cells {
            if !cell.state().is_terminal() {
                cell.request_shutdown(ShutdownMode::Immediate);
            }
        }
        let owners = self.provider_owners();
        for owner in &owners {
            owner.close();
        }
        for cell in &cells {
            let block = self.ctx.lock_blocks().get(&cell.id).cloned();
            let Some(block) = block else { continue };
            let task = block.task.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(mut task) = task {
                if tokio::time::timeout_at(deadline, &mut task).await.is_err() {
                    // A native driver may not cooperate; retain its handle
                    // and registration rather than claim it has stopped.
                    *block.task.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
                    continue;
                }
            }
            if cell.state().is_terminal() {
                self.ctx.lock_blocks().remove(&cell.id);
            }
        }
        let mut providers = Vec::new();
        for owner in owners {
            providers.push(
                owner
                    .join(deadline.saturating_duration_since(tokio::time::Instant::now()))
                    .await,
            );
        }
        let blocks = self.ctx.lock_blocks();
        ShutdownReport {
            providers,
            remaining: cells
                .iter()
                .filter(|cell| blocks.contains_key(&cell.id))
                .map(|cell| cell.id.clone())
                .collect(),
        }
    }
}
