use std::sync::Arc;

use strata_asm_common::{AnchorState, AsmLogEntry, AuxData};
use strata_db_types::asm::{AsmDatabase, AsmExecOutput};
use strata_db_types::DbResult;
use strata_primitives::L1BlockCommitment;
use tokio::runtime::Handle;

use crate::ops;

/// A manager for the persistence of [`AsmExecOutput`].
#[expect(
    missing_debug_implementations,
    reason = "Inner types don't have Debug implementation"
)]
pub struct AsmStateManager {
    ops: ops::asm::AsmDataOps,
}

impl AsmStateManager {
    /// Create new instance of [`AsmStateManager`].
    pub fn new(handle: Handle, db: Arc<impl AsmDatabase + 'static>) -> Self {
        let ops = ops::asm::AsmDataOps::new(handle, db);
        Self { ops }
    }

    /// Returns [`AsmExecOutput`] that corresponds to the "highest" block.
    pub fn fetch_most_recent_state_blocking(
        &self,
    ) -> DbResult<Option<(L1BlockCommitment, AsmExecOutput)>> {
        self.ops.get_latest_asm_state_blocking()
    }

    /// Returns [`AsmExecOutput`] that corresponds to the "highest" block.
    pub async fn fetch_most_recent_state_async(
        &self,
    ) -> DbResult<Option<(L1BlockCommitment, AsmExecOutput)>> {
        self.ops.get_latest_asm_state_async().await
    }

    /// Returns [`AsmExecOutput`] that corresponds to passed block.
    pub fn get_state_blocking(&self, block: L1BlockCommitment) -> DbResult<Option<AsmExecOutput>> {
        self.ops.get_asm_state_blocking(block)
    }

    /// Returns the [`AnchorState`] at `block`, without requiring its logs.
    pub fn get_anchor_state_blocking(
        &self,
        block: L1BlockCommitment,
    ) -> DbResult<Option<AnchorState>> {
        self.ops.get_anchor_state_blocking(block)
    }

    /// Returns the [`AnchorState`] at `block`, without requiring its logs.
    pub async fn get_anchor_state_async(
        &self,
        block: L1BlockCommitment,
    ) -> DbResult<Option<AnchorState>> {
        self.ops.get_anchor_state_async(block).await
    }

    /// Returns the [`AnchorState`] at the highest block, without requiring its logs.
    pub fn fetch_most_recent_anchor_state_blocking(
        &self,
    ) -> DbResult<Option<(L1BlockCommitment, AnchorState)>> {
        self.ops.get_latest_anchor_state_blocking()
    }

    /// Returns the [`AnchorState`] at the highest block, without requiring its logs.
    pub async fn fetch_most_recent_anchor_state_async(
        &self,
    ) -> DbResult<Option<(L1BlockCommitment, AnchorState)>> {
        self.ops.get_latest_anchor_state_async().await
    }

    /// Returns [`AsmExecOutput`] that corresponds to passed block.
    pub async fn get_state_async(
        &self,
        block: L1BlockCommitment,
    ) -> DbResult<Option<AsmExecOutput>> {
        self.ops.get_asm_state_async(block).await
    }

    /// Puts [`AsmExecOutput`] for the given block.
    pub fn put_state_blocking(
        &self,
        block: L1BlockCommitment,
        asm_state: AsmExecOutput,
    ) -> DbResult<()> {
        self.ops.put_asm_state_blocking(block, asm_state)
    }

    /// Puts the [`AnchorState`] half of the given block's ASM state.
    ///
    /// Pairs with [`Self::put_logs_blocking`], which must run first — see
    /// [`AsmDatabase::put_anchor_state`].
    pub fn put_anchor_state_blocking(
        &self,
        block: L1BlockCommitment,
        state: AnchorState,
    ) -> DbResult<()> {
        self.ops.put_anchor_state_blocking(block, state)
    }

    /// Puts the log half of the given block's ASM state.
    pub fn put_logs_blocking(
        &self,
        block: L1BlockCommitment,
        logs: Vec<AsmLogEntry>,
    ) -> DbResult<()> {
        self.ops.put_asm_logs_blocking(block, logs)
    }

    /// Returns [`AsmExecOutput`] entries starting from a given block up to a maximum count.
    ///
    /// Returns entries in ascending order (oldest first). If `from_block` doesn't exist,
    /// starts from the next available block after it.
    pub fn get_states_from_blocking(
        &self,
        from_block: L1BlockCommitment,
        max_count: usize,
    ) -> DbResult<Vec<(L1BlockCommitment, AsmExecOutput)>> {
        self.ops.get_asm_states_from_blocking(from_block, max_count)
    }

    /// Puts [`AuxData`] for the given block.
    pub fn put_aux_data_blocking(&self, block: L1BlockCommitment, data: AuxData) -> DbResult<()> {
        self.ops.put_aux_data_blocking(block, data)
    }

    /// Returns [`AuxData`] that corresponds to passed block.
    pub fn get_aux_data_blocking(&self, block: L1BlockCommitment) -> DbResult<Option<AuxData>> {
        self.ops.get_aux_data_blocking(block)
    }
}
