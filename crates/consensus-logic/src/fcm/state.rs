use std::{
    collections::{BTreeSet, HashSet, VecDeque},
    iter, mem,
    sync::Arc,
    time,
};

use metrics::{counter, gauge};
use strata_identifiers::{Epoch, Slot};
use strata_ol_chain_types_v1::OLBlockHeaderV1;
use strata_ol_state_container::OLStateContainer;
use strata_primitives::{EpochCommitment, OLBlockCommitment, OLBlockId};
use strata_service::ServiceState;
use tokio::{sync::watch, time::sleep};
use tracing::{debug, warn};

use crate::{
    errors::Error,
    fcm::context::{FcmContext, FcmStorage},
    ol_mmr_reconcile::OLMmrReconcileTarget,
    unfinalized_tracker::UnfinalizedBlockTracker,
};

type CanonicalSuffix = Vec<OLBlockId>;

/// Runtime container for the FCM service.
///
/// The mutable fork-choice state lives in [`FcmInnerState`].
pub(crate) struct FcmServiceState<C: FcmContext> {
    ctx: Arc<C>,
    inner_state: FcmInnerState,
    deferred_retry_tx: Option<watch::Sender<bool>>,
}

impl<C: FcmContext> FcmServiceState<C> {
    pub(crate) fn cur_ol_state(&self) -> Arc<OLStateContainer> {
        self.inner_state.cur_olstate.clone()
    }

    /// Gets the latest finalized epoch observed by FCM.
    ///
    /// This may be newer than [`UnfinalizedBlockTracker::finalized_epoch`] when
    /// CSM has reported a finalized epoch but FCM's finalized epoch has not
    /// advanced to it yet because the terminal block is not finalizable.
    pub(crate) fn latest_observed_finalized_epoch(&self) -> &EpochCommitment {
        self.inner_state
            .epochs_pending_finalization
            .back()
            .unwrap_or(self.inner_state.chain_tracker.finalized_epoch())
    }

    /// Records a finalized epoch observed from FCM's context.
    ///
    /// Returns whether the epoch was queued for FCM finalization.
    pub(crate) fn record_observed_finalized_epoch(&mut self, epoch: EpochCommitment) -> bool {
        let latest_observed_finalized_epoch = self.latest_observed_finalized_epoch();

        if epoch.is_null() {
            warn!("tried to finalize null epoch");
            return false;
        }

        // Some checks to make sure we don't go backwards.
        if latest_observed_finalized_epoch.last_slot() > 0 {
            let epoch_advances = epoch.epoch() > latest_observed_finalized_epoch.epoch();
            let block_advances = epoch.last_slot() > latest_observed_finalized_epoch.last_slot();

            if epoch == *latest_observed_finalized_epoch {
                debug!(
                    ?latest_observed_finalized_epoch,
                    "finalized epoch already observed, ignoring"
                );
                return false;
            }

            if !epoch_advances || !block_advances {
                let epoch_regresses = epoch.epoch() < latest_observed_finalized_epoch.epoch();
                let block_regresses =
                    epoch.last_slot() < latest_observed_finalized_epoch.last_slot();
                if epoch_regresses && block_regresses {
                    warn!(
                        ?latest_observed_finalized_epoch,
                        received = ?epoch,
                        "received out-of-order epoch"
                    );
                } else {
                    warn!(
                        ?latest_observed_finalized_epoch,
                        received = ?epoch,
                        "received inconsistent epoch ordering"
                    );
                }
                return false;
            }
        }

        self.inner_state
            .epochs_pending_finalization
            .push_back(epoch);
        self.record_pending_epochs();

        true
    }

    pub(crate) fn chain_tracker(&self) -> &UnfinalizedBlockTracker {
        &self.inner_state.chain_tracker
    }

    pub(crate) fn cur_best_block(&self) -> OLBlockCommitment {
        self.inner_state.cur_best_block
    }

