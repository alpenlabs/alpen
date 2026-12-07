//! Shared test helpers for the CSM worker.

use std::{collections::HashMap, sync::Arc};

use bitcoin::Block;
use strata_asm_checkpoint_types::CheckpointPayload;
use strata_asm_common::{AnchorState, AuxData};
use strata_csm_types::{CheckpointL1Ref, ClientState, ClientUpdateOutput};
use strata_db_types::asm::AsmExecOutput;
use strata_identifiers::Epoch;
use strata_l1_txfmt::MagicBytes;
use strata_primitives::{
    L1Height,
    epoch::EpochCommitment,
    l1::{L1BlockCommitment, L1BlockId},
};
use strata_status::StatusChannel;
use strata_storage::NodeStorage;

use crate::{
    context::CsmWorkerContext,
    errors::{CsmWorkerError, CsmWorkerResult},
};

/// What `get_l1_block` does when called.
enum L1Fetch {
    /// Caller didn't configure a fetch result; panic if requested.
    Unset,
    /// Return an error on any blockid.
    Fail,
    /// Serve preconfigured blocks by blockid.
    Blocks(HashMap<L1BlockId, Block>),
}

/// Test context backed by a real `NodeStorage` and `StatusChannel`.
pub(crate) struct StubCtx {
    storage: Arc<NodeStorage>,
    status_channel: Arc<StatusChannel>,
    finality_depth: u32,
    magic: MagicBytes,
    genesis_l1_block: L1BlockCommitment,
    l1_fetch: L1Fetch,
    /// Canonical ASM states keyed by L1 height, used to serve gap-fill walks.
    canonical_asm_states: HashMap<L1Height, (L1BlockId, AsmExecOutput)>,
    /// Anchor-only ASM states keyed by L1 height (e.g. genesis without logs).
    canonical_anchor_states: HashMap<L1Height, (L1BlockId, AnchorState)>,
    /// Preconfigured ASM aux data keyed by block commitment.
    aux_data: HashMap<L1BlockCommitment, AuxData>,
    /// Canonical block ids keyed by L1 height, for fork-detection lookups that
    /// don't need a full ASM state.
    canonical_blocks: HashMap<L1Height, L1BlockId>,
    /// Height at which `get_canonical_l1_block` should fail, simulating a gap
    /// block that can't be resolved.
    canonical_fail_height: Option<L1Height>,
    /// When set, `put_client_state_update` fails, simulating a commit failure
    /// after a block's logs were processed.
    fail_client_state_update: bool,
}

impl StubCtx {
    pub(crate) fn new(
        storage: Arc<NodeStorage>,
        status_channel: Arc<StatusChannel>,
        finality_depth: u32,
        magic: MagicBytes,
        genesis_l1_block: L1BlockCommitment,
    ) -> Self {
        Self {
            storage,
            status_channel,
            finality_depth,
            magic,
            genesis_l1_block,
            l1_fetch: L1Fetch::Unset,
            canonical_asm_states: HashMap::new(),
            canonical_anchor_states: HashMap::new(),
            aux_data: HashMap::new(),
            canonical_blocks: HashMap::new(),
            canonical_fail_height: None,
            fail_client_state_update: false,
        }
    }

    /// Configures `get_l1_block` to return an error on any blockid.
    pub(crate) fn with_l1_fetch_failure(mut self) -> Self {
        self.l1_fetch = L1Fetch::Fail;
        self
    }

    /// Registers an L1 block to be returned by `get_l1_block`.
    pub(crate) fn with_l1_block(mut self, blockid: L1BlockId, block: Block) -> Self {
        match &mut self.l1_fetch {
            L1Fetch::Blocks(blocks) => {
                blocks.insert(blockid, block);
            }
            _ => {
                let mut blocks = HashMap::new();
                blocks.insert(blockid, block);
                self.l1_fetch = L1Fetch::Blocks(blocks);
            }
        }
        self
    }

    /// Registers an anchor-only ASM state (without logs) at `height`.
    pub(crate) fn with_canonical_anchor_state(
        mut self,
        height: L1Height,
        blkid: L1BlockId,
        anchor: AnchorState,
    ) -> Self {
        self.canonical_anchor_states.insert(height, (blkid, anchor));
        self
    }

    /// Registers ASM aux data for `block`.
    pub(crate) fn with_aux_data(mut self, block: L1BlockCommitment, aux_data: AuxData) -> Self {
        self.aux_data.insert(block, aux_data);
        self
    }

    /// Registers a canonical ASM state at `height` so gap-fill can walk it.
    pub(crate) fn with_canonical_asm_state(
        mut self,
        height: L1Height,
        blkid: L1BlockId,
        state: AsmExecOutput,
    ) -> Self {
        self.insert_canonical_asm_state(height, blkid, state);
        self
    }

    /// Registers a canonical ASM state at `height` after the context has already
    /// been moved into a worker state.
    pub(crate) fn insert_canonical_asm_state(
        &mut self,
        height: L1Height,
        blkid: L1BlockId,
        state: AsmExecOutput,
    ) {
        self.canonical_asm_states.insert(height, (blkid, state));
    }

    /// Registers a canonical block id at `height` for fork-detection lookups.
    pub(crate) fn with_canonical_block(mut self, height: L1Height, blkid: L1BlockId) -> Self {
        self.canonical_blocks.insert(height, blkid);
        self
    }

    /// Makes `get_canonical_l1_block` fail at `height`, simulating an
    /// unresolvable gap block.
    pub(crate) fn with_canonical_failure_at(mut self, height: L1Height) -> Self {
        self.canonical_fail_height = Some(height);
        self
    }

    /// Makes `put_client_state_update` fail, simulating a commit failure after
    /// a block's logs were processed.
    pub(crate) fn with_commit_failure(mut self) -> Self {
        self.fail_client_state_update = true;
        self
    }
}

