//! [`AssemblyInstance`]: a running (or runnable) assembly, its store
//! surface, and the host's escape hatches into its blocks.

use std::collections::BTreeMap;
use std::sync::Arc;

use structfs_core_store::{Error, Path, Value};

use super::instantiate::KeyClaim;
use super::RtCtx;
use crate::block::{BlockCell, BlockView};

/// A running (or runnable) assembly.
#[non_exhaustive]
pub struct AssemblyInstance {
    pub(super) shutdown_lock: tokio::sync::Mutex<()>,
    pub(super) provider_owner: structfs_service::Owner,
    /// The assembly's name from its definition.
    pub name: String,
    pub(super) ctx: Arc<RtCtx>,
    pub(super) cells: BTreeMap<String, Arc<BlockCell>>,
    pub(super) public: Arc<BlockCell>,
    pub(super) children: Vec<Arc<AssemblyInstance>>,
    /// Transcript-key claims made for this subtree, so a failed parent
    /// instantiation can release them.
    pub(super) claims: Vec<KeyClaim>,
    /// Assemblies this assembly's blocks spawned through `iso/proc`, so
    /// one shutdown deadline covers them too.
    pub(super) spawned: SpawnedChildren,
}

/// The assemblies an assembly's blocks spawned, held weakly: a released
/// handle's child is shut down by its release, not kept alive here.
pub(crate) type SpawnedChildren = Arc<std::sync::Mutex<Vec<std::sync::Weak<AssemblyInstance>>>>;

/// Record a spawned child, first dropping the entries of children already
/// gone, so a block that spawns and releases in a loop keeps the list at
/// its live children rather than growing it without bound.
pub(crate) fn register_spawned(registry: &SpawnedChildren, child: &Arc<AssemblyInstance>) {
    let mut spawned = registry.lock().unwrap_or_else(|e| e.into_inner());
    spawned.retain(|child| child.strong_count() > 0);
    spawned.push(Arc::downgrade(child));
}

impl std::fmt::Debug for AssemblyInstance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut dbg = f.debug_struct("AssemblyInstance");
        dbg.field("name", &self.name);
        for (name, cell) in &self.cells {
            dbg.field(name, &cell.state().as_str());
        }
        dbg.finish()
    }
}

/// Dropping the last handle to an assembly requests an immediate shutdown
/// of its blocks — nested assemblies and the assemblies its blocks spawned
/// included — so no block runs on unowned (a native block left parked on the
/// blocking pool would keep its Tokio runtime from ever dropping).
///
/// Drop does not wait: the blocks' registrations are released and their
/// driver tasks are joined in the background under the runtime's cleanup
/// supervisor (`Runtime::cleanup_supervisor`), so a driver that does not
/// cooperate shows up in its reports. To wait for the blocks and get a
/// [`ShutdownReport`](super::ShutdownReport), call
/// [`AssemblyInstance::shutdown`] before dropping.
impl Drop for AssemblyInstance {
    fn drop(&mut self) {
        let cells = self.all_cells();
        for cell in &cells {
            cell.request_shutdown(crate::block::ShutdownMode::Immediate);
        }
        for child in self.spawned_children() {
            for cell in child.all_cells() {
                cell.request_shutdown(crate::block::ShutdownMode::Immediate);
            }
        }
        let started: Vec<tokio::task::JoinHandle<()>> = {
            let mut blocks = self.ctx.lock_blocks();
            cells
                .iter()
                .filter_map(|cell| blocks.remove(&cell.id))
                .filter_map(|block| block.task.lock().unwrap_or_else(|e| e.into_inner()).take())
                .collect()
        };
        if started.is_empty() {
            return;
        }
        self.ctx
            .supervise("a dropped assembly's tasks", |_cancel| async move {
                for task in started {
                    task.await
                        .map_err(|e| Error::store("runtime", "drop", e.to_string()))?;
                }
                Ok(())
            });
    }
}

impl AssemblyInstance {
    /// The public block — the assembly's identity from outside.
    pub fn public_cell(&self) -> BlockView {
        BlockView(self.public.clone())
    }

    /// Look up a block by local name.
    pub fn cell(&self, name: &str) -> Option<BlockView> {
        self.cells.get(name).map(|cell| BlockView(cell.clone()))
    }

    /// Read from the assembly's store (its public block).
    pub async fn read(&self, path: Path) -> std::result::Result<Option<Value>, Error> {
        self.ctx.call_read(&self.public, path).await
    }

    /// Write to the assembly's store (its public block).
    pub async fn write(&self, path: Path, data: Value) -> std::result::Result<Path, Error> {
        self.ctx.call_write(&self.public, path, data).await
    }

    /// Park until the public block reaches a terminal state.
    pub async fn wait_public_terminal(&self) {
        self.public.wait_terminal().await
    }

    /// Deliver a signal to a named block's mailbox. False when the block
    /// does not exist, has stopped, or its event budget is full.
    pub fn signal(&self, block: &str, name: impl Into<String>, data: Value) -> bool {
        match self.cells.get(block) {
            Some(cell) => cell.deliver_signal(name, data).is_ok(),
            None => false,
        }
    }

    /// Host escape hatch: read from a named internal block's store.
    ///
    /// Blocks cannot see each other except through wiring; the embedding
    /// host can (for routing and diagnostics, like a gateway mounting
    /// blocks behind HTTP routes).
    pub async fn read_block(
        &self,
        name: &str,
        path: Path,
    ) -> std::result::Result<Option<Value>, Error> {
        let cell = self.named(name)?;
        self.ctx.call_read(cell, path).await
    }

    /// Host escape hatch: write to a named internal block's store.
    pub async fn write_block(
        &self,
        name: &str,
        path: Path,
        data: Value,
    ) -> std::result::Result<Path, Error> {
        let cell = self.named(name)?;
        self.ctx.call_write(cell, path, data).await
    }

    fn named(&self, name: &str) -> std::result::Result<&Arc<BlockCell>, Error> {
        self.cells
            .get(name)
            .ok_or_else(|| Error::invalid_argument(format!("no block '{name}' in this assembly")))
    }

    /// Every cell of this assembly and its nested children, once each. A
    /// nested child's public cell doubles as this assembly's cell for the
    /// nesting block, so it is listed by identity, not by position.
    pub(super) fn all_cells(&self) -> Vec<Arc<BlockCell>> {
        let mut seen = std::collections::BTreeSet::new();
        let mut cells = Vec::new();
        self.collect_cells(&mut seen, &mut cells);
        cells
    }

    fn collect_cells(
        &self,
        seen: &mut std::collections::BTreeSet<crate::block::BlockId>,
        cells: &mut Vec<Arc<BlockCell>>,
    ) {
        for cell in self.cells.values() {
            if seen.insert(cell.id.clone()) {
                cells.push(cell.clone());
            }
        }
        for child in &self.children {
            child.collect_cells(seen, cells);
        }
    }

    /// The live assemblies this subtree's blocks spawned through `iso/proc`.
    pub(super) fn spawned_children(&self) -> Vec<Arc<AssemblyInstance>> {
        let mut live: Vec<Arc<AssemblyInstance>> = {
            let mut spawned = self.spawned.lock().unwrap_or_else(|e| e.into_inner());
            spawned.retain(|child| child.strong_count() > 0);
            spawned
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .collect()
        };
        for child in &self.children {
            live.extend(child.spawned_children());
        }
        live
    }

    pub(super) fn provider_owners(&self) -> Vec<structfs_service::OwnerHandle> {
        let mut owners = vec![self.provider_owner.handle()];
        for child in &self.children {
            owners.extend(child.provider_owners());
        }
        owners
    }
}