    /// Returns the latest completed epoch on the selected tip's branch.
    pub(crate) fn latest_completed_epoch(&self) -> EpochCommitment {
        self.inner_state.latest_completed_epoch
    }

    /// Collects ancestors of the current tip, including the tip, oldest first.
    ///
    /// Excludes the finalized anchor.
    ///
    /// Startup repeats their acceptance notifications because a crash can leave a
    /// valid terminal block without its epoch summary. Earlier epochs must complete first.
    pub(crate) fn collect_unfinalized_blocks(&self) -> Result<Vec<OLBlockCommitment>, Error> {
        let tracker = self.chain_tracker();
        construct_validated_parent_chain(tracker, self.cur_best_block())?
            .into_iter()
            .rev()
            .filter(|blkid| blkid != tracker.finalized_tip())
            .map(|blkid| Ok(OLBlockCommitment::new(tracker_slot(tracker, blkid)?, blkid)))
            .collect()
    }

    /// Returns whether `blkid` waits for an upgrade, because it or one of its
    /// ancestors runs an OL spec this binary does not implement.
    pub(crate) fn is_upgrade_blocked(&self, blkid: &OLBlockId) -> bool {
        self.inner_state.upgrade_blocked.contains(blkid)
    }

    /// Records that `blkid` stays unexecuted because it runs an OL spec this
    /// binary does not implement, and logs it the first time.
    pub(crate) fn record_upgrade_required(&mut self, blkid: OLBlockId, err: &anyhow::Error) {
        if self.inner_state.upgrade_blocked.insert(blkid) {
            warn!(
                %blkid,
                %err,
                "not executing block: it runs an OL spec this binary does not implement; upgrade the node"
            );
        }
    }

    /// Records that `blkid` stays unexecuted because its parent waits for an
    /// upgrade, and logs it the first time.
    pub(crate) fn record_upgrade_blocked_child(&mut self, blkid: OLBlockId, parent: OLBlockId) {
        if self.inner_state.upgrade_blocked.insert(blkid) {
            debug!(%blkid, %parent, "not executing block: its parent waits for an upgrade");
        }
    }

    pub(crate) fn take_startup_replay_candidates(&mut self) -> Vec<OLBlockId> {
        mem::take(&mut self.inner_state.startup_replay_candidates)
    }

    pub(crate) fn with_deferred_retry_notifier(mut self, tx: watch::Sender<bool>) -> Self {
        self.deferred_retry_tx = Some(tx);
        self.sync_deferred_retry_notifier();
        self
    }

    pub(crate) fn has_deferred_blocks(&self) -> bool {
        !self.inner_state.deferred_blocks.is_empty()
    }

    pub(crate) fn deferred_block_count(&self) -> usize {
        self.inner_state.deferred_blocks.len()
    }

    pub(crate) fn peek_deferred_block(&self) -> Option<(Slot, OLBlockId)> {
        self.inner_state.deferred_blocks.first().copied()
    }

    /// Queues a block whose sequencer-predicate lookup failed transiently for
    /// automatic retry in ascending slot order.
    pub(crate) fn defer_block(&mut self, slot: Slot, blkid: OLBlockId) {
        if self.inner_state.deferred_blocks.insert((slot, blkid)) {
            self.sync_deferred_retry_notifier();
        }
    }

    pub(crate) fn remove_deferred_block(&mut self, slot: Slot, blkid: OLBlockId) {
        if self.inner_state.deferred_blocks.remove(&(slot, blkid)) {
            self.sync_deferred_retry_notifier();
        }
    }

    fn sync_deferred_retry_notifier(&self) {
        if let Some(tx) = &self.deferred_retry_tx {
            let has_deferred = !self.inner_state.deferred_blocks.is_empty();
            tx.send_if_modified(|current| {
                if *current != has_deferred {
                    *current = has_deferred;
                    true
                } else {
                    false
                }
            });
        }
    }

