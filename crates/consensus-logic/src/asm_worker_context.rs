//! Context impl to instantiate ASM worker with.

use std::sync::Arc;

use anyhow::anyhow;
use bitcoin::block::Header;
use bitcoind_async_client::{client::Client, traits::Reader};
use strata_asm_common::{
    AnchorState, AsmHistoryAccumulatorState, AsmManifest, AsmManifestHash, AuxData,
};
use strata_asm_worker::{
    AnchorStateStore, AuxDataStore, L1DataProvider, ManifestMmrStore, WorkerError, WorkerResult,
};
use strata_btc_types::L1BlockIdBitcoinExt;
use strata_config::redact_bitcoin_rpc_response;
use strata_db_types::DbError;
use strata_identifiers::{Hash, L1_HEIGHT_MMR_PREFILL_LEAF};
use strata_primitives::prelude::*;
use strata_retry::{retry_with_backoff_async, ExponentialBackoff};
use strata_storage::{AsmStateManager, L1BlockManager, MmrIndexHandle};
use tokio::runtime::Handle;
use tracing::{self, error};

#[expect(
    missing_debug_implementations,
    reason = "Inner types don't have Debug implementation"
)]
pub struct AsmWorkerCtx {
    handle: Handle,
    bitcoin_client: Arc<Client>,
    l1man: Arc<L1BlockManager>,
    asmman: Arc<AsmStateManager>,
    /// MMR handle for ASM manifest MMR
    mmr_handle: MmrIndexHandle,
}

impl AsmWorkerCtx {
    pub fn new(
        handle: Handle,
        bitcoin_client: Arc<Client>,
        l1man: Arc<L1BlockManager>,
        asmman: Arc<AsmStateManager>,
        mmr_handle: MmrIndexHandle,
    ) -> Self {
        Self {
            handle,
            bitcoin_client,
            l1man,
            asmman,
            mmr_handle,
        }
    }
}

impl L1DataProvider for AsmWorkerCtx {
    fn get_l1_block(&self, blockid: &L1BlockId) -> WorkerResult<bitcoin::Block> {
        let hash = blockid.to_block_hash();
        let backoff = ExponentialBackoff::new(200, 15, 10, None);
        self.handle.block_on(retry_with_backoff_async(
            "asm_get_l1_block",
            10,
            &backoff,
            || async {
                self.bitcoin_client
                    .get_block(&hash)
                    .await
                    .map_err(redact_bitcoin_rpc_response)
                    .map_err(|e| {
                        tracing::warn!(%blockid, ?e, "failed to fetch L1 block for ASM");
                        WorkerError::MissingL1Block(*blockid)
                    })
            },
        ))
    }

    fn get_l1_block_header(&self, blockid: &L1BlockId) -> WorkerResult<Header> {
        let hash = blockid.to_block_hash();
        let backoff = ExponentialBackoff::new(200, 15, 10, None);
        self.handle.block_on(retry_with_backoff_async(
            "asm_get_l1_block_header",
            10,
            &backoff,
            || async {
                self.bitcoin_client
                    .get_block_header(&hash)
                    .await
                    .map_err(redact_bitcoin_rpc_response)
                    .map_err(|e| {
                        tracing::warn!(%blockid, ?e, "failed to fetch L1 block header for ASM");
                        WorkerError::MissingL1Block(*blockid)
                    })
            },
        ))
    }

    fn get_l1_block_header_at_height(&self, height: L1Height) -> WorkerResult<Header> {
        let backoff = ExponentialBackoff::new(200, 15, 10, None);
        self.handle.block_on(retry_with_backoff_async(
            "asm_get_l1_block_header_at_height",
            10,
            &backoff,
            || async {
                self.bitcoin_client
                    .get_block_header_at(u64::from(height))
                    .await
                    .map_err(redact_bitcoin_rpc_response)
                    .map_err(|e| {
                        tracing::warn!(
                            height,
                            ?e,
                            "failed to fetch L1 block header at height for ASM"
                        );
                        WorkerError::BtcRpc(anyhow!("get_block_header_at({height}): {e}"))
                    })
            },
        ))
    }

    // TODO(STR-3813): maintain a local L1 block-id -> height index instead of
    // round-tripping to the Bitcoin client for every lookup on the hot path.
    fn get_l1_block_height(&self, blockid: &L1BlockId) -> WorkerResult<L1Height> {
        let hash = blockid.to_block_hash();
        let backoff = ExponentialBackoff::new(200, 15, 10, None);
        self.handle.block_on(retry_with_backoff_async(
            "asm_get_l1_block_height",
            10,
            &backoff,
            || async {
                self.bitcoin_client
                    .get_block_height(&hash)
                    .await
                    .map_err(redact_bitcoin_rpc_response)
                    .map_err(|e| {
                        tracing::warn!(%blockid, ?e, "failed to fetch L1 block height for ASM");
                        WorkerError::MissingL1Block(*blockid)
                    })
                    .and_then(|height| {
                        L1Height::try_from(height)
                            .map_err(|_| WorkerError::HeightOutOfRange { height })
                    })
            },
        ))
    }