impl CsmWorkerContext for StubCtx {
    fn put_client_state_update(
        &self,
        block: &L1BlockCommitment,
        output: ClientUpdateOutput,
    ) -> CsmWorkerResult<()> {
        if self.fail_client_state_update {
            return Err(CsmWorkerError::Context(
                "simulated client state update failure".to_string(),
            ));
        }
        self.storage
            .client_state()
            .put_update_blocking(block, output)?;
        Ok(())
    }

    fn publish_client_state(&self, state: ClientState, block: L1BlockCommitment) {
        self.status_channel.update_client_state(state, block);
    }

    fn del_client_state(&self, block: &L1BlockCommitment) -> CsmWorkerResult<()> {
        self.storage.client_state().del_update_blocking(block)?;
        Ok(())
    }

    fn get_client_state_blocks_from(
        &self,
        from_block: L1BlockCommitment,
        max_count: usize,
    ) -> CsmWorkerResult<Vec<L1BlockCommitment>> {
        Ok(self
            .storage
            .client_state()
            .get_updates_from(from_block, max_count)?
            .into_iter()
            .map(|(block, _)| block)
            .collect())
    }

    fn put_checkpoint_l1_observation(
        &self,
        commitment: EpochCommitment,
        payload: CheckpointPayload,
        l1_ref: CheckpointL1Ref,
    ) -> CsmWorkerResult<()> {
        self.storage
            .ol_checkpoint()
            .put_checkpoint_l1_observation_blocking(commitment, payload, l1_ref)?;
        Ok(())
    }

    fn get_l1_block(&self, blockid: &L1BlockId) -> CsmWorkerResult<Block> {
        match &self.l1_fetch {
            L1Fetch::Unset => panic!("test should not fetch L1 block"),
            L1Fetch::Fail => Err(CsmWorkerError::L1Fetch {
                blockid: *blockid,
                cause: "simulated L1 fetch failure".to_string(),
            }),
            L1Fetch::Blocks(blocks) => {
                blocks
                    .get(blockid)
                    .cloned()
                    .ok_or_else(|| CsmWorkerError::MissingData {
                        what: "test L1 block",
                        detail: blockid.to_string(),
                    })
            }
        }
    }

    fn l1_reorg_safe_depth(&self) -> u32 {
        self.finality_depth
    }

    fn magic_bytes(&self) -> MagicBytes {
        self.magic
    }

    fn get_asm_state(&self, block: &L1BlockCommitment) -> CsmWorkerResult<AsmExecOutput> {
        self.canonical_asm_states
            .get(&block.height())
            .filter(|(blkid, _)| blkid == block.blkid())
            .map(|(_, state)| state.clone())
            .ok_or_else(|| CsmWorkerError::MissingData {
                what: "test ASM state",
                detail: block.to_string(),
            })
    }

    fn get_asm_anchor_state(&self, block: &L1BlockCommitment) -> CsmWorkerResult<AnchorState> {
        if let Some((_, anchor)) = self
            .canonical_anchor_states
            .get(&block.height())
            .filter(|(blkid, _)| blkid == block.blkid())
        {
            return Ok(anchor.clone());
        }
        self.canonical_asm_states
            .get(&block.height())
            .filter(|(blkid, _)| blkid == block.blkid())
            .map(|(_, state)| state.state().clone())
            .ok_or_else(|| CsmWorkerError::MissingData {
                what: "test ASM anchor state",
                detail: block.to_string(),
            })
    }

    fn get_aux_data(&self, block: &L1BlockCommitment) -> CsmWorkerResult<AuxData> {
        self.aux_data
            .get(block)
            .cloned()
            .ok_or_else(|| CsmWorkerError::MissingData {
                what: "test ASM aux data",
                detail: format!("{block}; tests that need aux data should use end-to-end fixtures"),
            })
    }

    fn get_canonical_l1_block(
        &self,
        height: L1Height,
    ) -> CsmWorkerResult<Option<L1BlockCommitment>> {
        if self.canonical_fail_height == Some(height) {
            return Err(CsmWorkerError::MissingData {
                what: "canonical L1 block",
                detail: format!("simulated lookup failure at height {height}"),
            });
        }
        Ok(self
            .canonical_blocks
            .get(&height)
            .or_else(|| {
                self.canonical_asm_states
                    .get(&height)
                    .map(|(blkid, _)| blkid)
            })
            .map(|blkid| L1BlockCommitment::new(height, *blkid)))
    }

    fn fetch_most_recent_client_state(
        &self,
    ) -> CsmWorkerResult<Option<(L1BlockCommitment, ClientState)>> {
        Ok(self.storage.client_state().fetch_most_recent_state()?)
    }

    fn get_client_state_at(
        &self,
        block: &L1BlockCommitment,
    ) -> CsmWorkerResult<Option<ClientState>> {
        Ok(self.storage.client_state().get_state_blocking(*block)?)
    }

    fn genesis_l1_block(&self) -> L1BlockCommitment {
        self.genesis_l1_block
    }

    fn get_checkpoint_l1_refs_from(
        &self,
        start_epoch: Epoch,
    ) -> CsmWorkerResult<Vec<(EpochCommitment, CheckpointL1Ref)>> {
        Ok(self
            .storage
            .ol_checkpoint()
            .get_checkpoint_l1_refs_from_blocking(start_epoch)?)
    }

    fn get_checkpoint_payload(
        &self,
        commitment: EpochCommitment,
    ) -> CsmWorkerResult<Option<CheckpointPayload>> {
        Ok(self
            .storage
            .ol_checkpoint()
            .get_checkpoint_l1_observed_payload_blocking(commitment)?)
    }
}