    pub(crate) fn chain_tracker_mut(&mut self) -> &mut UnfinalizedBlockTracker {
        &mut self.inner_state.chain_tracker
    }

    /// Advances to a child of the selected tip and updates its completed epoch.
    pub(crate) async fn extend_tip_block(
        &mut self,
        block: OLBlockCommitment,
        state: Arc<OLStateContainer>,
        header: &OLBlockHeaderV1,
    ) -> anyhow::Result<()> {
        validate_tip_header(block, header)?;
        let current_tip = self.cur_best_block();
        let actual_parent = *header.parent_blkid();
        if actual_parent != *current_tip.blkid() {
            return Err(
                Error::OLApplyBlockParentMismatch(block, current_tip, actual_parent).into(),
            );
        }
        let latest_completed_epoch = if header.is_terminal() {
            EpochCommitment::from_terminal(header.epoch(), block)
        } else {
            self.latest_completed_epoch()
        };
        self.set_tip_block(block, state, latest_completed_epoch)
            .await
    }

    /// Restores an earlier tip and resolves its completed epoch from that branch.
    pub(crate) async fn restore_tip_block(
        &mut self,
        block: OLBlockCommitment,
        state: Arc<OLStateContainer>,
        header: &OLBlockHeaderV1,
    ) -> anyhow::Result<()> {
        let latest_completed_epoch =
            resolve_latest_completed_epoch(self.ctx(), block, header).await?;
        self.set_tip_block(block, state, latest_completed_epoch)
            .await
    }

    async fn set_tip_block(
        &mut self,
        block: OLBlockCommitment,
        state: Arc<OLStateContainer>,
        latest_completed_epoch: EpochCommitment,
    ) -> anyhow::Result<()> {
        self.inner_state.cur_best_block = block;
        self.inner_state.cur_olstate = state;
        self.inner_state.latest_completed_epoch = latest_completed_epoch;
        gauge!("strata_ol_tip_slot").set(block.slot() as f64);
        self.ctx().update_safe_tip(block).await
    }

    pub(crate) fn find_latest_pending_finalizable_epoch(&self) -> Option<(usize, EpochCommitment)> {
        // the latest epoch which we have processed and is safe to finalize
        // If prev epoch is null return None
        let prev_epoch = self
            .inner_state
            .cur_olstate
            .chainstate()
            .cur_epoch()
            .saturating_sub(1);
        if prev_epoch == 0 {
            return None;
        }
        self.inner_state
            .epochs_pending_finalization
            .iter()
            .enumerate()
            .rev()
            .find(|(_, epoch)| epoch.epoch() <= prev_epoch)
            .map(|(a, b)| (a, *b))
    }

    pub(crate) async fn finalize_epoch(&mut self, epoch: EpochCommitment) -> anyhow::Result<()> {
        // Safety check.
        let fin_epoch = self
            .ctx()
            .last_finalized_epoch()
            .unwrap_or(EpochCommitment::null());
        if epoch.epoch() < fin_epoch.epoch() {
            return Err(Error::FinalizeOldEpoch(epoch, fin_epoch).into());
        }

        // Do the leg work of applying the finalization.
        self.ctx().finalize_epoch(epoch).await?;

        // Now update the in memory bookkeeping about it.
        self.chain_tracker_mut().update_finalized_epoch(&epoch)?;

        // Clear out old pending entries.
        self.clear_pending_epochs(epoch);

        counter!("strata_fcm_epochs_finalized_total").increment(1);
        gauge!("strata_fcm_finalized_epoch").set(epoch.epoch() as f64);
        gauge!("strata_fcm_finalized_slot").set(epoch.last_slot() as f64);

        Ok(())
    }

    fn clear_pending_epochs(&mut self, epoch: EpochCommitment) {
        let epoch_pending_fin = &mut self.inner_state.epochs_pending_finalization;
        while epoch_pending_fin
            .front()
            .is_some_and(|e| e.epoch() <= epoch.epoch())
        {
            epoch_pending_fin
                .pop_front()
                .expect("front checked before popping pending finalized epoch");
        }
        self.record_pending_epochs();
    }