    fn get_network(&self) -> WorkerResult<bitcoin::Network> {
        self.handle
            .block_on(self.bitcoin_client.network())
            .map_err(redact_bitcoin_rpc_response)
            .map_err(|e| WorkerError::BtcRpc(anyhow!("network: {e}")))
    }

    fn get_bitcoin_tx(&self, txid: &strata_btc_types::BitcoinTxid) -> WorkerResult<RawBitcoinTx> {
        let bitcoin_txid = txid.inner();

        let raw_tx_response = self
            .handle
            .block_on(
                self.bitcoin_client
                    .get_raw_transaction_verbosity_zero(&bitcoin_txid),
            )
            .map_err(redact_bitcoin_rpc_response)
            .map_err(|e| {
                tracing::warn!(?txid, ?e, "Failed to fetch Bitcoin transaction");
                WorkerError::BitcoinTxNotFound(*txid)
            })?;

        let tx = raw_tx_response.0;

        Ok(RawBitcoinTx::from(tx))
    }
}

impl AnchorStateStore for AsmWorkerCtx {
    /// Reads the anchor state alone, not the combined [`AsmExecOutput`].
    ///
    /// The genesis anchor state is written by the worker itself and never has
    /// logs, so going through the combined read would miss it and the worker
    /// would fail to resolve a sync base.
    ///
    /// [`AsmExecOutput`]: strata_db_types::asm::AsmExecOutput
    fn get_latest_anchor_state(&self) -> WorkerResult<Option<AnchorState>> {
        self.asmman
            .fetch_most_recent_anchor_state_blocking()
            .map_err(conv_db_err)
            .map(|entry| entry.map(|(_, state)| state))
    }

    /// Reads the anchor state alone — see [`Self::get_latest_anchor_state`].
    fn get_anchor_state(&self, blockid: &L1BlockCommitment) -> WorkerResult<AnchorState> {
        self.asmman
            .get_anchor_state_blocking(*blockid)
            .map_err(conv_db_err)?
            .ok_or(WorkerError::MissingAsmState(*blockid.blkid()))
    }

    /// Stores the anchor state under the block it was produced by.
    ///
    /// The block's logs are written separately, by
    /// [`put_manifest`](ManifestMmrStore::put_manifest). The worker records the
    /// manifest before this call, so a block's logs are always durable by the
    /// time its anchor state — the commit point — lands.
    fn store_anchor_state(&self, state: &AnchorState) -> WorkerResult<()> {
        self.asmman
            .put_anchor_state_blocking(state.last_processed_block(), state.clone())
            .map_err(conv_db_err)
    }
}

impl ManifestMmrStore for AsmWorkerCtx {
    fn get_manifest(&self, block: &L1BlockCommitment) -> WorkerResult<AsmManifest> {
        self.l1man
            .get_block_manifest(block.blkid())
            .map_err(conv_db_err)?
            .ok_or(WorkerError::MissingManifest(*block))
    }

    /// Persists the manifest and, alongside it, the block's ASM logs.
    ///
    /// The logs are the manifest's own; storing them here keeps them available
    /// under the block key that [`AsmStateManager::get_state_blocking`] reads,
    /// which is where the CSM worker picks them up.
    fn put_manifest(&self, manifest: AsmManifest) -> WorkerResult<()> {
        let block = L1BlockCommitment::new(manifest.height(), *manifest.blkid());
        let logs = manifest.logs().to_vec();

        self.l1man.put_block_data(manifest).map_err(conv_db_err)?;

        self.asmman
            .put_logs_blocking(block, logs)
            .map_err(conv_db_err)
    }

    /// Writes a manifest hash as the height-indexed MMR leaf for `height`.
    ///
    /// With the genesis prefill in place, leaf index equals L1 height. A `height`
    /// at the current end appends; a `height` below it overwrites the existing
    /// leaf and recomputes its ancestors in place without dropping later leaves;
    /// a `height` past the end is rejected to avoid a gap in the height-to-index
    /// mapping.
    ///
    /// In-place overwrites (rather than popping down to `height`) are required by
    /// the ASM worker's reorg repair pass, which walks backward from the sync base
    /// rewriting stale leaves in decreasing height order, and keeps leaves at
    /// higher heights intact across a reorg to a shorter branch. Each write runs
    /// in a single atomic batch, so a crash leaves either the previous or the new
    /// leaf intact and the next sync converges cleanly.
    fn put_manifest_hash(&self, height: u64, hash: AsmManifestHash) -> WorkerResult<()> {
        let leaf = Hash::from(hash);
        self.mmr_handle
            .put_leaf_blocking(height, leaf)
            .map_err(|e| match e {
                DbError::MmrIndexOutOfRange { requested, cur } => {
                    WorkerError::ManifestIndexOutOfBound {
                        index: requested,
                        max: cur,
                    }
                }
                other => {
                    error!(?other, height, "Failed to write manifest hash to MMR");
                    conv_db_err(other)
                }
            })
    }