    fn record_pending_epochs(&self) {
        gauge!("strata_fcm_pending_epochs")
            .set(self.inner_state.epochs_pending_finalization.len() as f64);
    }

    pub(crate) async fn get_block_slot(&self, blkid: OLBlockId) -> anyhow::Result<u64> {
        // FIXME(STR-3673): this comes from old code that said "this is horrible but it makes our
        // current use case much faster, see below"
        if blkid == *self.cur_best_block().blkid() {
            return Ok(self.cur_best_block().slot());
        }

        // FIXME(STR-3673): we should have some in-memory cache of blkid->height, although now that
        // we use the manager this is less significant because we're cloning what's already
        // in memory
        //
        // Read the header rather than the full block: a reorg pivot can be the
        // history-base anchor, which exists only as a terminal-header record.
        let header = self
            .ctx()
            .get_ol_header(blkid)
            .await?
            .ok_or(Error::MissingOLBlock(blkid))?;
        Ok(header.slot())
    }
}

impl<C: FcmContext> FcmServiceState<C> {
    pub(crate) fn new(ctx: Arc<C>, inner_state: FcmInnerState) -> Self {
        Self {
            ctx,
            inner_state,
            deferred_retry_tx: None,
        }
    }

    pub(crate) fn ctx(&self) -> &C {
        self.ctx.as_ref()
    }
}

impl<C: FcmContext> ServiceState for FcmServiceState<C> {
    // FIXME(STR-3673): these methods should really be within `Service` trait
    fn name(&self) -> &str {
        "fcm"
    }

    fn span_prefix(&self) -> &str {
        "fcm"
    }
}

#[derive(Debug)]
pub(crate) struct FcmInnerState {
    chain_tracker: UnfinalizedBlockTracker,
    cur_best_block: OLBlockCommitment,
    cur_olstate: Arc<OLStateContainer>,
    /// Latest completed epoch on `cur_best_block`'s branch.
    latest_completed_epoch: EpochCommitment,
    startup_replay_candidates: Vec<OLBlockId>,
    epochs_pending_finalization: VecDeque<EpochCommitment>,
    /// Blocks left unchecked because they or an ancestor run an OL spec this
    /// binary does not implement.
    ///
    /// Only blocks this binary will never execute enter the set, so it is
    /// never pruned. Startup replay rebuilds it, as it replays parents before
    /// their children.
    upgrade_blocked: HashSet<OLBlockId>,
    /// Blocks left unchecked because resolving the active sequencer predicate
    /// failed transiently, ordered by `(slot, blkid)` so parents retry before
    /// children.
    deferred_blocks: BTreeSet<(Slot, OLBlockId)>,
}

impl FcmInnerState {
    pub(crate) fn new(
        chain_tracker: UnfinalizedBlockTracker,
        cur_best_block: OLBlockCommitment,
        cur_olstate: Arc<OLStateContainer>,
        latest_completed_epoch: EpochCommitment,
        startup_replay_candidates: Vec<OLBlockId>,
    ) -> Self {
        Self {
            chain_tracker,
            cur_best_block,
            cur_olstate,
            latest_completed_epoch,
            startup_replay_candidates,
            epochs_pending_finalization: VecDeque::new(),
            upgrade_blocked: HashSet::new(),
            deferred_blocks: BTreeSet::new(),
        }
    }
}

/// Resolves the latest completed epoch on `tip`'s branch.
///
/// A terminal tip completes its own epoch. A nonterminal tip resolves its preceding epoch by
/// ancestry. The supplied header must compute to `tip` before either field is used.
pub(crate) async fn resolve_latest_completed_epoch(
    storage: &(impl FcmStorage + ?Sized),
    tip: OLBlockCommitment,
    tip_header: &OLBlockHeaderV1,
) -> anyhow::Result<EpochCommitment> {
    validate_tip_header(tip, tip_header)?;
    if tip_header.is_terminal() {
        return Ok(EpochCommitment::from_terminal(tip_header.epoch(), tip));
    }
    Ok(storage.find_previous_epoch_commitment(tip_header).await?)
}

fn validate_tip_header(expected: OLBlockCommitment, header: &OLBlockHeaderV1) -> Result<(), Error> {
    let actual = header.compute_block_commitment();
    if actual != expected {
        return Err(Error::OLTipHeaderCommitmentMismatch { expected, actual });
    }
    Ok(())
}

/// Creates the forkchoice manager state from the FCM context.
pub(crate) async fn init_fcm_service_state<C: FcmContext>(
    fcm_ctx: Arc<C>,
) -> anyhow::Result<FcmServiceState<C>> {
    // Load data about the last finalized block so we can use that to initialize
    // the finalized tracker.

    let genesis_blkid = loop {
        if let Some(blkcommt) = fcm_ctx.get_canonical_block_at(0).await? {
            break *blkcommt.blkid();
        }
        let _ = sleep(time::Duration::from_secs(1)).await;
    };

    let finalized_epoch = fcm_ctx
        .last_finalized_epoch()
        .unwrap_or(EpochCommitment::new(0, 0, genesis_blkid));

    debug!(?finalized_epoch, "loading from finalized block...");

    // Populate the unfinalized block tracker.
    let mut chain_tracker = UnfinalizedBlockTracker::new_empty(finalized_epoch);
    let startup_replay_candidates = chain_tracker
        .load_unfinalized_ol_blocks_async(fcm_ctx.as_ref())
        .await?;

    let cur_tip_block = determine_start_tip(&chain_tracker, fcm_ctx.as_ref()).await?;
    debug!(?chain_tracker, "init chain tracker");

    // Update the canonical blocks index just in case this might have drifted during the restarts.
    reconcile_canonical_blocks_index(&chain_tracker, cur_tip_block, fcm_ctx.as_ref()).await?;

    // Load in that block's OL state and header-derived epoch.
    let tip_commitment = cur_tip_block;
    let tip_header = fcm_ctx
        .get_ol_header(*tip_commitment.blkid())
        .await?
        .ok_or(Error::MissingOLBlock(*tip_commitment.blkid()))?;
    let latest_completed_epoch =
        resolve_latest_completed_epoch(fcm_ctx.as_ref(), tip_commitment, &tip_header).await?;
    let tip_epoch = tip_header.epoch();
    let ol_state = fcm_ctx
        .get_toplevel_ol_state(tip_commitment)
        .await?
        .ok_or(Error::MissingOLState(tip_commitment))?;
    let history_base = fcm_ctx.get_history_base().await?;
    let rejected_indexing_blocks = collect_rejected_indexing_blocks_for_target(
        cur_tip_block,
        tip_epoch,
        history_base,
        fcm_ctx.as_ref(),
    )
    .await?;

    fcm_ctx
        .reconcile_ol_mmr_index(OLMmrReconcileTarget::new(
            cur_tip_block,
            tip_epoch,
            ol_state.clone(),
            rejected_indexing_blocks,
        ))
        .await?;

    let fcm_inner = FcmInnerState::new(
        chain_tracker,
        cur_tip_block,
        ol_state,
        latest_completed_epoch,
        startup_replay_candidates,
    );
    gauge!("strata_ol_tip_slot").set(cur_tip_block.slot() as f64);
    gauge!("strata_fcm_finalized_epoch").set(finalized_epoch.epoch() as f64);
    gauge!("strata_fcm_finalized_slot").set(finalized_epoch.last_slot() as f64);
    gauge!("strata_fcm_pending_epochs").set(0.0);

    // Actually assemble the forkchoice manager state.
    Ok(FcmServiceState::new(fcm_ctx, fcm_inner))
}