    /// Seeds the empty MMR with the leaves of the genesis accumulator.
    ///
    /// The genesis accumulator holds one [`L1_HEIGHT_MMR_PREFILL_LEAF`] per height
    /// `0..=genesis_height`. [`MmrIndexHandle`] cannot store an accumulator as
    /// its peaks alone, so this writes those sentinel leaves in batches of
    /// thousands per transaction. It first checks that the accumulator is that
    /// sentinel prefix, so the stored MMR matches the proven one.
    fn seed_manifest_mmr(&self, genesis: &AsmHistoryAccumulatorState) -> WorkerResult<()> {
        let leaf_count = genesis.num_entries();
        if *genesis != AsmHistoryAccumulatorState::new(genesis.last_inserted_height()) {
            return Err(WorkerError::DbError(anyhow!(
                "genesis manifest MMR is not {leaf_count} prefill leaves"
            )));
        }

        self.mmr_handle
            .prefill_repeated_leaves_blocking(Hash::new(L1_HEIGHT_MMR_PREFILL_LEAF), leaf_count)
            .map_err(conv_db_err)
    }

    fn manifest_mmr_leaf_count(&self) -> WorkerResult<u64> {
        self.mmr_handle.get_leaf_count_blocking().map_err(|e| {
            error!(?e, "Failed to read manifest MMR leaf count");
            WorkerError::DbError(anyhow!("{e:?}"))
        })
    }

    fn generate_mmr_proof_at(
        &self,
        index: u64,
        at_leaf_count: u64,
    ) -> WorkerResult<strata_merkle::MerkleProofB32> {
        self.mmr_handle
            .generate_proof_at(index, at_leaf_count)
            .map_err(|e| {
                error!(?e, index, "Failed to generate MMR proof");
                WorkerError::MmrProofFailed { index }
            })
    }

    fn get_manifest_hash(&self, index: u64) -> WorkerResult<AsmManifestHash> {
        self.mmr_handle
            .get_leaf_blocking(index)
            .map_err(|e| {
                error!(?e, index, "Failed to get leaf hash from MMR");
                WorkerError::DbError(anyhow!("{e:?}"))
            })?
            .map(AsmManifestHash::from)
            .ok_or(WorkerError::ManifestHashNotFound { index })
    }
}

impl AuxDataStore for AsmWorkerCtx {
    fn store_aux_data(&self, blockid: &L1BlockCommitment, data: &AuxData) -> WorkerResult<()> {
        self.asmman
            .put_aux_data_blocking(*blockid, data.clone())
            .map_err(conv_db_err)
    }

    fn get_aux_data(&self, blockid: &L1BlockCommitment) -> WorkerResult<AuxData> {
        self.asmman
            .get_aux_data_blocking(*blockid)
            .map_err(conv_db_err)?
            .ok_or(WorkerError::MissingAuxData(*blockid))
    }
}

fn conv_db_err(e: DbError) -> WorkerError {
    WorkerError::DbError(e.into())
}

#[cfg(test)]
mod tests {
    use bitcoind_async_client::Auth;
    use strata_db_store_sled::test_utils::get_test_sled_backend;
    use strata_db_types::MmrId;
    use strata_storage::{create_node_storage, test_runtime_handle};

    use super::*;

    fn setup_ctx() -> AsmWorkerCtx {
        let handle = test_runtime_handle();
        let storage =
            create_node_storage(get_test_sled_backend(), handle.clone()).expect("node storage");
        let client = Arc::new(
            Client::new(
                "http://127.0.0.1:1".to_string(),
                Auth::UserPass("user".to_string(), "pass".to_string()),
                None,
                None,
                None,
            )
            .expect("dummy bitcoin client"),
        );
        AsmWorkerCtx::new(
            handle,
            client,
            storage.l1().clone(),
            storage.asm().clone(),
            storage.mmr_index().get_handle(MmrId::Asm),
        )
    }

    fn manifest_hash(tag: u8) -> AsmManifestHash {
        AsmManifestHash::from([tag; 32])
    }