/// Determines the starting chain tip by choosing the highest-slot tip.
///
/// If multiple tips share the highest slot, the previously persisted canonical
/// block wins. If no highest-slot tip matches the persisted canonical index,
/// the lowest ordered block ID wins as a deterministic fallback.
async fn determine_start_tip(
    unfin: &UnfinalizedBlockTracker,
    storage: &(impl FcmStorage + ?Sized),
) -> Result<OLBlockCommitment, Error> {
    // Unfinalized block tracker only loads blocks which are valid and exist in db so no need to
    // check for db existence at this point.
    let Some(max_slot) = unfin.chain_tip_blocks_iter().map(|tip| tip.slot()).max() else {
        return Err(Error::FcmNoChainTips);
    };

    let canonical_at_max_slot = storage.get_canonical_block_at(max_slot).await?;

    unfin
        .chain_tip_blocks_iter()
        .filter(|tip| tip.slot() == max_slot)
        .max_by(|a, b| {
            let a_is_canonical = Some(*a.blkid()) == canonical_at_max_slot.map(|c| *c.blkid());
            let b_is_canonical = Some(*b.blkid()) == canonical_at_max_slot.map(|c| *c.blkid());
            a_is_canonical
                .cmp(&b_is_canonical)
                .then_with(|| b.blkid().cmp(a.blkid()))
        })
        .ok_or(Error::FcmNoChainTips)
}

/// Rewrites the canonical index to match the reconstructed chain.
///
/// Only the unfinalized suffix is rewritten; slots at or below the finalized tip are left untouched
/// since finalized history never forks.
pub(crate) async fn reconcile_canonical_blocks_index(
    unfin: &UnfinalizedBlockTracker,
    tip: OLBlockCommitment,
    storage: &(impl FcmStorage + ?Sized),
) -> Result<(), Error> {
    let (pivot_slot, canon_blocks) = canonical_blocks_from_tip(unfin, tip, storage).await?;
    let Some(start_slot) = pivot_slot.checked_add(1) else {
        // An empty suffix at the max slot means nothing above the tip to truncate.
        if canon_blocks.is_empty() {
            return Ok(());
        }
        return Err(Error::FcmCanonicalSuffixAboveMaxSlot(pivot_slot));
    };
    storage
        .replace_canonical_suffix_from(start_slot, canon_blocks)
        .await?;
    Ok(())
}

/// Finds block-attributed OL state-indexing rows rejected by the selected target.
///
/// FCM calls this after repairing the canonical block index. Each target-epoch
/// slot on the selected chain must match the repaired canonical row; stored
/// blocks at those slots that are not canonical are rejected by the target.
async fn collect_rejected_indexing_blocks_for_target(
    target_block: OLBlockCommitment,
    target_epoch: Epoch,
    history_base: Option<EpochCommitment>,
    storage: &(impl FcmStorage + ?Sized),
) -> Result<BTreeSet<OLBlockCommitment>, Error> {
    let target_epoch_block_commitments = collect_target_epoch_block_commitments_from_tip(
        target_block,
        target_epoch,
        history_base,
        storage,
    )
    .await?;
    let mut rejected_blocks = BTreeSet::new();

    for target_epoch_block in target_epoch_block_commitments {
        let slot = target_epoch_block.slot();
        let canonical_block = storage
            .get_canonical_block_at(slot)
            .await?
            .ok_or_else(|| Error::Other(format!("missing canonical OL block at slot {slot}")))?;
        if canonical_block != target_epoch_block {
            return Err(Error::Other(format!(
                "canonical OL block {canonical_block} at slot {slot} does not match target chain block {target_epoch_block}"
            )));
        }

        for blkid in storage.get_blocks_at_height(slot).await? {
            let block = OLBlockCommitment::new(slot, blkid);
            if block != canonical_block {
                rejected_blocks.insert(block);
            }
        }
    }

    Ok(rejected_blocks)
}