    fn assert_range_proves(
        ctx: &AsmWorkerCtx,
        acc: &AsmHistoryAccumulatorState,
        start: u64,
        end: u64,
    ) {
        let leaf_count = acc.num_entries();
        for height in start..=end {
            let hash = ctx.get_manifest_hash(height).expect("stored leaf hash");
            let proof = ctx
                .generate_mmr_proof_at(height, leaf_count)
                .expect("mmr proof");
            assert!(
                acc.verify_manifest_leaf(&proof, &hash),
                "leaf at height {height} must verify against accumulator"
            );
        }
    }

    #[test]
    fn test_put_manifest_hash_supports_shorter_reorg_and_backward_repair() {
        let ctx = setup_ctx();
        let genesis_height = 101u64;
        let genesis_acc = AsmHistoryAccumulatorState::new(genesis_height);
        ctx.seed_manifest_mmr(&genesis_acc).expect("seed mmr");

        // Branch A advances through heights 102..=105.
        let mut acc_a = genesis_acc.clone();
        let branch_a = [
            (102, manifest_hash(0xa2)),
            (103, manifest_hash(0xa3)),
            (104, manifest_hash(0xa4)),
            (105, manifest_hash(0xa5)),
        ];
        for (height, hash) in branch_a {
            ctx.put_manifest_hash(height, hash)
                .expect("append branch A leaf");
            acc_a.add_manifest_leaf(hash).expect("add to A accumulator");
        }
        assert_eq!(ctx.manifest_mmr_leaf_count().expect("leaf count"), 106);
        assert_range_proves(&ctx, &acc_a, 102, 105);

        // Reorg onto a shorter branch B that replaces 103..=104; height 105 stays stored.
        let mut acc_b = genesis_acc;
        acc_b
            .add_manifest_leaf(branch_a[0].1)
            .expect("common ancestor 102");
        let branch_b = [(103, manifest_hash(0xb3)), (104, manifest_hash(0xb4))];
        for (height, hash) in branch_b {
            ctx.put_manifest_hash(height, hash)
                .expect("overwrite with branch B");
            acc_b.add_manifest_leaf(hash).expect("add to B accumulator");
        }
        assert_eq!(ctx.manifest_mmr_leaf_count().expect("leaf count"), 106);
        assert_eq!(
            ctx.get_manifest_hash(105).expect("height 105 preserved"),
            branch_a[3].1
        );
        assert_range_proves(&ctx, &acc_b, 102, 104);

        // Reorg back onto A: ASM v0.6.2 repair walks backward rewriting stale leaves 104 then 103.
        ctx.put_manifest_hash(104, branch_a[2].1)
            .expect("repair height 104");
        ctx.put_manifest_hash(103, branch_a[1].1)
            .expect("repair height 103");

        assert_eq!(ctx.manifest_mmr_leaf_count().expect("leaf count"), 106);
        assert_range_proves(&ctx, &acc_a, 102, 105);
    }

    #[test]
    fn test_put_manifest_hash_backward_repair_from_taller_branch_and_rejects_gaps() {
        let ctx = setup_ctx();
        let genesis_height = 101u64;
        let genesis_acc = AsmHistoryAccumulatorState::new(genesis_height);
        ctx.seed_manifest_mmr(&genesis_acc).expect("seed mmr");

        // Branch A: 102..=105.
        let mut acc_a = genesis_acc;
        let branch_a = [
            (102, manifest_hash(0xa2)),
            (103, manifest_hash(0xa3)),
            (104, manifest_hash(0xa4)),
            (105, manifest_hash(0xa5)),
        ];
        for (height, hash) in branch_a {
            ctx.put_manifest_hash(height, hash).expect("append A");
            acc_a.add_manifest_leaf(hash).expect("add to A");
        }

        // Branch B is taller: 103..=106.
        for (height, tag) in [(103, 0xb3), (104, 0xb4), (105, 0xb5), (106, 0xb6)] {
            ctx.put_manifest_hash(height, manifest_hash(tag))
                .expect("write B");
        }
        assert_eq!(ctx.manifest_mmr_leaf_count().expect("leaf count"), 107);

        // Repair walks backward from A's base (105 -> 104 -> 103).
        for (height, hash) in branch_a[1..].iter().rev() {
            ctx.put_manifest_hash(*height, *hash)
                .expect("backward repair");
        }
        assert_eq!(ctx.manifest_mmr_leaf_count().expect("leaf count"), 107);
        assert_range_proves(&ctx, &acc_a, 102, 105);

        // Writing past the current leaf count is rejected with ManifestIndexOutOfBound.
        assert!(matches!(
            ctx.put_manifest_hash(108, manifest_hash(0xff))
                .expect_err("gap must be rejected"),
            WorkerError::ManifestIndexOutOfBound {
                index: 108,
                max: 107
            }
        ));
    }
}