/// Walks the selected target chain through the target epoch.
///
/// The walk stops at the history base because promoted checkpoint-sync
/// datadirs may retain only the anchor header/state, not older intra-epoch
/// parents.
async fn collect_target_epoch_block_commitments_from_tip(
    target_block: OLBlockCommitment,
    target_epoch: Epoch,
    history_base: Option<EpochCommitment>,
    storage: &(impl FcmStorage + ?Sized),
) -> Result<Vec<OLBlockCommitment>, Error> {
    let mut block_commitments = Vec::new();
    let mut blkid = *target_block.blkid();
    let mut child_slot = None;
    let history_base_block = history_base.map(|base| base.to_block_commitment());

    loop {
        let header = storage
            .get_ol_header(blkid)
            .await?
            .ok_or(Error::MissingOLBlock(blkid))?;
        ensure_parent_slot_descends(header.slot(), child_slot, target_block)?;
        if header.epoch() != target_epoch {
            break;
        }

        let commitment = OLBlockCommitment::new(header.slot(), blkid);
        block_commitments.push(commitment);
        if Some(commitment) == history_base_block || header.slot() == 0 {
            break;
        }
        child_slot = Some(header.slot());
        blkid = *header.parent_blkid();
    }

    Ok(block_commitments)
}

/// Walks from `tip` toward the finalized tip until it reaches the first block
/// already recorded as canonical.
async fn canonical_blocks_from_tip(
    unfin: &UnfinalizedBlockTracker,
    tip: OLBlockCommitment,
    storage: &(impl FcmStorage + ?Sized),
) -> Result<(Slot, CanonicalSuffix), Error> {
    let parent_chain = construct_validated_parent_chain(unfin, tip)?;
    let finalized_tip = *unfin.finalized_tip();

    if parent_chain.last() != Some(&finalized_tip) {
        return Err(Error::FcmCanonicalChainNotFinalized {
            tip: *tip.blkid(),
            finalized_tip,
        });
    }

    let mut suffix = Vec::new();

    for blkid in parent_chain {
        let slot = tracker_slot(unfin, blkid)?;

        let canonical = storage.get_canonical_block_at(slot).await?;
        if canonical.map(|c| *c.blkid()) == Some(blkid) {
            suffix.reverse();
            return Ok((slot, suffix));
        }

        if blkid == finalized_tip {
            let finalized_slot = unfin.finalized_epoch().last_slot();
            return Err(Error::FcmCanonicalFinalizedMismatch {
                finalized_slot,
                canonical,
                finalized_tip,
            });
        }

        suffix.push(blkid);
    }

    unreachable!("validated parent chain always includes the finalized tip")
}

fn construct_validated_parent_chain(
    unfin: &UnfinalizedBlockTracker,
    tip: OLBlockCommitment,
) -> Result<Vec<OLBlockId>, Error> {
    let mut chain = Vec::new();
    let mut child_slot: Option<Slot> = None;
    let parent_chain =
        iter::successors(Some(*tip.blkid()), |blkid| unfin.get_parent(blkid).copied());

    for blkid in parent_chain {
        let slot = tracker_slot(unfin, blkid)?;
        ensure_parent_slot_descends(slot, child_slot, tip)?;
        child_slot = Some(slot);
        chain.push(blkid);
    }

    Ok(chain)
}

fn tracker_slot(unfin: &UnfinalizedBlockTracker, blkid: OLBlockId) -> Result<Slot, Error> {
    unfin
        .get_slot(&blkid)
        .ok_or(Error::FcmCanonicalTrackerMissingBlock(blkid))
}

fn ensure_parent_slot_descends(
    parent_slot: Slot,
    child_slot: Option<Slot>,
    tip: OLBlockCommitment,
) -> Result<(), Error> {
    if let Some(child_slot) = child_slot {
        if parent_slot >= child_slot {
            return Err(Error::FcmCanonicalParentSlotNotDescending {
                parent_slot,
                child_slot,
                tip,
            });
        }
    }

    Ok(())
}
