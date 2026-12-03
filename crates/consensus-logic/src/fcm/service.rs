use std::{marker::PhantomData, sync::Arc, time::Duration};

use anyhow::Context;
use metrics::{counter, histogram};
use serde::Serialize;
use strata_chain_worker::WorkerError;
use strata_csm_types::CheckpointState;
use strata_db_types::ol_block::BlockStatus;
use strata_identifiers::Slot;
use strata_ol_chain_types_v1::{
    sequencer_predicate_requires_signature, verify_sequencer_predicate_signature, OLBlockV1,
};
use strata_predicate::PredicateKey;
use strata_primitives::{Buf32, EpochCommitment, OLBlockCommitment, OLBlockId};
use strata_service::{AsyncService, Response, Service, ServiceBuilder, ServiceMonitor};
use strata_status::OLSyncStatus;
use strata_tasks::TaskExecutor;
use tokio::sync::{
    mpsc::{channel as mpsc_channel, Sender},
    watch,
};
use tracing::{debug, error, info, trace, warn};

use super::state::init_fcm_service_state;
use crate::{
    errors::Error,
    fcm::{
        context::{FcmContext, FcmStorage},
        input::{FcmEvent, DEFAULT_DEFERRED_BLOCK_RETRY_INTERVAL},
        state::FcmServiceState,
    },
    message::ForkChoiceMessage,
    tip_update::{compute_tip_update, TipUpdate},
    FcmInput,
};

#[derive(Clone, Debug)]
pub struct FcmServiceHandle {
    fcm_tx: Sender<ForkChoiceMessage>,
    service_monitor: ServiceMonitor<FcmStatus>,
}

impl FcmServiceHandle {
    pub fn submit_chain_tip_msg_blocking(&self, msg: ForkChoiceMessage) -> bool {
        self.fcm_tx.blocking_send(msg).is_ok()
    }

    pub async fn submit_chain_tip_msg_async(&self, msg: ForkChoiceMessage) -> bool {
        self.fcm_tx.send(msg).await.is_ok()
    }

    pub fn fcm_status(&self) -> FcmStatus {
        self.service_monitor.get_current()
    }
}

pub async fn start_fcm_service<C: FcmContext>(
    fcm_ctx: Arc<C>,
    checkpoint_state_rx: watch::Receiver<CheckpointState>,
    texec: Arc<TaskExecutor>,
) -> anyhow::Result<FcmServiceHandle> {
    start_fcm_service_with_retry_interval(
        fcm_ctx,
        checkpoint_state_rx,
        texec,
        DEFAULT_DEFERRED_BLOCK_RETRY_INTERVAL,
    )
    .await
}

async fn start_fcm_service_with_retry_interval<C: FcmContext>(
    fcm_ctx: Arc<C>,
    checkpoint_state_rx: watch::Receiver<CheckpointState>,
    texec: Arc<TaskExecutor>,
    deferred_retry_interval: Duration,
) -> anyhow::Result<FcmServiceHandle> {
    // initialize fcm state
    let (deferred_retry_tx, deferred_retry_rx) = watch::channel(false);
    let fcm_state = init_fcm_service_state(fcm_ctx)
        .await?
        .with_deferred_retry_notifier(deferred_retry_tx);

    let (fcm_tx, fcm_rx) = mpsc_channel::<ForkChoiceMessage>(64);
    let fcm_input = FcmInput::new(fcm_rx, checkpoint_state_rx)
        .with_deferred_retry(deferred_retry_rx, deferred_retry_interval);

    let service_monitor = ServiceBuilder::<FcmService<C>, FcmInput>::new()
        .with_state(fcm_state)
        .with_input(fcm_input)
        .launch_async("fcm", texec.as_ref())
        .await?;

    Ok(FcmServiceHandle {
        service_monitor,
        fcm_tx,
    })
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FcmService<C: FcmContext>(PhantomData<C>);

#[derive(Clone, Debug, Serialize)]
pub struct FcmStatus;

impl<C: FcmContext> Service for FcmService<C> {
    type Msg = FcmEvent;
    type State = FcmServiceState<C>;
    type Status = FcmStatus;

    fn get_status(_s: &Self::State) -> Self::Status {
        FcmStatus
    }
}

impl<C: FcmContext> AsyncService for FcmService<C> {
    async fn on_launch(state: &mut Self::State) -> anyhow::Result<()> {
        // A crash after marking a terminal block valid can leave its epoch summary
        // missing. Repeat BlockAccepted in chain order so the worker creates missing
        // summaries before unchecked-block replay; it skips summaries already stored.
        let accepted_blocks = state.collect_unfinalized_blocks()?;
        for block in &accepted_blocks {
            state
                .ctx()
                .handle_accepted_block(*block)
                .await
                .with_context(|| {
                    format!("failed to complete startup acceptance for OL block {block}")
                })?;
        }
        if !accepted_blocks.is_empty() {
            // The builder may have started before missing summaries were restored.
            // Wake it even when there are no unchecked blocks to replay.
            publish_sync_status(state).await?;
        }

        let startup_replay_candidates = state.take_startup_replay_candidates();
        if startup_replay_candidates.is_empty() {
            return Ok(());
        }

        let replay_candidate_count = startup_replay_candidates.len();
        for blkid in startup_replay_candidates {
            let msg = ForkChoiceMessage::NewBlock(blkid);
            process_fc_message(&msg, state)
                .await
                .with_context(|| format!("failed to replay startup OL block {blkid}"))?;
        }

        debug!(
            replay_candidate_count,
            "processed startup replay candidates"
        );
        Ok(())
    }

    async fn before_shutdown(
        _state: &mut Self::State,
        _err: Option<&anyhow::Error>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    async fn process_input(
        fcm_state: &mut Self::State,
        input: Self::Msg,
    ) -> anyhow::Result<Response> {
        match &input {
            FcmEvent::NewFcmMsg(m) => process_fc_message(m, fcm_state).await?,
            FcmEvent::NewStateUpdate => {
                retry_deferred_blocks(fcm_state).await?;
                handle_new_state_update(fcm_state).await?;
            }
            FcmEvent::RetryDeferredBlocks => retry_deferred_blocks(fcm_state).await?,
            FcmEvent::Abort => return Ok(Response::ShouldExit),
        };
        Ok(Response::Continue)
    }
}

async fn process_fc_message<C: FcmContext>(
    msg: &ForkChoiceMessage,
    fcm_state: &mut FcmServiceState<C>,
) -> anyhow::Result<()> {
    match msg {
        ForkChoiceMessage::NewBlock(blkid) => {
            strata_common::check_bail_trigger(strata_common::BAIL_FCM_NEW_BLOCK);

            let block_bundle = fcm_state
                .ctx()
                .get_ol_block(*blkid)
                .await?
                .ok_or(Error::MissingOLBlock(*blkid))?;

            let slot = block_bundle.header().slot();
            info!(%slot, %blkid, "processing new block");

            // If earlier blocks are already deferred waiting on sequencer-predicate
            // recovery, enqueue this block and drain in ascending slot order so
            // children never execute ahead of deferred parents.
            if fcm_state.has_deferred_blocks() {
                fcm_state.defer_block(slot, *blkid);
                return retry_deferred_blocks(fcm_state).await;
            }

            // A block whose parent waits for an upgrade cannot execute either,
            // and is not invalid. It stays unchecked like its parent.
            let parent_blkid = *block_bundle.header().parent_blkid();
            if fcm_state.is_upgrade_blocked(&parent_blkid) {
                fcm_state.record_upgrade_blocked_child(*blkid, parent_blkid);
                return Ok(());
            }

            // Resolve the active sequencer predicate before deciding block validity.
            // A canonical ASM lookup failure does not mean the proposal itself is
            // invalid; leave the block unchecked and queue it for automatic retry
            // without crashing FCM.
            let sequencer_predicate = match fcm_state.ctx().sequencer_predicate().await {
                Ok(predicate) => predicate,
                Err(err) => {
                    fcm_state.defer_block(slot, *blkid);
                    warn!(
                        %slot,
                        %blkid,
                        %err,
                        "failed to resolve sequencer predicate, deferring block for retry"
                    );
                    return Ok(());
                }
            };

            process_new_block_with_predicate(
                fcm_state,
                *blkid,
                &block_bundle,
                &sequencer_predicate,
            )
            .await?;
        }
    }

    Ok(())
}

/// Retries blocks previously deferred due to transient sequencer-predicate
/// lookup failures, in ascending `(slot, blkid)` order.
async fn retry_deferred_blocks<C: FcmContext>(
    fcm_state: &mut FcmServiceState<C>,
) -> anyhow::Result<()> {
    while let Some((slot, blkid)) = fcm_state.peek_deferred_block() {
        let sequencer_predicate = match fcm_state.ctx().sequencer_predicate().await {
            Ok(predicate) => predicate,
            Err(err) => {
                warn!(
                    %slot,
                    %blkid,
                    %err,
                    deferred_count = fcm_state.deferred_block_count(),
                    "sequencer predicate lookup still failing, keeping deferred blocks queued"
                );
                return Ok(());
            }
        };

        if matches!(
            fcm_state.ctx().get_block_status(blkid).await?,
            Some(BlockStatus::Valid | BlockStatus::Invalid)
        ) {
            fcm_state.remove_deferred_block(slot, blkid);
            debug!(
                %slot,
                %blkid,
                "skipping deferred retry for already-checked block"
            );
            continue;
        }

        let block_bundle = fcm_state
            .ctx()
            .get_ol_block(blkid)
            .await?
            .ok_or(Error::MissingOLBlock(blkid))?;

        fcm_state.remove_deferred_block(slot, blkid);
        info!(%slot, %blkid, "retrying deferred block");
        process_new_block_with_predicate(fcm_state, blkid, &block_bundle, &sequencer_predicate)
            .await?;
    }

    Ok(())
}

async fn process_new_block_with_predicate<C: FcmContext>(
    fcm_state: &mut FcmServiceState<C>,
    blkid: OLBlockId,
    block_bundle: &OLBlockV1,
    sequencer_predicate: &PredicateKey,
) -> anyhow::Result<()> {
    let slot = block_bundle.header().slot();

    // A block whose parent waits for an upgrade cannot execute either,
    // and is not invalid. It stays unchecked like its parent.
    let parent_blkid = *block_bundle.header().parent_blkid();
    if fcm_state.is_upgrade_blocked(&parent_blkid) {
        fcm_state.record_upgrade_blocked_child(blkid, parent_blkid);
        return Ok(());
    }

    let ok = match handle_new_block(fcm_state, block_bundle, sequencer_predicate).await {
        Ok(v) => v,
        // The block is not invalid: this binary cannot run its spec.
        // It stays unchecked, so an upgraded binary executes it on
        // startup replay.
        Err(e) if is_upgrade_required(&e) => {
            fcm_state.record_upgrade_required(blkid, &e);
            return Ok(());
        }
        Err(e) => {
            // Really we shouldn't emit this error unless there's a
            // problem checking the block in general and it could be
            // valid or invalid, but we're kinda sloppy with errors
            // here so let's try to avoid crashing the FCM task?
            error!(
                %slot,
                %blkid,
                err = ?e,
                "error processing block, interpreting as invalid"
            );
            false
        }
    };

    let status = if ok {
        BlockStatus::Valid
    } else {
        // Emit invalid block warning.
        warn!(%blkid, "rejecting invalid block");
        BlockStatus::Invalid
    };

    let block = OLBlockCommitment::new(slot, blkid);
    set_block_status_and_clear_invalid_high_watermark(fcm_state, block_bundle, block, status)
        .await?;
    if ok {
        // Summary consumers must only start after FCM finishes processing
        // the block and durably marks it valid. A failure here must not
        // turn an accepted block into an invalid block.
        fcm_state.ctx().handle_accepted_block(block).await?;

        if let Err(err) = handle_epoch_finalization(fcm_state).await {
            error!(%err, "failed to finalize epoch");
        }
        publish_sync_status(fcm_state).await?;
        counter!("strata_fcm_blocks_accepted_total").increment(1);
    } else {
        counter!("strata_fcm_blocks_rejected_total").increment(1);
    }

    Ok(())
}

async fn set_block_status_and_clear_invalid_high_watermark<C: FcmContext>(
    fcm_state: &FcmServiceState<C>,
    bundle: &OLBlockV1,
    block: OLBlockCommitment,
    status: BlockStatus,
) -> anyhow::Result<bool> {
    let updated = fcm_state
        .ctx()
        .set_block_status(*block.blkid(), status)
        .await?;

    if matches!(status, BlockStatus::Invalid) {
        // TODO(STR-2141): `BlockStatus::Invalid` also represents local execution failures.
        // Revisit high-watermark clearing once FCM distinguishes consensus-invalid blocks
        // from transient execution failures.

        // Let chain worker clean up before replacement generation can resume.
        // Signal every rejected block; it owns any epoch-summary work.
        fcm_state
            .ctx()
            .handle_rejected_block(block)
            .await
            .context("failed to handle rejected OL block")?;

        // The cleanup below only applies to the block the sequencer is
        // currently stuck on. An invalid block that is not the high-watermark
        // (e.g. a stale or forked proposal arriving after a valid block at
        // this slot was accepted) must not trigger a rollback: the indexing
        // rows past its parent slot belong to the accepted canonical chain.
        let high_watermark = fcm_state.ctx().get_block_high_watermark().await?;
        if high_watermark != Some(block) {
            debug!(%block, "invalid OL block is not the high-watermark; skipping indexing rollback");
            return Ok(updated);
        }

        // Drop any state-indexing writes the rejected block persisted before
        // it failed, so a replacement block at this slot doesn't conflict
        // against the indexing high-watermark. The high-watermark is advanced
        // when a block is stored and execution follows storage, so with the
        // rejected block at the high-watermark the epoch's indexing writes
        // past its parent slot can only be its own. Must land before the
        // high-watermark clear below, since the clear is what unblocks
        // building the replacement.
        let cutoff = OLBlockCommitment::new(
            block.slot().saturating_sub(1),
            *bundle.header().parent_blkid(),
        );
        fcm_state
            .ctx()
            .rollback_block_state_indexing(bundle.header().epoch(), cutoff)
            .await
            .inspect_err(|err| {
                error!(
                    %block,
                    %err,
                    "failed to roll back state indexing for invalid OL block; replacement generation for this slot remains blocked"
                );
            })
            .context("failed to roll back state indexing for invalid OL block")?;

        let cleared = fcm_state
            .ctx()
            .clear_block_high_watermark(block)
            .await
            .inspect_err(|err| {
                error!(
                    %block,
                    %err,
                    "failed to clear high-watermark for invalid OL block; replacement generation for this slot remains blocked"
                );
            })
            .context("failed to clear invalid OL block high-watermark")?;
        if cleared {
            info!(%block, "cleared invalid OL block high-watermark");
        }
    }

    Ok(updated)
}

async fn handle_new_state_update<C: FcmContext>(
    fcm_state: &mut FcmServiceState<C>,
) -> anyhow::Result<()> {
    let Some(observed_finalized_epoch) = fcm_state.ctx().last_finalized_epoch() else {
        debug!("got new CSM state, but finalized epoch still unset, ignoring");
        return Ok(());
    };

    let current_finalized_epoch = *fcm_state.chain_tracker().finalized_epoch();
    if observed_finalized_epoch == current_finalized_epoch {
        debug!(
            ?current_finalized_epoch,
            ?observed_finalized_epoch,
            "no new finalized epoch in CSM update"
        );
        return Ok(());
    }

    let latest_observed_finalized_epoch = *fcm_state.latest_observed_finalized_epoch();
    if observed_finalized_epoch == latest_observed_finalized_epoch {
        debug!(
            ?observed_finalized_epoch,
            "observed finalized epoch is already recorded, checking finalization progress"
        );
        check_finalization_progress(fcm_state, observed_finalized_epoch).await?;
        return Ok(());
    }

    if !fcm_state.record_observed_finalized_epoch(observed_finalized_epoch) {
        return Ok(());
    }

    info!(?observed_finalized_epoch, "observed new finalized epoch");
    check_finalization_progress(fcm_state, observed_finalized_epoch).await?;

    Ok(())
}

async fn check_finalization_progress<C: FcmContext>(
    fcm_state: &mut FcmServiceState<C>,
    observed_finalized_epoch: EpochCommitment,
) -> anyhow::Result<()> {
    match handle_epoch_finalization(fcm_state).await {
        Err(err) => {
            error!(%err, "failed to finalize epoch");
        }
        Ok(Some(finalized_epoch)) => {
            publish_sync_status(fcm_state).await?;
            if finalized_epoch == observed_finalized_epoch {
                debug!(
                    ?finalized_epoch,
                    "FCM caught up to observed finalized epoch"
                );
            } else {
                debug!(
                    ?finalized_epoch,
                    ?observed_finalized_epoch,
                    "FCM finalized earlier recorded epoch; still behind observed finalized epoch"
                );
            }
        }
        Ok(None) => {
            // there were no epochs that could be finalized
            debug!(?observed_finalized_epoch, "no finalization progress");
        }
    };

    Ok(())
}

async fn publish_sync_status<C: FcmContext>(fcm_state: &FcmServiceState<C>) -> anyhow::Result<()> {
    let cur_state = fcm_state.cur_ol_state();
    let last_l1_blk = cur_state.chainstate().last_l1_block();
    let finalized_epoch = *fcm_state.chain_tracker().finalized_epoch();
    let confirmed_epoch = fcm_state
        .ctx()
        .last_confirmed_epoch()
        .unwrap_or(finalized_epoch);

    let canonical_tip = fcm_state.cur_best_block();
    let tip_header = fcm_state
        .ctx()
        .get_ol_header(*canonical_tip.blkid())
        .await?
        .ok_or(Error::MissingOLBlock(*canonical_tip.blkid()))?;
    let actual_tip = tip_header.compute_block_commitment();
    if actual_tip != canonical_tip {
        return Err(Error::OLTipHeaderCommitmentMismatch {
            expected: canonical_tip,
            actual: actual_tip,
        }
        .into());
    }
    let latest_completed_epoch = fcm_state.latest_completed_epoch();
    let status = OLSyncStatus::new(
        canonical_tip,
        tip_header.epoch(),
        tip_header.is_terminal(),
        latest_completed_epoch,
        confirmed_epoch,
        finalized_epoch,
        last_l1_blk,
    );

    trace!(%canonical_tip, "publishing new ol_state");
    fcm_state.ctx().publish_sync_status(status);

    Ok(())
}

async fn handle_new_block<C: FcmContext>(
    fcm_state: &mut FcmServiceState<C>,
    bundle: &OLBlockV1,
    sequencer_predicate: &PredicateKey,
) -> anyhow::Result<bool> {
    let slot = bundle.header().slot();
    let blkid = &bundle.header().compute_blkid();
    info!(%blkid, %slot, "handling new block");

    // First, decide if the block seems correctly signed against the currently
    // active sequencer predicate.
    if let Err(err) = check_ol_block_proposal_valid(blkid, bundle, sequencer_predicate) {
        warn!(%err, "rejecting block");
        return Ok(false);
    }

    // This stores the block output in the database, which lets us make queries
    // about it, at least until it gets reorged out by another block being
    // finalized.
    let bc = OLBlockCommitment::new(bundle.header().slot(), *blkid);
    let exec_ok = match fcm_state.ctx().try_exec_block(bc).await {
        Ok(()) => true,
        Err(err) if is_upgrade_required(&err) => return Err(err),
        Err(err) => {
            // TODO(STR-2141): Need some way to distinguish an invalid block from a exec failure
            error!(%err, "try_exec_block failed");
            false
        }
    };

    if exec_ok {
        fcm_state
            .ctx()
            .set_block_status(*blkid, BlockStatus::Valid)
            .await?;
    } else {
        set_block_status_and_clear_invalid_high_watermark(
            fcm_state,
            bundle,
            bc,
            BlockStatus::Invalid,
        )
        .await?;
        return Ok(false);
    }

    // Insert block into pending block tracker and figure out if we
    // should switch to it as a potential head.  This returns if we
    // created a new tip instead of advancing an existing tip.
    let cur_tip = *fcm_state.cur_best_block().blkid();
    let new_tip = fcm_state.chain_tracker_mut().attach_block(
        bundle.header().slot(),
        *blkid,
        *bundle.header().parent_blkid(),
    )?;

    if new_tip {
        debug!(?blkid, "created new branching tip");
    }

    // Now decide what the new tip should be and figure out how to get there.
    let tips: Vec<OLBlockId> = fcm_state
        .chain_tracker()
        .chain_tips_iter()
        .copied()
        .collect();
    let best_block = pick_best_block_async(&cur_tip, &tips, fcm_state.ctx()).await?;

    // TODO(STR-3050): make configurable
    let depth = 100;

    let tip_update = compute_tip_update(&cur_tip, &best_block, depth, fcm_state.chain_tracker())?;
    let Some(tip_update) = tip_update else {
        // In this case there's no change.
        return Ok(true);
    };

    let tip_blkid = *tip_update.new_tip();
    debug!(%tip_blkid, "have new tip, applying update");

    // Apply the reorg.
    let res = match apply_tip_update(tip_update, fcm_state, bundle).await {
        Ok(()) => {
            info!(%tip_blkid, "new chain tip");

            Ok(true)
        }

        Err(e) => {
            warn!(err = ?e, "failed to compute CL STF");

            // TODO(STR-2170): the legacy chain worker surfaced a typed
            // `InvalidStateTsn` error that let us reject a bad block and remember
            // not to retry it (returning `Ok(false)`). The new OL STF path does
            // not yet expose such a detectable error, so for now we propagate all
            // apply failures. Restore block rejection once the OL chain worker
            // exposes an invalid-transition error to match on here.
            Err(e)
        }
    };

    res
}

/// Returns whether executing a block failed because the block runs a spec
/// this binary does not implement, which the chain worker reports before it
/// stores anything.
fn is_upgrade_required(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<WorkerError>(),
        Some(WorkerError::UpgradeRequired(_))
    )
}

/// Check if any pending epochs can be finalized.
/// If multiple are available, finalize the latest epoch that can be finalized.
/// Remove the finalized epoch and all earlier epochs from pending queue.
///
/// Note: Finalization in this context:
///     1. Update chaintip tracker's base block
///     2. Message execution engine to mark block corresponding to last block of this epoch as
///        finalized in the EE.
///
/// Return commitment to epoch that was finalized, if any.
async fn handle_epoch_finalization<C: FcmContext>(
    fcm_state: &mut FcmServiceState<C>,
) -> anyhow::Result<Option<EpochCommitment>> {
    let Some((_idx, next_finalizable_epoch)) = fcm_state.find_latest_pending_finalizable_epoch()
    else {
        // no new blocks to finalize
        return Ok(None);
    };

    fcm_state.finalize_epoch(next_finalizable_epoch).await?;

    info!(?next_finalizable_epoch, "advanced finalized epoch");

    Ok(Some(next_finalizable_epoch))
}

/// Checks OL block's credential to ensure that it was authentically proposed.
///
/// Slot-0 (genesis) blocks are not expected as proposals — genesis is fixed at node init.
pub fn check_ol_block_proposal_valid(
    blkid: &OLBlockId,
    block: &OLBlockV1,
    sequencer_predicate: &PredicateKey,
) -> Result<(), Error> {
    if block.header().slot() == 0 {
        return Err(Error::UnexpectedGenesisBlock(*blkid));
    }
    let sig = match block.signed_header().signature() {
        Some(sig) => sig,
        None if !sequencer_predicate_requires_signature(sequencer_predicate) => return Ok(()),
        None => return Err(Error::MissingBlockSignature(*blkid)),
    };
    let msg: Buf32 = block.header().compute_blkid().into();
    let is_valid = verify_sequencer_predicate_signature(sequencer_predicate, &msg, sig);
    if !is_valid {
        return Err(Error::InvalidBlockSignature(*blkid));
    }
    Ok(())
}

async fn pick_best_block_async<S>(
    cur_tip: &OLBlockId,
    tips: &[OLBlockId],
    storage: &S,
) -> Result<OLBlockId, Error>
where
    S: FcmStorage + ?Sized,
{
    let mut best_tip = *cur_tip;
    let mut best_header = storage
        .get_ol_header(best_tip)
        .await?
        .ok_or(Error::MissingOLBlock(best_tip))?;

    // The implementation of this will only switch to a new tip if it's a higher
    // height than our current tip.  We'll make this more sophisticated in the
    // future if we have a more sophisticated consensus protocol.
    for other_tip in tips {
        if other_tip == cur_tip {
            continue;
        }

        let other_header = storage
            .get_ol_header(*other_tip)
            .await?
            .ok_or(Error::MissingOLBlock(*other_tip))?;

        if other_header.slot() > best_header.slot() {
            best_tip = *other_tip;
            best_header = other_header;
        }
    }

    Ok(best_tip)
}

async fn apply_tip_update<C: FcmContext>(
    update: TipUpdate,
    fcm_state: &mut FcmServiceState<C>,
    bundle: &OLBlockV1,
) -> anyhow::Result<()> {
    match update {
        // Easy case.
        TipUpdate::ExtendTip(_cur, _new) => {
            // TODO(STR-3673): verify that `bundle` is the `_new` tip selected by fork choice.
            // Update the tip block in the FCM state.
            let slot = bundle.header().slot();
            let blkid = bundle.header().compute_blkid();
            let blk_cmmt = OLBlockCommitment::new(slot, blkid);
            let ol_state = fcm_state
                .ctx()
                .get_toplevel_ol_state(blk_cmmt)
                .await?
                .ok_or(Error::MissingOLState(blk_cmmt))?;

            // Capture the old tip slot before the update; it is the truncation pivot.
            let pivot_slot = fcm_state.cur_best_block().slot();
            fcm_state
                .extend_tip_block(blk_cmmt, ol_state, bundle.header())
                .await?;

            record_canonical_suffix(fcm_state, pivot_slot, vec![blkid]).await?;

            Ok(())
        }

        // Weird case that shouldn't normally happen.
        TipUpdate::LongExtend(_cur, mut intermediate, new) => {
            if intermediate.is_empty() {
                warn!("tip update is a LongExtend that should have been a ExtendTip");
            }

            // Push the new block onto the end and then use that list as the
            // blocks we're applying.
            intermediate.push(new);

            let pivot_slot = fcm_state.cur_best_block().slot();
            let mut applied = Vec::with_capacity(intermediate.len());
            for blkid in intermediate {
                advance_fcm_to_block(blkid, fcm_state).await?;
                applied.push(blkid);
            }

            let final_tip = fcm_state.cur_best_block();
            let expected_slot = fcm_state.get_block_slot(new).await?;
            let expected_tip = OLBlockCommitment::new(expected_slot, new);
            if final_tip != expected_tip {
                return Err(Error::OLApplyTipMismatch(expected_tip, final_tip).into());
            }

            record_canonical_suffix(fcm_state, pivot_slot, applied).await?;

            Ok(())
        }

        TipUpdate::Reorg(reorg) => {
            // See if we need to roll back recent changes.
            let pivot_blkid = *reorg.pivot();
            let pivot_slot = fcm_state.get_block_slot(pivot_blkid).await?;
            let pivot_block = OLBlockCommitment::new(pivot_slot, pivot_blkid);
            let cur_best = fcm_state.cur_best_block();
            let reorg_depth = reorg.revert_iter().count();
            let reverts_blocks = reorg_depth > 0;

            // We probably need to roll back to an earlier block and update our
            // in-memory state first.
            if reverts_blocks {
                if pivot_slot >= cur_best.slot() {
                    return Err(Error::InvalidOLReorgPivot(pivot_block, cur_best).into());
                }

                debug!(%pivot_blkid, %pivot_slot, "rolling back ol_state");
                revert_ol_state_to_block(&pivot_block, fcm_state).await?;
            } else if pivot_blkid != *cur_best.blkid() {
                return Err(Error::InvalidOLReorgEmptyDownPivot(cur_best, pivot_block).into());
            }

            let mut applied = Vec::new();
            for blkid in reorg.apply_iter().copied() {
                advance_fcm_to_block(blkid, fcm_state).await?;
                applied.push(blkid);
            }

            let final_tip = fcm_state.cur_best_block();
            let expected_tip = if *reorg.new_tip() == pivot_blkid {
                pivot_block
            } else {
                let expected_slot = fcm_state.get_block_slot(*reorg.new_tip()).await?;
                OLBlockCommitment::new(expected_slot, *reorg.new_tip())
            };
            if final_tip != expected_tip {
                return Err(Error::OLApplyTipMismatch(expected_tip, final_tip).into());
            }

            // Truncate the abandoned branch above the pivot and write the new one.
            record_canonical_suffix(fcm_state, pivot_slot, applied).await?;

            counter!("strata_fcm_reorgs_total").increment(1);
            histogram!("strata_fcm_reorg_depth").record(reorg_depth as f64);

            Ok(())
        }

        TipUpdate::Revert(_cur, new) => {
            let slot = fcm_state.get_block_slot(new).await?;
            let block = OLBlockCommitment::new(slot, new);
            revert_ol_state_to_block(&block, fcm_state).await?;

            // Revert to a lower tip; truncate everything above it, write nothing.
            record_canonical_suffix(fcm_state, slot, Vec::new()).await?;

            Ok(())
        }
    }
}

/// Single canonical write path for fork-choice tip moves.
async fn record_canonical_suffix<C: FcmContext>(
    fcm_state: &FcmServiceState<C>,
    pivot_slot: Slot,
    block_ids: Vec<OLBlockId>,
) -> anyhow::Result<()> {
    let Some(start_slot) = pivot_slot.checked_add(1) else {
        // Truncating above the maximum slot is a no-op; only a non-empty suffix is impossible.
        if block_ids.is_empty() {
            return Ok(());
        }
        return Err(Error::FcmCanonicalSuffixAboveMaxSlot(pivot_slot).into());
    };
    fcm_state
        .ctx()
        .replace_canonical_suffix_from(start_slot, block_ids)
        .await?;
    Ok(())
}

/// Advances the in-memory OL state to an already-executed block.
async fn advance_fcm_to_block<C: FcmContext>(
    blkid: OLBlockId,
    fcm_state: &mut FcmServiceState<C>,
) -> anyhow::Result<()> {
    let block = fcm_state
        .ctx()
        .get_ol_block(blkid)
        .await?
        .ok_or(Error::MissingOLBlock(blkid))?;

    let block_commitment = OLBlockCommitment::new(block.header().slot(), blkid);
    let ol_state = fcm_state
        .ctx()
        .get_toplevel_ol_state(block_commitment)
        .await?
        .ok_or(Error::MissingOLState(block_commitment))?;
    fcm_state
        .extend_tip_block(block_commitment, ol_state, block.header())
        .await?;

    Ok(())
}

/// Safely reverts the in-memory ol_state to a particular block, then rolls
/// back the writes on-disk.
async fn revert_ol_state_to_block<C: FcmContext>(
    block: &OLBlockCommitment,
    fcm_state: &mut FcmServiceState<C>,
) -> anyhow::Result<()> {
    let header = fcm_state
        .ctx()
        .get_ol_header(*block.blkid())
        .await?
        .ok_or(Error::MissingOLBlock(*block.blkid()))?;
    // Fetch the old state from the database and store in memory.  This
    // is also how  we validate that we actually *can* revert to this
    // block.
    let new_state = fcm_state
        .ctx()
        .get_toplevel_ol_state(*block)
        .await?
        .ok_or(Error::MissingOLState(*block))?;
    fcm_state
        .restore_tip_block(*block, new_state, &header)
        .await?;

    // FIXME(STR-2140): Rollback the writes on the database that we no longer need.

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeSet, HashMap},
        sync::{Arc, Mutex},
    };

    use anyhow::anyhow;
    use async_trait::async_trait;
    use bitcoin::secp256k1::{Keypair, XOnlyPublicKey, SECP256K1};
    use strata_asm_common::AsmManifest;
    use strata_db_store_sled::test_utils::get_test_sled_backend;
    use strata_db_types::{ol_block::BlockStatus, DbResult};
    use strata_identifiers::{Epoch, Slot, WtxidsRoot};
    use strata_ol_block_ancestry_provider::{BlockAncestryError, BlockAncestryProvider};
    use strata_ol_chain_types_v1::{
        test_utils::{schnorr_predicate, test_schnorr_keypair},
        BlockFlagsV1, OLBlockBodyV1, OLBlockCredentialV1, OLBlockHeaderV1, OLBlockV1,
        OLTxSegmentV1, SignedOLBlockHeaderV1,
    };
    use strata_ol_state_container::OLStateContainer;
    use strata_ol_state_support_types::MemoryStateBaseLayer;
    use strata_ol_state_types_v1::OLStateV1;
    use strata_ol_stf::{next_epoch_spec, OLSpecId};
    use strata_ol_stf_v1::{
        test_utils::{execute_block, make_genesis_state},
        BlockComponents, BlockInfo, CompletedBlock,
    };
    use strata_predicate::PredicateKey;
    use strata_primitives::{crypto::sign_schnorr_sig, l1::L1BlockId, Buf64, OLBlockId};
    use strata_storage::{create_node_storage, test_runtime_handle, OLBlockManager};
    use strata_tasks::TaskManager;
    use tokio::{runtime::Handle, task::spawn_blocking, time::timeout};

    use super::*;
    use crate::{
        fcm::{
            context::{ChainController, CsmStatusReader, FcmStartupReconciler},
            state::{
                reconcile_canonical_blocks_index, resolve_latest_completed_epoch, FcmInnerState,
            },
        },
        ol_mmr_reconcile::{OLMmrReconcileResult, OLMmrReconcileTarget},
        tip_update::TipUpdate,
        unfinalized_tracker::{UnfinalizedBlockTracker, UnfinalizedOLBlockSource},
    };

    struct StubFcmStorage {
        ol_block: Arc<OLBlockManager>,
        block_ancestry_provider: BlockAncestryProvider,
        inner: Mutex<StubFcmStorageInner>,
    }

    #[derive(Default)]
    struct StubFcmStorageInner {
        statuses: HashMap<OLBlockId, BlockStatus>,
        canonical_blocks: HashMap<Slot, OLBlockCommitment>,
        block_high_watermark: Option<OLBlockCommitment>,
        history_base: Option<EpochCommitment>,
        states: HashMap<OLBlockCommitment, Arc<OLStateContainer>>,
        // Direct header-read overrides do not affect ancestry walks through `ol_block`.
        header_overrides: HashMap<OLBlockId, OLBlockHeaderV1>,
        indexing_rollbacks: Vec<(Epoch, OLBlockCommitment)>,
    }

    impl StubFcmStorage {
        async fn new() -> Self {
            let storage = spawn_blocking(|| {
                create_node_storage(get_test_sled_backend(), test_runtime_handle())
                    .expect("test storage initializes")
            })
            .await
            .expect("test storage initialization task completes");
            let ol_block = storage.ol_block().clone();
            Self {
                block_ancestry_provider: BlockAncestryProvider::new(ol_block.clone()),
                ol_block,
                inner: Mutex::new(StubFcmStorageInner::default()),
            }
        }

        async fn put_ol_block(&self, block: OLBlockV1) -> OLBlockCommitment {
            self.put_block_parts(block, None, None).await
        }

        async fn put_ol_header(&self, header: OLBlockHeaderV1) -> OLBlockCommitment {
            let blkid = header.compute_blkid();
            let commitment = OLBlockCommitment::new(header.slot(), blkid);
            self.ol_block
                .put_terminal_header_async(blkid, header)
                .await
                .unwrap();
            commitment
        }

        async fn put_executed_block(
            &self,
            block: OLBlockV1,
            state: OLStateContainer,
            status: BlockStatus,
        ) -> OLBlockCommitment {
            self.put_block_parts(block, Some(state), Some(status)).await
        }

        async fn put_block_parts(
            &self,
            block: OLBlockV1,
            state: Option<OLStateContainer>,
            status: Option<BlockStatus>,
        ) -> OLBlockCommitment {
            let blkid = block.header().compute_blkid();
            let slot = block.header().slot();
            let commitment = OLBlockCommitment::new(slot, blkid);
            self.ol_block.put_block_data_async(block).await.unwrap();
            let mut inner = self.inner.lock().unwrap();
            if let Some(state) = state {
                inner.states.insert(commitment, Arc::new(state));
            }
            if let Some(status) = status {
                inner.statuses.insert(blkid, status);
            }

            commitment
        }

        async fn put_toplevel_ol_state(&self, block: OLBlockCommitment, state: OLStateContainer) {
            assert!(
                self.ol_block
                    .get_ol_header_async(*block.blkid())
                    .await
                    .unwrap()
                    .is_some(),
                "cannot seed OL state without the corresponding OL block or header"
            );
            self.inner
                .lock()
                .unwrap()
                .states
                .insert(block, Arc::new(state));
        }

        /// Seeds the canonical slot-0 entry, mirroring what real genesis does.
        /// Plain block puts do not touch the canonical index, so tests that boot
        /// FCM must seed slot 0 explicitly or the startup loop never resolves.
        fn seed_canonical_genesis(&self, genesis_blkid: OLBlockId) {
            self.inner
                .lock()
                .unwrap()
                .canonical_blocks
                .insert(0, OLBlockCommitment::new(0, genesis_blkid));
        }

        fn set_block_high_watermark(&self, block: OLBlockCommitment) {
            self.inner.lock().unwrap().block_high_watermark = Some(block);
        }

        fn set_history_base(&self, history_base: EpochCommitment) {
            self.inner.lock().unwrap().history_base = Some(history_base);
        }

        /// Overrides a direct header read without changing the ancestry provider's storage.
        fn override_ol_header(&self, requested: OLBlockId, header: OLBlockHeaderV1) {
            self.inner
                .lock()
                .unwrap()
                .header_overrides
                .insert(requested, header);
        }

        fn block_high_watermark(&self) -> Option<OLBlockCommitment> {
            self.inner.lock().unwrap().block_high_watermark
        }

        fn indexing_rollbacks(&self) -> Vec<(Epoch, OLBlockCommitment)> {
            self.inner.lock().unwrap().indexing_rollbacks.clone()
        }
    }

    struct StubFcmContext {
        storage: StubFcmStorage,
        last_finalized_epoch: Option<EpochCommitment>,
        last_confirmed_epoch: Option<EpochCommitment>,
        executed_blocks: Mutex<Vec<OLBlockCommitment>>,
        accepted_blocks: Mutex<Vec<OLBlockCommitment>>,
        rejected_blocks: Mutex<Vec<OLBlockCommitment>>,
        fail_rejection_cleanup: Mutex<bool>,
        fail_summary_creation: bool,
        safe_tip_updates: Mutex<Vec<OLBlockCommitment>>,
        finalized_epochs: Mutex<Vec<EpochCommitment>>,
        published_statuses: Mutex<Vec<OLSyncStatus>>,
        startup_mmr_reconcile_targets: Mutex<Vec<OLMmrReconcileTarget>>,
        /// Slot whose blocks run a spec this binary does not implement, if
        /// any. Execution of a later block fails as the chain worker's does
        /// when the parent was never executed.
        upgrade_required_at: Mutex<Option<Slot>>,
        sequencer_predicate: Mutex<Option<PredicateKey>>,
        predicate_lookup_count_tx: watch::Sender<usize>,
        published_status_count_tx: watch::Sender<usize>,
        rejected_block_count_tx: watch::Sender<usize>,
    }

    impl StubFcmContext {
        async fn new() -> Self {
            let storage = StubFcmStorage::new().await;
            let (predicate_lookup_count_tx, _) = watch::channel(0);
            let (published_status_count_tx, _) = watch::channel(0);
            let (rejected_block_count_tx, _) = watch::channel(0);
            Self {
                storage,
                last_finalized_epoch: None,
                last_confirmed_epoch: None,
                executed_blocks: Mutex::new(Vec::new()),
                accepted_blocks: Mutex::new(Vec::new()),
                rejected_blocks: Mutex::new(Vec::new()),
                fail_rejection_cleanup: Mutex::new(false),
                fail_summary_creation: false,
                safe_tip_updates: Mutex::new(Vec::new()),
                finalized_epochs: Mutex::new(Vec::new()),
                published_statuses: Mutex::new(Vec::new()),
                startup_mmr_reconcile_targets: Mutex::new(Vec::new()),
                upgrade_required_at: Mutex::new(None),
                sequencer_predicate: Mutex::new(Some(PredicateKey::always_accept())),
                predicate_lookup_count_tx,
                published_status_count_tx,
                rejected_block_count_tx,
            }
        }

        async fn wait_for_predicate_lookups(&self, min_count: usize) -> anyhow::Result<()> {
            let mut rx = self.predicate_lookup_count_tx.subscribe();
            timeout(
                Duration::from_secs(5),
                rx.wait_for(|count| *count >= min_count),
            )
            .await
            .context("timed out waiting for sequencer predicate lookup")??;
            Ok(())
        }

        async fn wait_for_published_statuses(&self, min_count: usize) -> anyhow::Result<()> {
            let mut rx = self.published_status_count_tx.subscribe();
            timeout(
                Duration::from_secs(5),
                rx.wait_for(|count| *count >= min_count),
            )
            .await
            .context("timed out waiting for published OL sync status")??;
            Ok(())
        }

        async fn wait_for_rejected_blocks(&self, min_count: usize) -> anyhow::Result<()> {
            let mut rx = self.rejected_block_count_tx.subscribe();
            timeout(
                Duration::from_secs(5),
                rx.wait_for(|count| *count >= min_count),
            )
            .await
            .context("timed out waiting for rejected OL block")??;
            Ok(())
        }

        fn with_sequencer_predicate(self, predicate: PredicateKey) -> Self {
            *self.sequencer_predicate.lock().unwrap() = Some(predicate);
            self
        }

        fn set_sequencer_predicate(&self, predicate: Option<PredicateKey>) {
            *self.sequencer_predicate.lock().unwrap() = predicate;
        }

        fn storage(&self) -> &StubFcmStorage {
            &self.storage
        }

        fn with_last_finalized_epoch(mut self, epoch: Option<EpochCommitment>) -> Self {
            self.last_finalized_epoch = epoch;
            self
        }

        fn with_upgrade_required_at(self, slot: Slot) -> Self {
            *self.upgrade_required_at.lock().unwrap() = Some(slot);
            self
        }

        /// Makes every block executable, as after upgrading the binary.
        fn upgrade(&self) {
            *self.upgrade_required_at.lock().unwrap() = None;
        }

        fn with_last_confirmed_epoch(mut self, epoch: Option<EpochCommitment>) -> Self {
            self.last_confirmed_epoch = epoch;
            self
        }

        fn executed_blocks(&self) -> Vec<OLBlockCommitment> {
            self.executed_blocks.lock().unwrap().clone()
        }

        fn safe_tip_updates(&self) -> Vec<OLBlockCommitment> {
            self.safe_tip_updates.lock().unwrap().clone()
        }

        fn finalized_epochs(&self) -> Vec<EpochCommitment> {
            self.finalized_epochs.lock().unwrap().clone()
        }

        fn published_statuses(&self) -> Vec<OLSyncStatus> {
            self.published_statuses.lock().unwrap().clone()
        }

        fn startup_mmr_reconcile_targets(&self) -> Vec<OLMmrReconcileTarget> {
            self.startup_mmr_reconcile_targets.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl UnfinalizedOLBlockSource for StubFcmStorage {
        async fn get_blocks_at_height(&self, slot: Slot) -> DbResult<Vec<OLBlockId>> {
            self.ol_block.get_blocks_at_height_async(slot).await
        }

        async fn get_block_status(&self, blkid: OLBlockId) -> DbResult<Option<BlockStatus>> {
            Ok(self.inner.lock().unwrap().statuses.get(&blkid).copied())
        }

        async fn get_ol_block(&self, blkid: OLBlockId) -> DbResult<Option<OLBlockV1>> {
            self.ol_block.get_block_data_async(blkid).await
        }

        async fn get_ol_header(&self, blkid: OLBlockId) -> DbResult<Option<OLBlockHeaderV1>> {
            let header_override = self
                .inner
                .lock()
                .unwrap()
                .header_overrides
                .get(&blkid)
                .cloned();
            if let Some(header) = header_override {
                return Ok(Some(header));
            }
            self.ol_block.get_ol_header_async(blkid).await
        }
    }

    #[async_trait]
    impl FcmStorage for StubFcmStorage {
        async fn set_block_status(&self, blkid: OLBlockId, status: BlockStatus) -> DbResult<bool> {
            let block_exists = self.ol_block.get_block_data_async(blkid).await?.is_some();
            if block_exists {
                self.inner.lock().unwrap().statuses.insert(blkid, status);
            }
            Ok(block_exists)
        }

        async fn clear_block_high_watermark(&self, expected: OLBlockCommitment) -> DbResult<bool> {
            let mut inner = self.inner.lock().unwrap();
            if inner.block_high_watermark != Some(expected) {
                return Ok(false);
            }

            inner.block_high_watermark = None;
            Ok(true)
        }

        async fn get_block_high_watermark(&self) -> DbResult<Option<OLBlockCommitment>> {
            Ok(self.inner.lock().unwrap().block_high_watermark)
        }

        async fn get_history_base(&self) -> DbResult<Option<EpochCommitment>> {
            Ok(self.inner.lock().unwrap().history_base)
        }

        async fn rollback_block_state_indexing(
            &self,
            epoch: Epoch,
            cutoff: OLBlockCommitment,
        ) -> DbResult<()> {
            self.inner
                .lock()
                .unwrap()
                .indexing_rollbacks
                .push((epoch, cutoff));
            Ok(())
        }

        async fn get_toplevel_ol_state(
            &self,
            commitment: OLBlockCommitment,
        ) -> DbResult<Option<Arc<OLStateContainer>>> {
            Ok(self.inner.lock().unwrap().states.get(&commitment).cloned())
        }

        async fn get_canonical_block_at(&self, slot: Slot) -> DbResult<Option<OLBlockCommitment>> {
            Ok(self
                .inner
                .lock()
                .unwrap()
                .canonical_blocks
                .get(&slot)
                .copied())
        }

        async fn replace_canonical_suffix_from(
            &self,
            start_slot: Slot,
            block_ids: Vec<OLBlockId>,
        ) -> DbResult<()> {
            let mut inner = self.inner.lock().unwrap();
            inner.canonical_blocks.retain(|slot, _| *slot < start_slot);
            let block_count = block_ids.len();
            for (offset, id) in block_ids.into_iter().enumerate() {
                let offset = u64::try_from(offset).map_err(|_| {
                    strata_db_types::DbError::OLCanonicalSuffixOverflow {
                        start_slot,
                        block_count,
                    }
                })?;
                let slot = start_slot.checked_add(offset).ok_or({
                    strata_db_types::DbError::OLCanonicalSuffixOverflow {
                        start_slot,
                        block_count,
                    }
                })?;
                inner
                    .canonical_blocks
                    .insert(slot, OLBlockCommitment::new(slot, id));
            }
            Ok(())
        }

        async fn find_previous_epoch_commitment(
            &self,
            start: &OLBlockHeaderV1,
        ) -> Result<EpochCommitment, BlockAncestryError> {
            self.block_ancestry_provider
                .find_previous_epoch_commitment_async(start)
                .await
        }
    }

    #[async_trait]
    impl ChainController for StubFcmContext {
        async fn try_exec_block(&self, block: OLBlockCommitment) -> anyhow::Result<()> {
            match *self.upgrade_required_at.lock().unwrap() {
                Some(slot) if block.slot() == slot => {
                    let upgrade = next_epoch_spec(OLSpecId::V3, Some(7))
                        .expect_err("this binary implements no spec after V3");
                    return Err(WorkerError::UpgradeRequired(upgrade).into());
                }
                Some(slot) if block.slot() > slot => {
                    return Err(anyhow!("missing pre-state for the parent of {block}"));
                }
                _ => {}
            }
            self.executed_blocks.lock().unwrap().push(block);
            Ok(())
        }

        async fn handle_accepted_block(&self, block: OLBlockCommitment) -> anyhow::Result<()> {
            assert_eq!(
                self.storage.get_block_status(*block.blkid()).await?,
                Some(BlockStatus::Valid),
                "FCM must persist Valid before signalling the worker"
            );
            self.accepted_blocks.lock().unwrap().push(block);
            if self.fail_summary_creation {
                return Err(anyhow!("injected summary creation failure"));
            }
            Ok(())
        }

        async fn handle_rejected_block(&self, block: OLBlockCommitment) -> anyhow::Result<()> {
            assert_eq!(
                self.storage.get_block_status(*block.blkid()).await?,
                Some(BlockStatus::Invalid),
                "FCM must persist Invalid before signalling rejection"
            );
            let rejected_len = {
                let mut rejected = self.rejected_blocks.lock().unwrap();
                rejected.push(block);
                rejected.len()
            };
            let _ = self.rejected_block_count_tx.send(rejected_len);
            if *self.fail_rejection_cleanup.lock().unwrap() {
                return Err(anyhow!("injected rejection cleanup failure"));
            }
            Ok(())
        }

        async fn update_safe_tip(&self, safe_tip: OLBlockCommitment) -> anyhow::Result<()> {
            self.safe_tip_updates.lock().unwrap().push(safe_tip);
            Ok(())
        }

        async fn finalize_epoch(&self, epoch: EpochCommitment) -> anyhow::Result<()> {
            self.finalized_epochs.lock().unwrap().push(epoch);
            Ok(())
        }
    }

    impl CsmStatusReader for StubFcmContext {
        fn last_finalized_epoch(&self) -> Option<EpochCommitment> {
            self.last_finalized_epoch
        }

        fn last_confirmed_epoch(&self) -> Option<EpochCommitment> {
            self.last_confirmed_epoch
        }
    }

    #[async_trait]
    impl UnfinalizedOLBlockSource for StubFcmContext {
        async fn get_blocks_at_height(&self, slot: Slot) -> DbResult<Vec<OLBlockId>> {
            self.storage.get_blocks_at_height(slot).await
        }

        async fn get_block_status(&self, blkid: OLBlockId) -> DbResult<Option<BlockStatus>> {
            self.storage.get_block_status(blkid).await
        }

        async fn get_ol_block(&self, blkid: OLBlockId) -> DbResult<Option<OLBlockV1>> {
            self.storage.get_ol_block(blkid).await
        }

        async fn get_ol_header(&self, blkid: OLBlockId) -> DbResult<Option<OLBlockHeaderV1>> {
            self.storage.get_ol_header(blkid).await
        }
    }

    #[async_trait]
    impl FcmStorage for StubFcmContext {
        async fn set_block_status(&self, blkid: OLBlockId, status: BlockStatus) -> DbResult<bool> {
            self.storage.set_block_status(blkid, status).await
        }

        async fn clear_block_high_watermark(&self, expected: OLBlockCommitment) -> DbResult<bool> {
            self.storage.clear_block_high_watermark(expected).await
        }

        async fn get_block_high_watermark(&self) -> DbResult<Option<OLBlockCommitment>> {
            self.storage.get_block_high_watermark().await
        }

        async fn get_history_base(&self) -> DbResult<Option<EpochCommitment>> {
            self.storage.get_history_base().await
        }

        async fn rollback_block_state_indexing(
            &self,
            epoch: Epoch,
            cutoff: OLBlockCommitment,
        ) -> DbResult<()> {
            self.storage
                .rollback_block_state_indexing(epoch, cutoff)
                .await
        }

        async fn get_toplevel_ol_state(
            &self,
            commitment: OLBlockCommitment,
        ) -> DbResult<Option<Arc<OLStateContainer>>> {
            self.storage.get_toplevel_ol_state(commitment).await
        }

        async fn get_canonical_block_at(&self, slot: Slot) -> DbResult<Option<OLBlockCommitment>> {
            self.storage.get_canonical_block_at(slot).await
        }

        async fn replace_canonical_suffix_from(
            &self,
            start_slot: Slot,
            block_ids: Vec<OLBlockId>,
        ) -> DbResult<()> {
            self.storage
                .replace_canonical_suffix_from(start_slot, block_ids)
                .await
        }

        async fn find_previous_epoch_commitment(
            &self,
            start: &OLBlockHeaderV1,
        ) -> Result<EpochCommitment, BlockAncestryError> {
            self.storage.find_previous_epoch_commitment(start).await
        }
    }

    #[async_trait]
    impl FcmStartupReconciler for StubFcmContext {
        async fn reconcile_ol_mmr_index(
            &self,
            target: OLMmrReconcileTarget,
        ) -> OLMmrReconcileResult<()> {
            self.startup_mmr_reconcile_targets
                .lock()
                .unwrap()
                .push(target);
            Ok(())
        }
    }

    #[async_trait]
    impl FcmContext for StubFcmContext {
        fn publish_sync_status(&self, status: OLSyncStatus) {
            let published_len = {
                let mut published = self.published_statuses.lock().unwrap();
                published.push(status);
                published.len()
            };
            let _ = self.published_status_count_tx.send(published_len);
        }

        async fn sequencer_predicate(&self) -> anyhow::Result<PredicateKey> {
            let res = self
                .sequencer_predicate
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| anyhow!("canonical ASM sequencer predicate unavailable"));
            self.predicate_lookup_count_tx.send_modify(|count| {
                *count += 1;
            });
            res
        }
    }

    #[derive(Clone)]
    struct ExecutedBlock {
        block: OLBlockV1,
        state: OLStateContainer,
    }

    impl ExecutedBlock {
        fn new(completed: CompletedBlock, state: &MemoryStateBaseLayer<OLStateV1>) -> Self {
            let signed_header =
                SignedOLBlockHeaderV1::new(completed.header().clone(), Buf64::zero());
            Self {
                block: OLBlockV1::new(signed_header, completed.body().clone()),
                state: state.to_container(),
            }
        }

        fn blkid(&self) -> OLBlockId {
            self.block.header().compute_blkid()
        }

        fn commitment(&self) -> OLBlockCommitment {
            OLBlockCommitment::new(self.block.header().slot(), self.blkid())
        }
    }

    struct FcmTestFixture {
        ctx: Arc<StubFcmContext>,
    }

    impl FcmTestFixture {
        async fn new(genesis: &ExecutedBlock, common_blocks: &[&ExecutedBlock]) -> Self {
            let genesis_epoch = EpochCommitment::new(0, 0, genesis.blkid());
            let ctx = StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch));

            seed_executed_block(ctx.storage(), genesis, BlockStatus::Valid).await;
            for block in common_blocks {
                seed_executed_block(ctx.storage(), block, BlockStatus::Valid).await;
            }
            ctx.storage().seed_canonical_genesis(genesis.blkid());

            Self { ctx: Arc::new(ctx) }
        }

        async fn try_fcm_state_at(
            &self,
            tracker: UnfinalizedBlockTracker,
            cur_block: &ExecutedBlock,
        ) -> anyhow::Result<FcmServiceState<StubFcmContext>> {
            let latest_completed_epoch = resolve_latest_completed_epoch(
                self.ctx.storage(),
                cur_block.commitment(),
                cur_block.block.header(),
            )
            .await?;
            let inner = FcmInnerState::new(
                tracker,
                cur_block.commitment(),
                Arc::new(cur_block.state.clone()),
                latest_completed_epoch,
                Vec::new(),
            );
            Ok(FcmServiceState::new(self.ctx.clone(), inner))
        }

        async fn fcm_state_at(
            &self,
            tracker: UnfinalizedBlockTracker,
            cur_block: &ExecutedBlock,
        ) -> FcmServiceState<StubFcmContext> {
            self.try_fcm_state_at(tracker, cur_block)
                .await
                .expect("test tip must have valid ancestry")
        }

        async fn expect_fcm_state_error(
            &self,
            tracker: UnfinalizedBlockTracker,
            cur_block: &ExecutedBlock,
        ) -> anyhow::Error {
            match self.try_fcm_state_at(tracker, cur_block).await {
                Ok(_) => panic!("test tip must fail completed-epoch initialization"),
                Err(error) => error,
            }
        }
    }

    fn execute_test_genesis() -> (ExecutedBlock, MemoryStateBaseLayer<OLStateV1>) {
        let mut genesis_state = make_genesis_state();
        let genesis_manifest = AsmManifest::new(
            1,
            L1BlockId::from(Buf32::zero()),
            WtxidsRoot::from(Buf32::zero()),
            vec![],
        )
        .expect("valid genesis manifest");
        let genesis_completed = execute_block(
            &mut genesis_state,
            &BlockInfo::new_genesis(1_000),
            None,
            BlockComponents::new_manifests(vec![genesis_manifest]).as_terminal(),
        )
        .expect("genesis executes");
        let genesis = ExecutedBlock::new(genesis_completed, &genesis_state);

        (genesis, genesis_state)
    }

    fn execute_test_block(
        state: &mut MemoryStateBaseLayer<OLStateV1>,
        parent: &OLBlockV1,
        timestamp: u64,
        slot: u64,
    ) -> ExecutedBlock {
        execute_test_block_in_epoch(state, parent, timestamp, slot, 1)
    }

    fn execute_test_block_in_epoch(
        state: &mut MemoryStateBaseLayer<OLStateV1>,
        parent: &OLBlockV1,
        timestamp: u64,
        slot: u64,
        epoch: Epoch,
    ) -> ExecutedBlock {
        execute_test_block_with_components(
            state,
            parent,
            timestamp,
            slot,
            epoch,
            BlockComponents::new_empty(),
        )
    }

    fn execute_terminal_test_block_in_epoch(
        state: &mut MemoryStateBaseLayer<OLStateV1>,
        parent: &OLBlockV1,
        timestamp: u64,
        slot: u64,
        epoch: Epoch,
    ) -> ExecutedBlock {
        execute_test_block_with_components(
            state,
            parent,
            timestamp,
            slot,
            epoch,
            BlockComponents::new_empty().as_terminal(),
        )
    }

    fn execute_test_block_with_components(
        state: &mut MemoryStateBaseLayer<OLStateV1>,
        parent: &OLBlockV1,
        timestamp: u64,
        slot: u64,
        epoch: Epoch,
        components: BlockComponents,
    ) -> ExecutedBlock {
        let completed = execute_block(
            state,
            &BlockInfo::new(timestamp, slot, epoch),
            Some(parent.header()),
            components,
        )
        .expect("test block executes");

        ExecutedBlock::new(completed, state)
    }

    fn empty_tracker(genesis: &ExecutedBlock) -> UnfinalizedBlockTracker {
        let finalized_epoch = EpochCommitment::new(0, 0, genesis.blkid());
        UnfinalizedBlockTracker::new_empty(finalized_epoch)
    }

    fn attach_test_block(tracker: &mut UnfinalizedBlockTracker, block: &ExecutedBlock) {
        tracker
            .attach_block(
                block.block.header().slot(),
                block.blkid(),
                *block.block.header().parent_blkid(),
            )
            .expect("block attaches to test tracker");
    }

    fn tracker_with_blocks(
        genesis: &ExecutedBlock,
        blocks: &[&ExecutedBlock],
    ) -> UnfinalizedBlockTracker {
        let mut tracker = empty_tracker(genesis);
        for block in blocks {
            attach_test_block(&mut tracker, block);
        }
        tracker
    }

    fn expected_tip_update(
        from: &ExecutedBlock,
        to: &ExecutedBlock,
        tracker: &UnfinalizedBlockTracker,
    ) -> anyhow::Result<TipUpdate> {
        Ok(
            compute_tip_update(&from.blkid(), &to.blkid(), 100, tracker)?
                .expect("test chain should produce a tip update"),
        )
    }

    async fn seed_executed_block(
        storage: &StubFcmStorage,
        executed: &ExecutedBlock,
        status: BlockStatus,
    ) {
        storage
            .put_executed_block(executed.block.clone(), executed.state.clone(), status)
            .await;
    }

    /// Makes `terminal`, a direct child of `genesis`, the history base: keeps its header and
    /// deletes both full blocks.
    async fn promote_history_base(
        fixture: &FcmTestFixture,
        genesis: &ExecutedBlock,
        terminal: &ExecutedBlock,
    ) -> anyhow::Result<EpochCommitment> {
        assert_eq!(
            terminal.block.header().parent_blkid(),
            &genesis.blkid(),
            "history-base terminal must be a direct child of genesis"
        );
        let epoch =
            EpochCommitment::from_terminal(terminal.block.header().epoch(), terminal.commitment());
        fixture
            .ctx
            .storage()
            .put_ol_header(terminal.block.header().clone())
            .await;
        for id in [genesis.blkid(), terminal.blkid()] {
            fixture
                .ctx
                .storage()
                .ol_block
                .del_block_data_async(id)
                .await?;
        }
        fixture.ctx.storage().set_history_base(epoch);

        Ok(epoch)
    }

    struct TestFork {
        genesis: ExecutedBlock,
        a1: ExecutedBlock,
        a2: ExecutedBlock,
        b1: ExecutedBlock,
        b2: ExecutedBlock,
        b3: ExecutedBlock,
    }

    impl TestFork {
        fn new() -> Self {
            let (genesis, genesis_state) = execute_test_genesis();

            // Distinct branch timestamps make same-slot A/B blocks produce different block IDs.
            let mut a_state = genesis_state.clone();
            let a1 = execute_test_block(&mut a_state, &genesis.block, 1_100, 1);
            let a2 = execute_test_block(&mut a_state, &a1.block, 1_200, 2);

            let mut b_state = genesis_state;
            let b1 = execute_test_block(&mut b_state, &genesis.block, 2_100, 1);
            let b2 = execute_test_block(&mut b_state, &b1.block, 2_200, 2);
            let b3 = execute_test_block(&mut b_state, &b2.block, 2_300, 3);

            Self {
                genesis,
                a1,
                a2,
                b1,
                b2,
                b3,
            }
        }

        async fn fixture(&self) -> FcmTestFixture {
            let common_blocks = [&self.a1, &self.a2, &self.b1, &self.b2];
            FcmTestFixture::new(&self.genesis, &common_blocks).await
        }

        fn tracker_without_b3(&self) -> UnfinalizedBlockTracker {
            tracker_with_blocks(&self.genesis, &[&self.a1, &self.a2, &self.b1, &self.b2])
        }

        fn tracker_with_b3(&self) -> UnfinalizedBlockTracker {
            let mut tracker = self.tracker_without_b3();
            attach_test_block(&mut tracker, &self.b3);
            tracker
        }

        fn tracker_with_a1_b1(&self) -> UnfinalizedBlockTracker {
            tracker_with_blocks(&self.genesis, &[&self.a1, &self.b1])
        }
    }

    /// Fixed linear chain used by LongExtend tests.
    struct LinearChain {
        genesis: ExecutedBlock,
        x1: ExecutedBlock,
        x2: ExecutedBlock,
        x3: ExecutedBlock,
        x4: ExecutedBlock,
    }

    impl LinearChain {
        fn new() -> Self {
            let (genesis, mut state) = execute_test_genesis();
            let x1 = execute_test_block(&mut state, &genesis.block, 3_100, 1);
            let x2 = execute_test_block(&mut state, &x1.block, 3_200, 2);
            let x3 = execute_test_block(&mut state, &x2.block, 3_300, 3);
            let x4 = execute_test_block(&mut state, &x3.block, 3_400, 4);

            Self {
                genesis,
                x1,
                x2,
                x3,
                x4,
            }
        }

        async fn fixture_without_x4(&self) -> FcmTestFixture {
            let common_blocks = [&self.x1, &self.x2, &self.x3];
            FcmTestFixture::new(&self.genesis, &common_blocks).await
        }

        fn tracker_through_x3(&self) -> UnfinalizedBlockTracker {
            tracker_with_blocks(&self.genesis, &[&self.x1, &self.x2, &self.x3])
        }

        fn tracker_through_x4(&self) -> UnfinalizedBlockTracker {
            tracker_with_blocks(&self.genesis, &[&self.x1, &self.x2, &self.x3, &self.x4])
        }
    }

    #[tokio::test]
    async fn get_block_slot_resolves_header_only_reorg_pivot() {
        let chain = LinearChain::new();
        let fixture = chain.fixture_without_x4().await;
        let finalized_epoch =
            EpochCommitment::new(1, chain.x1.commitment().slot(), chain.x1.blkid());
        let tracker = UnfinalizedBlockTracker::new_empty(finalized_epoch);
        let fcm_state = fixture.fcm_state_at(tracker, &chain.x1).await;

        // A history-base anchor exists only as a terminal-header record; a
        // reorg pivoting to it must still resolve its slot.
        let anchor = make_storage_block(7, OLBlockId::from(Buf32::zero()));
        let anchor_id = anchor.header().compute_blkid();
        fixture
            .ctx
            .storage()
            .put_ol_header(anchor.header().clone())
            .await;
        assert_eq!(
            fixture.ctx.storage().get_ol_block(anchor_id).await.unwrap(),
            None,
            "anchor must be header-only for this test"
        );

        assert_eq!(
            fcm_state
                .get_block_slot(anchor_id)
                .await
                .expect("header-only slot lookup"),
            7
        );
    }

    #[tokio::test]
    async fn record_observed_finalized_epoch_classifies_ordering() {
        let chain = LinearChain::new();
        let fixture = chain.fixture_without_x4().await;
        let finalized_epoch =
            EpochCommitment::new(1, chain.x1.commitment().slot(), chain.x1.blkid());
        let tracker = UnfinalizedBlockTracker::new_empty(finalized_epoch);
        let mut fcm_state = fixture.fcm_state_at(tracker, &chain.x1).await;

        assert!(!fcm_state.record_observed_finalized_epoch(finalized_epoch));

        let strict_regression = EpochCommitment::new(0, 0, chain.genesis.blkid());
        assert!(!fcm_state.record_observed_finalized_epoch(strict_regression));

        let epoch_up_slot_flat =
            EpochCommitment::new(2, finalized_epoch.last_slot(), chain.x2.blkid());
        assert!(!fcm_state.record_observed_finalized_epoch(epoch_up_slot_flat));

        let slot_up_epoch_flat = EpochCommitment::new(
            finalized_epoch.epoch(),
            chain.x2.commitment().slot(),
            chain.x2.blkid(),
        );
        assert!(!fcm_state.record_observed_finalized_epoch(slot_up_epoch_flat));

        let strict_advance =
            EpochCommitment::new(2, chain.x2.commitment().slot(), chain.x2.blkid());
        assert!(fcm_state.record_observed_finalized_epoch(strict_advance));
        assert_eq!(*fcm_state.latest_observed_finalized_epoch(), strict_advance);
    }

    #[tokio::test]
    async fn handle_new_state_update_ignores_repeated_finalized_epoch() -> anyhow::Result<()> {
        let (genesis, _) = execute_test_genesis();
        let genesis_epoch = EpochCommitment::new(0, 0, genesis.blkid());
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch)),
        );
        seed_executed_block(ctx.storage(), &genesis, BlockStatus::Valid).await;
        ctx.storage().seed_canonical_genesis(genesis.blkid());

        let tracker = empty_tracker(&genesis);
        let inner = FcmInnerState::new(
            tracker,
            genesis.commitment(),
            Arc::new(genesis.state.clone()),
            genesis_epoch,
            Vec::new(),
        );
        let mut fcm_state = FcmServiceState::new(ctx.clone(), inner);

        handle_new_state_update(&mut fcm_state).await?;

        assert!(ctx.finalized_epochs().is_empty());
        assert_eq!(*fcm_state.latest_observed_finalized_epoch(), genesis_epoch);

        Ok(())
    }

    #[tokio::test]
    async fn handle_new_state_update_retries_pending_finalized_epoch() -> anyhow::Result<()> {
        let (genesis, mut ol_state) = execute_test_genesis();
        let terminal =
            execute_terminal_test_block_in_epoch(&mut ol_state, &genesis.block, 1_100, 1, 1);
        let tip = execute_test_block_in_epoch(&mut ol_state, &terminal.block, 1_200, 2, 2);
        let pending_epoch = EpochCommitment::from_terminal(1, terminal.commitment());
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(pending_epoch))
                .with_last_confirmed_epoch(Some(pending_epoch)),
        );
        seed_executed_block(ctx.storage(), &genesis, BlockStatus::Valid).await;
        seed_executed_block(ctx.storage(), &terminal, BlockStatus::Valid).await;
        seed_executed_block(ctx.storage(), &tip, BlockStatus::Valid).await;
        let tracker = tracker_with_blocks(&genesis, &[&terminal, &tip]);
        let inner = FcmInnerState::new(
            tracker,
            tip.commitment(),
            Arc::new(tip.state),
            pending_epoch,
            Vec::new(),
        );
        let mut fcm_state = FcmServiceState::new(ctx.clone(), inner);
        assert!(fcm_state.record_observed_finalized_epoch(pending_epoch));

        handle_new_state_update(&mut fcm_state).await?;

        assert_eq!(ctx.finalized_epochs(), vec![pending_epoch]);
        assert_eq!(*fcm_state.chain_tracker().finalized_epoch(), pending_epoch);
        let statuses = ctx.published_statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].finalized_epoch(), pending_epoch);
        assert_eq!(statuses[0].recently_complete_epoch(), pending_epoch);

        Ok(())
    }

    #[tokio::test]
    async fn test_sync_status_reports_completed_epoch_from_selected_reorg_branch(
    ) -> anyhow::Result<()> {
        let (genesis, genesis_state) = execute_test_genesis();
        // Both branches complete epoch 1 and enter epoch 2 with different terminals.
        let mut a_state = genesis_state.clone();
        let a1 = execute_terminal_test_block_in_epoch(&mut a_state, &genesis.block, 1_100, 1, 1);
        let a2 = execute_test_block_in_epoch(&mut a_state, &a1.block, 1_200, 2, 2);
        let mut b_state = genesis_state;
        let b1 = execute_terminal_test_block_in_epoch(&mut b_state, &genesis.block, 2_100, 1, 1);
        let b2 = execute_test_block_in_epoch(&mut b_state, &b1.block, 2_200, 2, 2);
        let b3 = execute_test_block_in_epoch(&mut b_state, &b2.block, 2_300, 3, 2);
        let blocks = [&a1, &a2, &b1, &b2, &b3];
        let fixture = FcmTestFixture::new(&genesis, &blocks).await;
        let mut state = fixture
            .fcm_state_at(tracker_with_blocks(&genesis, &blocks), &a2)
            .await;

        // Publish on branch A, then select the longer branch B and publish again.
        publish_sync_status(&state).await?;

        let update = expected_tip_update(&a2, &b3, state.chain_tracker())?;
        apply_tip_update(update, &mut state, &b3.block).await?;
        publish_sync_status(&state).await?;

        // Each status must report the completed epoch on the branch selected at publication.
        let statuses = fixture.ctx.published_statuses();
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].tip(), a2.commitment());
        assert_eq!(
            statuses[0].recently_complete_epoch(),
            EpochCommitment::from_terminal(1, a1.commitment())
        );
        assert_eq!(statuses[1].tip(), b3.commitment());
        assert_eq!(
            statuses[1].recently_complete_epoch(),
            EpochCommitment::from_terminal(1, b1.commitment())
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_terminal_tip_extension_updates_completed_epoch() -> anyhow::Result<()> {
        let (genesis, mut ol_state) = execute_test_genesis();
        let parent = execute_test_block_in_epoch(&mut ol_state, &genesis.block, 1_100, 1, 1);
        let terminal =
            execute_terminal_test_block_in_epoch(&mut ol_state, &parent.block, 1_200, 2, 1);
        let blocks = [&parent, &terminal];
        let fixture = FcmTestFixture::new(&genesis, &blocks).await;
        let tracker = tracker_with_blocks(&genesis, &blocks);
        let mut state = fixture.fcm_state_at(tracker, &parent).await;

        // A direct terminal extension replaces the selected branch's completed epoch.
        let update = expected_tip_update(&parent, &terminal, state.chain_tracker())?;
        apply_tip_update(update, &mut state, &terminal.block).await?;
        publish_sync_status(&state).await?;

        assert_eq!(
            fixture.ctx.published_statuses()[0].recently_complete_epoch(),
            EpochCommitment::from_terminal(1, terminal.commitment())
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_tip_revert_restores_completed_epoch() -> anyhow::Result<()> {
        let (genesis, mut ol_state) = execute_test_genesis();
        let first_terminal =
            execute_terminal_test_block_in_epoch(&mut ol_state, &genesis.block, 1_100, 1, 1);
        let pivot = execute_test_block_in_epoch(&mut ol_state, &first_terminal.block, 1_200, 2, 2);
        let second_terminal =
            execute_terminal_test_block_in_epoch(&mut ol_state, &pivot.block, 1_300, 3, 2);
        let tip = execute_test_block_in_epoch(&mut ol_state, &second_terminal.block, 1_400, 4, 3);
        let blocks = [&first_terminal, &pivot, &second_terminal, &tip];
        let fixture = FcmTestFixture::new(&genesis, &blocks).await;
        let tracker = tracker_with_blocks(&genesis, &blocks);
        let mut state = fixture.fcm_state_at(tracker, &tip).await;

        // A nonterminal revert target must walk to its branch's preceding terminal.
        let update = expected_tip_update(&tip, &pivot, state.chain_tracker())?;
        assert!(matches!(update, TipUpdate::Revert(..)));
        apply_tip_update(update, &mut state, &pivot.block).await?;
        publish_sync_status(&state).await?;

        assert_eq!(
            fixture.ctx.published_statuses()[0].recently_complete_epoch(),
            EpochCommitment::from_terminal(1, first_terminal.commitment())
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_tip_header_commitment_mismatch_prevents_sync_status_publication() {
        let (genesis, _) = execute_test_genesis();
        let fixture = FcmTestFixture::new(&genesis, &[]).await;
        let expected = genesis.commitment();
        // Return a mutated header under the selected tip's ID without changing ancestry storage.
        let mut mismatched_header = genesis.block.header().clone();
        mismatched_header.flags.set_is_terminal(false);
        let actual = mismatched_header.compute_block_commitment();
        assert_ne!(actual, expected);
        let state = fixture
            .fcm_state_at(empty_tracker(&genesis), &genesis)
            .await;
        fixture
            .ctx
            .storage()
            .override_ol_header(genesis.blkid(), mismatched_header);

        // Publication must reject the keyed-header mismatch before emitting a status.
        let error = publish_sync_status(&state).await.unwrap_err();
        assert!(matches!(
            error.downcast_ref::<Error>(),
            Some(Error::OLTipHeaderCommitmentMismatch {
                expected: error_expected,
                actual: error_actual,
            }) if *error_expected == expected && *error_actual == actual
        ));
        assert!(fixture.ctx.published_statuses().is_empty());
    }

    #[tokio::test]
    async fn test_nonterminal_epoch_zero_fails_completed_epoch_initialization() {
        let (mut genesis, _) = execute_test_genesis();
        // Remove genesis's terminal flag. Slot zero must not bypass the
        // provider's rejection of a start with no preceding epoch.
        let mut header = genesis.block.header().clone();
        header.flags.set_is_terminal(false);
        genesis.block = OLBlockV1::new(
            SignedOLBlockHeaderV1::new(header, Buf64::zero()),
            genesis.block.body().clone(),
        );
        let fixture = FcmTestFixture::new(&genesis, &[]).await;

        // A nonterminal epoch-zero tip has no completed predecessor to cache.
        let error = fixture
            .expect_fcm_state_error(empty_tracker(&genesis), &genesis)
            .await;
        assert!(matches!(
            error.downcast_ref::<BlockAncestryError>(),
            Some(BlockAncestryError::EpochZeroHasNoPreviousEpoch(block))
                if *block == genesis.commitment()
        ));
        assert!(fixture.ctx.published_statuses().is_empty());
    }

    #[tokio::test]
    async fn test_terminal_genesis_is_reported_as_completed_epoch() -> anyhow::Result<()> {
        let (genesis, _) = execute_test_genesis();
        let fixture = FcmTestFixture::new(&genesis, &[]).await;
        let state = fixture
            .fcm_state_at(empty_tracker(&genesis), &genesis)
            .await;

        // Genesis is terminal, so it is the latest completed epoch without an ancestry walk.
        publish_sync_status(&state).await?;

        let statuses = fixture.ctx.published_statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].tip(), genesis.commitment());
        assert_eq!(
            statuses[0].recently_complete_epoch(),
            EpochCommitment::from_terminal(0, genesis.commitment())
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_terminal_history_base_is_reported_as_completed_epoch() -> anyhow::Result<()> {
        let (genesis, mut ol_state) = execute_test_genesis();
        let terminal =
            execute_terminal_test_block_in_epoch(&mut ol_state, &genesis.block, 1_100, 1, 1);
        let fixture = FcmTestFixture::new(&genesis, &[&terminal]).await;
        // A terminal history base has its header and state, but no body or older parents.
        let epoch = promote_history_base(&fixture, &genesis, &terminal).await?;
        let tracker = UnfinalizedBlockTracker::new_empty(epoch);
        let state = fixture.fcm_state_at(tracker, &terminal).await;

        // A terminal tip completes its own epoch without walking into pruned history.
        publish_sync_status(&state).await?;

        let status = fixture.ctx.published_statuses()[0];
        assert_eq!(status.tip(), terminal.commitment());
        assert_eq!(status.recently_complete_epoch(), epoch);
        assert_eq!(status.tip_epoch(), 1);
        assert!(status.tip_is_terminal());

        Ok(())
    }

    #[tokio::test]
    async fn test_history_base_is_reported_as_completed_epoch_for_child_tip() -> anyhow::Result<()>
    {
        let (genesis, mut ol_state) = execute_test_genesis();
        let terminal =
            execute_terminal_test_block_in_epoch(&mut ol_state, &genesis.block, 1_100, 1, 1);
        let child = execute_test_block_in_epoch(&mut ol_state, &terminal.block, 1_200, 2, 2);
        let fixture = FcmTestFixture::new(&genesis, &[&terminal, &child]).await;

        // Retain only the history-base header below the child; no older full block is readable.
        let epoch = promote_history_base(&fixture, &genesis, &terminal).await?;

        let mut tracker = UnfinalizedBlockTracker::new_empty(epoch);
        attach_test_block(&mut tracker, &child);
        let state = fixture.fcm_state_at(tracker, &child).await;

        // The nonterminal child must resolve the retained terminal as its completed epoch.
        publish_sync_status(&state).await?;

        let status = fixture.ctx.published_statuses()[0];
        assert_eq!(status.tip(), child.commitment());
        assert_eq!(status.recently_complete_epoch(), epoch);
        Ok(())
    }

    #[tokio::test]
    async fn test_missing_ancestor_fails_completed_epoch_initialization() {
        let (genesis, mut ol_state) = execute_test_genesis();
        let parent = execute_test_block(&mut ol_state, &genesis.block, 1_100, 1);
        let tip = execute_test_block(&mut ol_state, &parent.block, 1_200, 2);
        let fixture = FcmTestFixture::new(&genesis, &[&tip]).await;
        // Execution was completed, but the required parent header is no longer readable.

        // Initializing the cached completed epoch must preserve the typed ancestry failure.
        let error = fixture
            .expect_fcm_state_error(tracker_with_blocks(&genesis, &[&parent, &tip]), &tip)
            .await;
        assert!(matches!(error.downcast_ref::<BlockAncestryError>(),
            Some(BlockAncestryError::MissingHeader(id)) if *id == parent.blkid()));
        assert!(fixture.ctx.published_statuses().is_empty());
    }

    #[tokio::test]
    async fn test_missing_epoch_terminal_fails_completed_epoch_initialization() {
        let (genesis, mut ol_state) = execute_test_genesis();
        let terminal =
            execute_terminal_test_block_in_epoch(&mut ol_state, &genesis.block, 1_100, 1, 1);
        let mut tip = execute_test_block_in_epoch(&mut ol_state, &terminal.block, 1_200, 2, 2);
        // Inject an epoch transition whose parent is not terminal. Recompute the
        // parent link so this exercises the epoch boundary, not an ID mismatch.
        let mut parent_header = terminal.block.header().clone();
        parent_header.flags.set_is_terminal(false);
        let mut tip_header = tip.block.header().clone();
        tip_header.parent_blkid = parent_header.compute_blkid();
        tip.block = OLBlockV1::new(
            SignedOLBlockHeaderV1::new(tip_header, Buf64::zero()),
            tip.block.body().clone(),
        );
        let fixture = FcmTestFixture::new(&genesis, &[&tip]).await;
        fixture.ctx.storage().put_ol_header(parent_header).await;

        // The malformed epoch transition must fail while initializing the completed epoch.
        let error = fixture
            .expect_fcm_state_error(empty_tracker(&genesis), &tip)
            .await;
        assert!(matches!(
            error.downcast_ref::<BlockAncestryError>(),
            Some(BlockAncestryError::UnexpectedEpoch {
                expected: 2,
                actual: 1,
                ..
            })
        ));
        assert!(fixture.ctx.published_statuses().is_empty());
    }

    #[tokio::test]
    async fn test_non_descending_parent_slot_fails_completed_epoch_initialization() {
        let (genesis, mut ol_state) = execute_test_genesis();
        let mut tip = execute_test_block(&mut ol_state, &genesis.block, 1_100, 1);
        // Give the parent the child's slot and update the link to its new ID.
        let mut parent_header = genesis.block.header().clone();
        parent_header.slot = tip.commitment().slot();
        let mut tip_header = tip.block.header().clone();
        tip_header.parent_blkid = parent_header.compute_blkid();
        tip.block = OLBlockV1::new(
            SignedOLBlockHeaderV1::new(tip_header, Buf64::zero()),
            tip.block.body().clone(),
        );
        let fixture = FcmTestFixture::new(&genesis, &[&tip]).await;
        fixture.ctx.storage().put_ol_header(parent_header).await;

        // The non-descending parent link must fail while initializing the completed epoch.
        let error = fixture
            .expect_fcm_state_error(empty_tracker(&genesis), &tip)
            .await;
        assert!(matches!(
            error.downcast_ref::<BlockAncestryError>(),
            Some(BlockAncestryError::ParentSlotMismatch {
                parent_slot: 1,
                child,
            }) if child.slot() == 1
        ));
        assert!(fixture.ctx.published_statuses().is_empty());
    }

    #[tokio::test]
    async fn reorg_applies_up_branch_to_new_tip() -> anyhow::Result<()> {
        let fork = TestFork::new();
        let fixture = fork.fixture().await;
        seed_executed_block(fixture.ctx.storage(), &fork.b3, BlockStatus::Valid).await;
        let tracker = fork.tracker_with_b3();
        let mut fcm_state = fixture.fcm_state_at(tracker, &fork.a2).await;
        let update = expected_tip_update(&fork.a2, &fork.b3, fcm_state.chain_tracker())?;

        apply_tip_update(update, &mut fcm_state, &fork.b3.block).await?;

        assert_eq!(fcm_state.cur_best_block(), fork.b3.commitment());
        assert_eq!(
            fcm_state.cur_ol_state().chainstate().cur_slot(),
            fork.b3.state.chainstate().cur_slot()
        );
        assert_eq!(
            fixture.ctx.safe_tip_updates(),
            vec![
                fork.genesis.commitment(),
                fork.b1.commitment(),
                fork.b2.commitment(),
                fork.b3.commitment()
            ]
        );

        Ok(())
    }

    #[tokio::test]
    async fn single_block_reorg_applies_one_up_block() -> anyhow::Result<()> {
        let fork = TestFork::new();
        let fixture = fork.fixture().await;
        let tracker = fork.tracker_with_a1_b1();
        let mut fcm_state = fixture.fcm_state_at(tracker, &fork.a1).await;
        let update = expected_tip_update(&fork.a1, &fork.b1, fcm_state.chain_tracker())?;

        apply_tip_update(update, &mut fcm_state, &fork.b1.block).await?;

        assert_eq!(fcm_state.cur_best_block(), fork.b1.commitment());
        assert_eq!(
            fcm_state.cur_ol_state().chainstate().cur_slot(),
            fork.b1.state.chainstate().cur_slot()
        );
        assert_eq!(
            fixture.ctx.safe_tip_updates(),
            vec![fork.genesis.commitment(), fork.b1.commitment()]
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_tip_extension_rejects_block_from_another_parent() -> anyhow::Result<()> {
        let fork = TestFork::new();
        let fixture = fork.fixture().await;
        let tracker = fork.tracker_without_b3();
        let mut fcm_state = fixture.fcm_state_at(tracker, &fork.a1).await;
        let update = TipUpdate::ExtendTip(fork.a1.blkid(), fork.b2.blkid());

        // The tracker-selected block is not a child of the current tip in stored history.
        let err = apply_tip_update(update, &mut fcm_state, &fork.b2.block)
            .await
            .expect_err("tip extension must follow the selected tip's parent link");

        assert!(matches!(
            err.downcast_ref::<Error>(),
            Some(Error::OLApplyBlockParentMismatch(block, expected_parent, got_parent))
                if *block == fork.b2.commitment()
                    && *expected_parent == fork.a1.commitment()
                    && *got_parent == fork.b1.blkid()
        ));
        assert_eq!(fcm_state.cur_best_block(), fork.a1.commitment());

        Ok(())
    }

    #[tokio::test]
    async fn reorg_rejects_up_block_with_wrong_parent() -> anyhow::Result<()> {
        let fork = TestFork::new();
        let fixture = fork.fixture().await;
        let mut tracker = tracker_with_blocks(&fork.genesis, &[&fork.a1]);
        tracker
            .attach_block(
                fork.a2.block.header().slot(),
                fork.a2.blkid(),
                fork.genesis.blkid(),
            )
            .expect("test setup should attach A2 with genesis as tracked parent");

        let mut fcm_state = fixture.fcm_state_at(tracker, &fork.a1).await;
        let update = expected_tip_update(&fork.a1, &fork.a2, fcm_state.chain_tracker())?;

        let err = apply_tip_update(update, &mut fcm_state, &fork.a2.block)
            .await
            .expect_err("storage header parent must match current FCM tip");

        assert!(matches!(
            err.downcast_ref::<Error>(),
            Some(Error::OLApplyBlockParentMismatch(block, expected_parent, got_parent))
                if *block == fork.a2.commitment()
                    && *expected_parent == fork.genesis.commitment()
                    && *got_parent == fork.a1.blkid()
        ));
        assert_eq!(fcm_state.cur_best_block(), fork.genesis.commitment());

        Ok(())
    }

    #[tokio::test]
    async fn reorg_missing_up_state_errors_after_partial_apply() -> anyhow::Result<()> {
        let fork = TestFork::new();
        let fixture = fork.fixture().await;
        fixture
            .ctx
            .storage()
            .put_ol_block(fork.b3.block.clone())
            .await;
        let tracker = fork.tracker_with_b3();
        let mut fcm_state = fixture.fcm_state_at(tracker, &fork.a2).await;
        let update = expected_tip_update(&fork.a2, &fork.b3, fcm_state.chain_tracker())?;

        let err = apply_tip_update(update, &mut fcm_state, &fork.b3.block)
            .await
            .expect_err("missing B3 state should fail reorg apply");

        assert!(matches!(
            err.downcast_ref::<Error>(),
            Some(Error::MissingOLState(commitment)) if *commitment == fork.b3.commitment()
        ));
        assert_eq!(
            fcm_state.cur_best_block(),
            fork.b2.commitment(),
            "mid-loop failures bubble without compensating rollback"
        );

        Ok(())
    }

    #[tokio::test]
    async fn process_fc_message_publishes_reorg_new_tip() -> anyhow::Result<()> {
        let fork = TestFork::new();
        let fixture = fork.fixture().await;
        seed_executed_block(fixture.ctx.storage(), &fork.b3, BlockStatus::Valid).await;
        let tracker = fork.tracker_without_b3();
        let mut fcm_state = fixture.fcm_state_at(tracker, &fork.a2).await;

        process_fc_message(
            &ForkChoiceMessage::NewBlock(fork.b3.blkid()),
            &mut fcm_state,
        )
        .await?;

        let statuses = fixture.ctx.published_statuses();
        assert_eq!(statuses.len(), 1);
        let status = &statuses[0];
        assert_eq!(status.tip(), fork.b3.commitment());
        assert_eq!(fcm_state.cur_best_block(), fork.b3.commitment());
        assert_eq!(fixture.ctx.executed_blocks(), vec![fork.b3.commitment()]);

        Ok(())
    }

    /// A reorg from branch A to branch B must rewrite the canonical index to the
    /// new branch and drop the abandoned branch's entries, including any slot the
    /// shorter branch no longer reaches.
    #[tokio::test]
    async fn reorg_rewrites_canonical_index_and_drops_abandoned_branch() -> anyhow::Result<()> {
        let fork = TestFork::new();
        let fixture = fork.fixture().await;
        seed_executed_block(fixture.ctx.storage(), &fork.b3, BlockStatus::Valid).await;
        let tracker = fork.tracker_without_b3();
        let mut fcm_state = fixture.fcm_state_at(tracker, &fork.a2).await;

        // Seed the canonical index as if branch A were the live chain.
        fixture
            .ctx
            .storage()
            .replace_canonical_suffix_from(1, vec![fork.a1.blkid(), fork.a2.blkid()])
            .await?;

        process_fc_message(
            &ForkChoiceMessage::NewBlock(fork.b3.blkid()),
            &mut fcm_state,
        )
        .await?;

        let storage = fixture.ctx.storage();
        // Branch B is now canonical at every slot.
        assert_eq!(
            storage.get_canonical_block_at(1).await?,
            Some(fork.b1.commitment())
        );
        assert_eq!(
            storage.get_canonical_block_at(2).await?,
            Some(fork.b2.commitment())
        );
        assert_eq!(
            storage.get_canonical_block_at(3).await?,
            Some(fork.b3.commitment())
        );
        // Branch A's blocks no longer win their slots.
        assert_ne!(
            storage.get_canonical_block_at(1).await?,
            Some(fork.a1.commitment())
        );
        assert_ne!(
            storage.get_canonical_block_at(2).await?,
            Some(fork.a2.commitment())
        );

        Ok(())
    }

    #[tokio::test]
    async fn revert_truncates_canonical_index_above_new_tip() -> anyhow::Result<()> {
        let chain = LinearChain::new();
        let fixture = chain.fixture_without_x4().await;
        let tracker = chain.tracker_through_x3();
        let mut fcm_state = fixture.fcm_state_at(tracker, &chain.x3).await;

        let storage = fixture.ctx.storage();
        storage
            .replace_canonical_suffix_from(
                1,
                vec![chain.x1.blkid(), chain.x2.blkid(), chain.x3.blkid()],
            )
            .await?;

        let update = expected_tip_update(&chain.x3, &chain.x1, fcm_state.chain_tracker())?;
        assert!(matches!(update, TipUpdate::Revert(..)));

        apply_tip_update(update, &mut fcm_state, &chain.x1.block).await?;

        assert_eq!(fcm_state.cur_best_block(), chain.x1.commitment());
        assert_eq!(
            storage.get_canonical_block_at(1).await?,
            Some(chain.x1.commitment())
        );
        assert_eq!(storage.get_canonical_block_at(2).await?, None);
        assert_eq!(storage.get_canonical_block_at(3).await?, None);

        Ok(())
    }

    #[tokio::test]
    async fn reconcile_truncates_stale_canonical_entries_on_restart() -> anyhow::Result<()> {
        let chain = LinearChain::new();
        let fixture = chain.fixture_without_x4().await;
        let tracker = tracker_with_blocks(&chain.genesis, &[&chain.x1]);

        let storage = fixture.ctx.storage();
        // Simulate a crash that left the index pointing past the recovered tip (x1): slots 2 and 3
        // still hold blocks no longer canonical.
        storage
            .replace_canonical_suffix_from(
                1,
                vec![chain.x1.blkid(), chain.x2.blkid(), chain.x3.blkid()],
            )
            .await?;

        reconcile_canonical_blocks_index(&tracker, chain.x1.commitment(), storage).await?;

        assert_eq!(
            storage.get_canonical_block_at(1).await?,
            Some(chain.x1.commitment())
        );
        assert_eq!(storage.get_canonical_block_at(2).await?, None);
        assert_eq!(storage.get_canonical_block_at(3).await?, None);

        Ok(())
    }

    #[tokio::test]
    async fn startup_preserves_canonical_tip_on_equal_slot_forks() -> anyhow::Result<()> {
        let fork = TestFork::new();
        let fixture = fork.fixture().await;
        let (canonical_1, canonical_2, other_1, other_2) = if fork.a2.blkid() > fork.b2.blkid() {
            (&fork.a1, &fork.a2, &fork.b1, &fork.b2)
        } else {
            (&fork.b1, &fork.b2, &fork.a1, &fork.a2)
        };
        assert!(canonical_2.blkid() > other_2.blkid());

        fixture
            .ctx
            .storage()
            .replace_canonical_suffix_from(1, vec![canonical_1.blkid(), canonical_2.blkid()])
            .await?;

        let mut fcm_state = init_fcm_service_state(fixture.ctx).await?;
        <FcmService<StubFcmContext> as AsyncService>::on_launch(&mut fcm_state).await?;
        assert_eq!(
            *fcm_state.ctx().accepted_blocks.lock().unwrap(),
            vec![canonical_1.commitment(), canonical_2.commitment()]
        );
        assert!(fcm_state.ctx().executed_blocks().is_empty());

        assert_eq!(fcm_state.cur_best_block(), canonical_2.commitment());
        let reconcile_targets = fcm_state.ctx().startup_mmr_reconcile_targets();
        assert_eq!(reconcile_targets.len(), 1);
        assert_eq!(
            reconcile_targets[0].rejected_indexing_blocks,
            BTreeSet::from([other_1.commitment(), other_2.commitment()])
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_startup_reconciles_mmr_to_repaired_tip() -> anyhow::Result<()> {
        let chain = LinearChain::new();
        let mut state = MemoryStateBaseLayer::from_container(chain.x4.state.clone());
        let terminal =
            execute_terminal_test_block_in_epoch(&mut state, &chain.x4.block, 3_500, 5, 1);
        let fixture = FcmTestFixture::new(
            &chain.genesis,
            &[&chain.x1, &chain.x2, &chain.x3, &chain.x4, &terminal],
        )
        .await;

        assert_eq!(terminal.block.header().epoch(), 1);
        assert_eq!(terminal.state.chainstate().cur_epoch(), 2);

        let fcm_state = init_fcm_service_state(fixture.ctx.clone()).await?;

        assert_eq!(fcm_state.cur_best_block(), terminal.commitment());
        let reconcile_targets = fixture.ctx.startup_mmr_reconcile_targets();
        assert_eq!(reconcile_targets.len(), 1);
        let reconcile_target = &reconcile_targets[0];
        assert_eq!(reconcile_target.block, terminal.commitment());
        assert_eq!(reconcile_target.epoch, terminal.block.header().epoch());
        assert_eq!(
            reconcile_target.state.chainstate().cur_slot(),
            terminal.state.chainstate().cur_slot()
        );
        assert!(reconcile_target.rejected_indexing_blocks.is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn test_startup_mmr_reconcile_stops_at_promoted_history_base() -> anyhow::Result<()> {
        let chain = LinearChain::new();
        let mut state = MemoryStateBaseLayer::from_container(chain.x4.state.clone());
        let terminal =
            execute_terminal_test_block_in_epoch(&mut state, &chain.x4.block, 3_500, 5, 1);
        let history_base = EpochCommitment::new(
            terminal.block.header().epoch(),
            terminal.commitment().slot(),
            terminal.blkid(),
        );
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(history_base))
                .with_last_confirmed_epoch(Some(history_base)),
        );

        // A promoted checkpoint-sync datadir has the anchor header/state but may
        // not retain the full intra-epoch parent chain below it.
        ctx.storage().seed_canonical_genesis(chain.genesis.blkid());
        ctx.storage()
            .put_ol_header(terminal.block.header().clone())
            .await;
        ctx.storage()
            .put_toplevel_ol_state(terminal.commitment(), terminal.state.clone())
            .await;
        ctx.storage().set_history_base(history_base);
        ctx.storage()
            .replace_canonical_suffix_from(terminal.commitment().slot(), vec![terminal.blkid()])
            .await?;

        assert_eq!(ctx.storage().get_ol_block(terminal.blkid()).await?, None);
        assert_eq!(ctx.storage().get_ol_header(chain.x4.blkid()).await?, None);

        let fcm_state = init_fcm_service_state(ctx.clone()).await?;

        assert_eq!(fcm_state.cur_best_block(), terminal.commitment());
        let reconcile_targets = ctx.startup_mmr_reconcile_targets();
        assert_eq!(reconcile_targets.len(), 1);
        assert_eq!(reconcile_targets[0].block, terminal.commitment());
        assert_eq!(reconcile_targets[0].epoch, terminal.block.header().epoch());
        assert!(reconcile_targets[0].rejected_indexing_blocks.is_empty());

        Ok(())
    }

    #[tokio::test]
    async fn long_extend_applies_intermediate_blocks_to_new_tip() -> anyhow::Result<()> {
        let chain = LinearChain::new();
        let fixture = chain.fixture_without_x4().await;
        seed_executed_block(fixture.ctx.storage(), &chain.x4, BlockStatus::Valid).await;
        let tracker = chain.tracker_through_x4();
        let mut fcm_state = fixture.fcm_state_at(tracker, &chain.x1).await;
        let update = expected_tip_update(&chain.x1, &chain.x4, fcm_state.chain_tracker())?;

        assert!(matches!(update, TipUpdate::LongExtend(..)));

        apply_tip_update(update, &mut fcm_state, &chain.x4.block).await?;

        assert_eq!(fcm_state.cur_best_block(), chain.x4.commitment());
        assert_eq!(
            fcm_state.cur_ol_state().chainstate().cur_slot(),
            chain.x4.state.chainstate().cur_slot()
        );
        assert_eq!(
            fixture.ctx.safe_tip_updates(),
            vec![
                chain.x2.commitment(),
                chain.x3.commitment(),
                chain.x4.commitment()
            ]
        );

        Ok(())
    }

    #[tokio::test]
    async fn process_fc_message_publishes_long_extend_new_tip() -> anyhow::Result<()> {
        let chain = LinearChain::new();
        let fixture = chain.fixture_without_x4().await;
        seed_executed_block(fixture.ctx.storage(), &chain.x4, BlockStatus::Valid).await;
        let tracker = chain.tracker_through_x3();
        let mut fcm_state = fixture.fcm_state_at(tracker, &chain.x1).await;

        process_fc_message(
            &ForkChoiceMessage::NewBlock(chain.x4.blkid()),
            &mut fcm_state,
        )
        .await?;

        let statuses = fixture.ctx.published_statuses();
        assert_eq!(statuses.len(), 1);
        let status = &statuses[0];
        assert_eq!(status.tip(), chain.x4.commitment());
        assert_eq!(fcm_state.cur_best_block(), chain.x4.commitment());
        assert_eq!(fixture.ctx.executed_blocks(), vec![chain.x4.commitment()]);
        assert_eq!(
            fixture.ctx.safe_tip_updates(),
            vec![
                chain.x2.commitment(),
                chain.x3.commitment(),
                chain.x4.commitment()
            ]
        );

        Ok(())
    }

    fn make_block(slot: u64, signature: Option<Buf64>) -> OLBlockV1 {
        let body = OLBlockBodyV1::new_common(OLTxSegmentV1::new(vec![]).expect("empty tx segment"));
        let header = OLBlockHeaderV1::new(
            1_000 + slot,
            BlockFlagsV1::zero(),
            slot,
            0,
            OLBlockId::from(Buf32::zero()),
            body.compute_hash_commitment(),
            Buf32::zero(),
            Buf32::zero(),
        );
        let signed_header = match signature {
            Some(signature) => SignedOLBlockHeaderV1::new(header, signature),
            None => SignedOLBlockHeaderV1 {
                header,
                credential: OLBlockCredentialV1 {
                    schnorr_sig: None::<Buf64>.into(),
                },
            },
        };

        OLBlockV1::new(signed_header, body)
    }

    fn make_storage_block(slot: Slot, parent: OLBlockId) -> OLBlockV1 {
        make_storage_block_in_epoch(slot, 0, parent, slot == 0)
    }

    fn make_terminal_storage_block(slot: Slot, parent: OLBlockId) -> OLBlockV1 {
        make_storage_block_in_epoch(slot, 0, parent, true)
    }

    fn make_storage_block_in_epoch(
        slot: Slot,
        epoch: Epoch,
        parent: OLBlockId,
        terminal: bool,
    ) -> OLBlockV1 {
        let body = OLBlockBodyV1::new_common(OLTxSegmentV1::new(vec![]).expect("empty tx segment"));
        let mut flags = BlockFlagsV1::zero();
        flags.set_is_terminal(terminal);
        let header = OLBlockHeaderV1::new(
            1_000 + slot,
            flags,
            slot,
            epoch,
            parent,
            body.compute_hash_commitment(),
            Buf32::zero(),
            Buf32::zero(),
        );
        OLBlockV1::new(SignedOLBlockHeaderV1::new(header, Buf64::zero()), body)
    }

    fn sign_block(block: &OLBlockV1, signing_key: &Buf32) -> Buf64 {
        let msg: Buf32 = block.header().compute_blkid().into();
        sign_schnorr_sig(&msg, signing_key)
    }

    #[tokio::test]
    async fn on_launch_replays_startup_candidates_and_drains_them() -> anyhow::Result<()> {
        let chain = LinearChain::new();
        let genesis = chain.genesis.block.clone();
        let genesis_blkid = genesis.header().compute_blkid();
        let genesis_commitment = OLBlockCommitment::new(genesis.header().slot(), genesis_blkid);
        let genesis_epoch = EpochCommitment::new(0, genesis_commitment.slot(), genesis_blkid);
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch)),
        );

        let block1 = chain.x1.block.clone();
        let blkid1 = block1.header().compute_blkid();
        let commitment1 = OLBlockCommitment::new(block1.header().slot(), blkid1);
        let block2 = chain.x2.block.clone();
        let blkid2 = block2.header().compute_blkid();
        let commitment2 = OLBlockCommitment::new(block2.header().slot(), blkid2);

        ctx.storage()
            .put_executed_block(genesis, chain.genesis.state.clone(), BlockStatus::Valid)
            .await;
        for (block, commitment, state) in [
            (block1, commitment1, chain.x1.state.clone()),
            (block2, commitment2, chain.x2.state.clone()),
        ] {
            let blkid = block.header().compute_blkid();
            ctx.storage().put_ol_block(block).await;
            ctx.storage()
                .set_block_status(blkid, BlockStatus::Unchecked)
                .await?;
            ctx.storage().put_toplevel_ol_state(commitment, state).await;
        }
        ctx.storage().seed_canonical_genesis(genesis_blkid);

        let mut fcm_state = init_fcm_service_state(ctx.clone()).await?;

        <FcmService<StubFcmContext> as AsyncService>::on_launch(&mut fcm_state).await?;

        assert_eq!(ctx.executed_blocks(), vec![commitment1, commitment2]);
        assert_eq!(ctx.safe_tip_updates(), vec![commitment1, commitment2]);
        assert_eq!(fcm_state.cur_best_block(), commitment2);
        assert_eq!(fcm_state.take_startup_replay_candidates(), Vec::new());
        assert_eq!(
            ctx.storage().get_block_status(blkid1).await?,
            Some(BlockStatus::Valid)
        );
        assert_eq!(
            ctx.storage().get_block_status(blkid2).await?,
            Some(BlockStatus::Valid)
        );

        Ok(())
    }

    #[tokio::test]
    async fn on_launch_completes_valid_blocks_before_replaying_unchecked_blocks(
    ) -> anyhow::Result<()> {
        let chain = LinearChain::new();
        let genesis = chain.genesis.block.clone();
        let genesis_blkid = genesis.header().compute_blkid();
        let genesis_commitment = OLBlockCommitment::new(genesis.header().slot(), genesis_blkid);
        let genesis_epoch = EpochCommitment::new(0, genesis_commitment.slot(), genesis_blkid);
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch)),
        );

        let block1 = chain.x1.block.clone();
        let blkid1 = block1.header().compute_blkid();
        let commitment1 = OLBlockCommitment::new(block1.header().slot(), blkid1);
        let block2 = chain.x2.block.clone();
        let blkid2 = block2.header().compute_blkid();
        let commitment2 = OLBlockCommitment::new(block2.header().slot(), blkid2);

        ctx.storage()
            .put_executed_block(genesis, chain.genesis.state.clone(), BlockStatus::Valid)
            .await;
        for (block, commitment, state) in [
            (block1, commitment1, chain.x1.state.clone()),
            (block2, commitment2, chain.x2.state.clone()),
        ] {
            let blkid = block.header().compute_blkid();
            ctx.storage().put_ol_block(block).await;
            ctx.storage()
                .set_block_status(
                    blkid,
                    if commitment == commitment1 {
                        BlockStatus::Valid
                    } else {
                        BlockStatus::Unchecked
                    },
                )
                .await?;
            ctx.storage().put_toplevel_ol_state(commitment, state).await;
        }
        ctx.storage().seed_canonical_genesis(genesis_blkid);

        let mut fcm_state = init_fcm_service_state(ctx.clone()).await?;

        <FcmService<StubFcmContext> as AsyncService>::on_launch(&mut fcm_state).await?;

        assert_eq!(ctx.executed_blocks(), vec![commitment2]);
        assert_eq!(
            *ctx.accepted_blocks.lock().unwrap(),
            vec![commitment1, commitment2]
        );
        assert_eq!(ctx.safe_tip_updates(), vec![commitment2]);
        assert_eq!(fcm_state.cur_best_block(), commitment2);
        assert_eq!(fcm_state.take_startup_replay_candidates(), Vec::new());
        assert_eq!(
            ctx.storage().get_block_status(blkid1).await?,
            Some(BlockStatus::Valid)
        );
        assert_eq!(
            ctx.storage().get_block_status(blkid2).await?,
            Some(BlockStatus::Valid)
        );

        Ok(())
    }

    #[tokio::test]
    async fn stub_storage_round_trips_blocks_and_statuses() {
        let storage = StubFcmStorage::new().await;
        let block = make_storage_block(1, OLBlockId::from(Buf32::zero()));
        let blkid = block.header().compute_blkid();
        let commitment = OLBlockCommitment::new(block.header().slot(), blkid);

        storage.put_ol_block(block.clone()).await;

        assert_eq!(storage.get_ol_block(blkid).await.unwrap(), Some(block));
        assert_eq!(storage.get_blocks_at_height(1).await.unwrap(), vec![blkid]);
        // A plain put does not make a block canonical; that requires an explicit
        // canonical write.
        assert_eq!(storage.get_canonical_block_at(1).await.unwrap(), None);
        storage
            .replace_canonical_suffix_from(1, vec![blkid])
            .await
            .unwrap();
        assert_eq!(
            storage.get_canonical_block_at(1).await.unwrap(),
            Some(commitment)
        );
        assert_eq!(storage.get_block_status(blkid).await.unwrap(), None);

        assert!(storage
            .set_block_status(blkid, BlockStatus::Valid)
            .await
            .unwrap());
        assert_eq!(
            storage.get_block_status(blkid).await.unwrap(),
            Some(BlockStatus::Valid)
        );
    }

    #[tokio::test]
    async fn stub_storage_round_trips_executed_blocks() {
        let storage = StubFcmStorage::new().await;
        let state = make_genesis_state().into_container();
        let block = make_storage_block(0, OLBlockId::from(Buf32::zero()));
        let blkid = block.header().compute_blkid();
        let commitment = OLBlockCommitment::new(block.header().slot(), blkid);

        storage
            .put_executed_block(block, state, BlockStatus::Valid)
            .await;

        assert!(storage
            .get_toplevel_ol_state(commitment)
            .await
            .unwrap()
            .is_some());
        assert_eq!(
            storage.get_block_status(blkid).await.unwrap(),
            Some(BlockStatus::Valid)
        );
    }

    #[tokio::test]
    async fn picker_compares_header_only_current_tip() {
        let storage = StubFcmStorage::new().await;
        let current = make_storage_block(2, OLBlockId::from(Buf32::zero()));
        let current_id = current.header().compute_blkid();
        storage.put_ol_header(current.header().clone()).await;

        let candidate = make_storage_block(3, current_id);
        let candidate_id = candidate.header().compute_blkid();
        storage.put_ol_block(candidate).await;

        assert_eq!(storage.get_ol_block(current_id).await.unwrap(), None);
        assert_eq!(
            pick_best_block_async(&current_id, &[current_id, candidate_id], &storage)
                .await
                .expect("pick best block"),
            candidate_id
        );
    }

    #[tokio::test]
    async fn stub_storage_returns_missing_values_without_creating_statuses() {
        let storage = StubFcmStorage::new().await;
        let missing = OLBlockId::from(Buf32::zero());

        assert_eq!(storage.get_ol_block(missing).await.unwrap(), None);
        assert_eq!(storage.get_blocks_at_height(9).await.unwrap(), Vec::new());
        assert_eq!(storage.get_canonical_block_at(9).await.unwrap(), None);
        assert!(!storage
            .set_block_status(missing, BlockStatus::Invalid)
            .await
            .unwrap());
        assert_eq!(storage.get_block_status(missing).await.unwrap(), None);
    }

    #[tokio::test]
    async fn process_fc_message_uses_stub_context_and_publishes_status() {
        let chain = LinearChain::new();
        let genesis = chain.genesis.block.clone();
        let genesis_blkid = genesis.header().compute_blkid();
        let genesis_commitment = OLBlockCommitment::new(genesis.header().slot(), genesis_blkid);
        let genesis_epoch = EpochCommitment::new(0, genesis_commitment.slot(), genesis_blkid);
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch)),
        );

        let block = chain.x1.block.clone();
        let blkid = block.header().compute_blkid();
        let block_commitment = OLBlockCommitment::new(block.header().slot(), blkid);

        ctx.storage()
            .put_executed_block(genesis, chain.genesis.state.clone(), BlockStatus::Valid)
            .await;
        ctx.storage().put_ol_block(block).await;
        ctx.storage()
            .set_block_status(blkid, BlockStatus::Unchecked)
            .await
            .expect("set unchecked status");
        ctx.storage()
            .put_toplevel_ol_state(block_commitment, chain.x1.state.clone())
            .await;
        ctx.storage().seed_canonical_genesis(genesis_blkid);

        let mut fcm_state = init_fcm_service_state(ctx.clone())
            .await
            .expect("FCM state initializes from stub context");
        assert_eq!(fcm_state.take_startup_replay_candidates(), vec![blkid]);

        process_fc_message(&ForkChoiceMessage::NewBlock(blkid), &mut fcm_state)
            .await
            .expect("new block processes through stub context");

        assert_eq!(fcm_state.cur_best_block(), block_commitment);
        assert_eq!(ctx.executed_blocks(), vec![block_commitment]);
        assert_eq!(ctx.safe_tip_updates(), vec![block_commitment]);
        assert_eq!(ctx.finalized_epochs(), Vec::new());
        assert_eq!(*ctx.accepted_blocks.lock().unwrap(), vec![block_commitment]);
        assert_eq!(
            ctx.storage().get_block_status(blkid).await.unwrap(),
            Some(BlockStatus::Valid)
        );

        let statuses = ctx.published_statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].tip(), block_commitment);
        assert_eq!(statuses[0].recently_complete_epoch(), genesis_epoch);
        assert_eq!(statuses[0].confirmed_epoch(), genesis_epoch);
        assert_eq!(statuses[0].finalized_epoch(), genesis_epoch);
    }

    async fn terminal_summary_test_context(
        fail_summary_creation: bool,
        persist_terminal_state: bool,
    ) -> anyhow::Result<(
        Arc<StubFcmContext>,
        FcmServiceState<StubFcmContext>,
        OLBlockCommitment,
    )> {
        let genesis = make_storage_block(0, OLBlockId::from(Buf32::zero()));
        let genesis_commitment = genesis.header().compute_block_commitment();
        let genesis_epoch = EpochCommitment::new(0, 0, *genesis_commitment.blkid());
        let mut ctx = StubFcmContext::new()
            .await
            .with_last_finalized_epoch(Some(genesis_epoch))
            .with_last_confirmed_epoch(Some(genesis_epoch));
        ctx.fail_summary_creation = fail_summary_creation;
        let ctx = Arc::new(ctx);
        ctx.storage()
            .put_executed_block(
                genesis,
                make_genesis_state().into_container(),
                BlockStatus::Valid,
            )
            .await;
        ctx.storage()
            .seed_canonical_genesis(*genesis_commitment.blkid());
        let block = make_terminal_storage_block(1, *genesis_commitment.blkid());
        let terminal = ctx.storage().put_ol_block(block).await;
        if persist_terminal_state {
            ctx.storage()
                .put_toplevel_ol_state(terminal, make_genesis_state().into_container())
                .await;
        }
        let state = init_fcm_service_state(ctx.clone()).await?;
        Ok((ctx, state, terminal))
    }

    #[tokio::test]
    async fn process_fc_message_signals_worker_after_terminal_is_valid() -> anyhow::Result<()> {
        let (ctx, mut state, terminal) = terminal_summary_test_context(false, true).await?;
        process_fc_message(&ForkChoiceMessage::NewBlock(*terminal.blkid()), &mut state).await?;
        assert_eq!(*ctx.accepted_blocks.lock().unwrap(), vec![terminal]);
        assert_eq!(state.cur_best_block(), terminal);
        assert_eq!(ctx.published_statuses().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn process_fc_message_skips_acceptance_signal_after_post_execution_failure(
    ) -> anyhow::Result<()> {
        let (ctx, mut state, terminal) = terminal_summary_test_context(false, false).await?;
        // Execution succeeds in the stub, but applying the tip fails because its state is missing.
        process_fc_message(&ForkChoiceMessage::NewBlock(*terminal.blkid()), &mut state).await?;
        assert_eq!(ctx.executed_blocks(), vec![terminal]);
        assert_eq!(
            ctx.storage().get_block_status(*terminal.blkid()).await?,
            Some(BlockStatus::Invalid)
        );
        assert!(ctx.accepted_blocks.lock().unwrap().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn process_fc_message_summary_failure_preserves_valid_status() -> anyhow::Result<()> {
        let (ctx, mut state, terminal) = terminal_summary_test_context(true, true).await?;
        let err = process_fc_message(&ForkChoiceMessage::NewBlock(*terminal.blkid()), &mut state)
            .await
            .expect_err("summary failure is propagated");
        assert!(err
            .to_string()
            .contains("injected summary creation failure"));
        assert_eq!(
            ctx.storage().get_block_status(*terminal.blkid()).await?,
            Some(BlockStatus::Valid)
        );
        assert_eq!(*ctx.accepted_blocks.lock().unwrap(), vec![terminal]);
        assert!(ctx.rejected_blocks.lock().unwrap().is_empty());
        assert!(ctx.published_statuses().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn startup_acceptance_wakes_builder_without_unchecked_replay() -> anyhow::Result<()> {
        let (ctx, _, terminal) = terminal_summary_test_context(false, true).await?;
        ctx.storage()
            .set_block_status(*terminal.blkid(), BlockStatus::Valid)
            .await?;
        let mut state = init_fcm_service_state(ctx.clone()).await?;

        // Startup recovers the already-valid terminal without executing a new block.
        <FcmService<StubFcmContext> as AsyncService>::on_launch(&mut state).await?;

        assert_eq!(*ctx.accepted_blocks.lock().unwrap(), vec![terminal]);
        assert!(ctx.executed_blocks().is_empty());
        assert!(state.take_startup_replay_candidates().is_empty());
        let statuses = ctx.published_statuses();
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].tip(), terminal);
        Ok(())
    }

    #[tokio::test]
    async fn startup_acceptance_failure_stops_before_unchecked_replay() -> anyhow::Result<()> {
        let (ctx, _, terminal) = terminal_summary_test_context(true, true).await?;
        ctx.storage()
            .set_block_status(*terminal.blkid(), BlockStatus::Valid)
            .await?;
        let child = make_storage_block(terminal.slot() + 1, *terminal.blkid());
        let child_commitment = ctx.storage().put_ol_block(child).await;
        ctx.storage()
            .set_block_status(*child_commitment.blkid(), BlockStatus::Unchecked)
            .await?;
        let mut state = init_fcm_service_state(ctx.clone()).await?;

        let err = <FcmService<StubFcmContext> as AsyncService>::on_launch(&mut state)
            .await
            .expect_err("recovery must succeed before replay starts");
        assert!(format!("{err:#}").contains("injected summary creation failure"));
        assert!(ctx.executed_blocks().is_empty());
        assert_eq!(*ctx.accepted_blocks.lock().unwrap(), vec![terminal]);
        assert!(ctx.published_statuses().is_empty());
        assert_eq!(
            ctx.storage().get_block_status(*terminal.blkid()).await?,
            Some(BlockStatus::Valid)
        );
        assert_eq!(
            state.take_startup_replay_candidates(),
            vec![*child_commitment.blkid()]
        );
        Ok(())
    }

    #[tokio::test]
    async fn rejection_cleanup_failure_preserves_high_watermark() -> anyhow::Result<()> {
        let (ctx, state, block) = terminal_summary_test_context(false, false).await?;
        ctx.storage().set_block_high_watermark(block);
        *ctx.fail_rejection_cleanup.lock().unwrap() = true;
        let bundle = ctx.storage().get_ol_block(*block.blkid()).await?.unwrap();

        let err = set_block_status_and_clear_invalid_high_watermark(
            &state,
            &bundle,
            block,
            BlockStatus::Invalid,
        )
        .await
        .expect_err("rejection cleanup failure must propagate");
        assert!(format!("{err:#}").contains("injected rejection cleanup failure"));
        assert_eq!(ctx.storage().block_high_watermark(), Some(block));
        assert!(ctx.storage().indexing_rollbacks().is_empty());

        *ctx.fail_rejection_cleanup.lock().unwrap() = false;
        set_block_status_and_clear_invalid_high_watermark(
            &state,
            &bundle,
            block,
            BlockStatus::Invalid,
        )
        .await?;
        assert_eq!(ctx.storage().block_high_watermark(), None);
        assert_eq!(*ctx.rejected_blocks.lock().unwrap(), vec![block, block]);
        Ok(())
    }

    #[tokio::test]
    async fn process_fc_message_clears_high_watermark_for_invalid_block() -> anyhow::Result<()> {
        let (_, pk) = test_schnorr_keypair();
        let genesis = make_storage_block(0, OLBlockId::from(Buf32::zero()));
        let genesis_blkid = genesis.header().compute_blkid();
        let genesis_commitment = OLBlockCommitment::new(genesis.header().slot(), genesis_blkid);
        let genesis_epoch = EpochCommitment::new(0, genesis_commitment.slot(), genesis_blkid);
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch))
                .with_sequencer_predicate(schnorr_predicate(&pk)),
        );

        let block = make_storage_block(1, genesis_blkid);
        let blkid = block.header().compute_blkid();
        let block_commitment = OLBlockCommitment::new(block.header().slot(), blkid);

        ctx.storage()
            .put_executed_block(
                genesis,
                make_genesis_state().into_container(),
                BlockStatus::Valid,
            )
            .await;
        ctx.storage().put_ol_block(block).await;
        ctx.storage()
            .set_block_status(blkid, BlockStatus::Unchecked)
            .await?;
        ctx.storage().set_block_high_watermark(block_commitment);
        ctx.storage().seed_canonical_genesis(genesis_blkid);

        let mut fcm_state = init_fcm_service_state(ctx.clone()).await?;
        assert_eq!(fcm_state.take_startup_replay_candidates(), vec![blkid]);

        process_fc_message(&ForkChoiceMessage::NewBlock(blkid), &mut fcm_state).await?;

        assert_eq!(
            ctx.storage().get_block_status(blkid).await?,
            Some(BlockStatus::Invalid)
        );
        assert_eq!(ctx.storage().block_high_watermark(), None);
        // The rejected block's indexing writes are rolled back to its parent,
        // so a replacement block at the same slot can apply its own.
        assert_eq!(
            ctx.storage().indexing_rollbacks(),
            vec![(0, genesis_commitment)]
        );
        // Chain worker decides whether a rejected block needs summary cleanup.
        assert_eq!(*ctx.rejected_blocks.lock().unwrap(), vec![block_commitment]);

        Ok(())
    }

    /// A block that runs a spec this binary does not implement is not invalid,
    /// and neither is a block built on it. Both stay unchecked and unattached,
    /// across repeated processing and restarts, and an upgraded binary
    /// executes them on startup replay.
    #[tokio::test]
    async fn process_fc_message_leaves_upgrade_required_blocks_unchecked() -> anyhow::Result<()> {
        let chain = LinearChain::new();
        let genesis = chain.genesis.block.clone();
        let genesis_blkid = genesis.header().compute_blkid();
        let genesis_commitment = OLBlockCommitment::new(genesis.header().slot(), genesis_blkid);
        let genesis_epoch = EpochCommitment::new(0, genesis_commitment.slot(), genesis_blkid);
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch))
                .with_upgrade_required_at(1),
        );

        let block1 = chain.x1.block.clone();
        let blkid1 = block1.header().compute_blkid();
        let commitment1 = OLBlockCommitment::new(block1.header().slot(), blkid1);
        let block2 = chain.x2.block.clone();
        let blkid2 = block2.header().compute_blkid();
        let commitment2 = OLBlockCommitment::new(block2.header().slot(), blkid2);
        ctx.storage()
            .put_executed_block(genesis, chain.genesis.state.clone(), BlockStatus::Valid)
            .await;
        for (block, commitment, state) in [
            (block1, commitment1, chain.x1.state.clone()),
            (block2, commitment2, chain.x2.state.clone()),
        ] {
            let blkid = block.header().compute_blkid();
            ctx.storage().put_ol_block(block).await;
            ctx.storage()
                .set_block_status(blkid, BlockStatus::Unchecked)
                .await?;
            // The stub executes nothing, so the post-states that the upgraded
            // replay reads are stored up front.
            ctx.storage().put_toplevel_ol_state(commitment, state).await;
        }
        ctx.storage().set_block_high_watermark(commitment2);
        ctx.storage().seed_canonical_genesis(genesis_blkid);

        // Process both blocks at startup replay and again after a restart.
        for _ in 0..2 {
            let mut fcm_state = init_fcm_service_state(ctx.clone()).await?;
            assert_eq!(
                fcm_state.take_startup_replay_candidates(),
                vec![blkid1, blkid2]
            );
            for blkid in [blkid1, blkid2, blkid1, blkid2] {
                process_fc_message(&ForkChoiceMessage::NewBlock(blkid), &mut fcm_state).await?;
            }
            assert_eq!(fcm_state.cur_best_block(), genesis_commitment);
        }

        for blkid in [blkid1, blkid2] {
            assert_eq!(
                ctx.storage().get_block_status(blkid).await?,
                Some(BlockStatus::Unchecked)
            );
        }
        assert!(ctx.executed_blocks().is_empty());
        assert_eq!(ctx.storage().block_high_watermark(), Some(commitment2));
        assert!(ctx.storage().indexing_rollbacks().is_empty());
        assert!(ctx.published_statuses().is_empty());

        // An upgraded binary executes both on its startup replay.
        ctx.upgrade();
        let mut fcm_state = init_fcm_service_state(ctx.clone()).await?;
        <FcmService<StubFcmContext> as AsyncService>::on_launch(&mut fcm_state).await?;

        assert_eq!(ctx.executed_blocks(), vec![commitment1, commitment2]);
        assert_eq!(fcm_state.cur_best_block(), commitment2);
        for blkid in [blkid1, blkid2] {
            assert_eq!(
                ctx.storage().get_block_status(blkid).await?,
                Some(BlockStatus::Valid)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn process_fc_message_signals_rejected_terminal_block() -> anyhow::Result<()> {
        let (_, pk) = test_schnorr_keypair();
        let genesis = make_storage_block(0, OLBlockId::from(Buf32::zero()));
        let genesis_blkid = genesis.header().compute_blkid();
        let genesis_commitment = OLBlockCommitment::new(genesis.header().slot(), genesis_blkid);
        let genesis_epoch = EpochCommitment::new(0, genesis_commitment.slot(), genesis_blkid);
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch))
                .with_sequencer_predicate(schnorr_predicate(&pk)),
        );

        let block = make_terminal_storage_block(1, genesis_blkid);
        let blkid = block.header().compute_blkid();
        let block_commitment = OLBlockCommitment::new(block.header().slot(), blkid);

        ctx.storage()
            .put_executed_block(
                genesis,
                make_genesis_state().into_container(),
                BlockStatus::Valid,
            )
            .await;
        ctx.storage().put_ol_block(block).await;
        ctx.storage().set_block_high_watermark(block_commitment);
        ctx.storage().seed_canonical_genesis(genesis_blkid);

        let mut fcm_state = init_fcm_service_state(ctx.clone()).await?;

        process_fc_message(&ForkChoiceMessage::NewBlock(blkid), &mut fcm_state).await?;

        assert_eq!(
            ctx.storage().get_block_status(blkid).await?,
            Some(BlockStatus::Invalid)
        );
        assert_eq!(ctx.storage().block_high_watermark(), None);
        assert_eq!(
            ctx.storage().indexing_rollbacks(),
            vec![(0, genesis_commitment)]
        );
        assert_eq!(*ctx.rejected_blocks.lock().unwrap(), vec![block_commitment]);

        Ok(())
    }

    #[tokio::test]
    async fn process_fc_message_skips_indexing_rollback_for_non_high_watermark_block(
    ) -> anyhow::Result<()> {
        let (_, pk) = test_schnorr_keypair();
        let genesis = make_storage_block(0, OLBlockId::from(Buf32::zero()));
        let genesis_blkid = genesis.header().compute_blkid();
        let genesis_commitment = OLBlockCommitment::new(genesis.header().slot(), genesis_blkid);
        let genesis_epoch = EpochCommitment::new(0, genesis_commitment.slot(), genesis_blkid);
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch))
                .with_sequencer_predicate(schnorr_predicate(&pk)),
        );

        // An accepted canonical block holds the high-watermark at slot 1...
        let canonical = make_storage_block_in_epoch(1, 1, genesis_blkid, false);
        let canonical_commitment = OLBlockCommitment::new(
            canonical.header().slot(),
            canonical.header().compute_blkid(),
        );

        // ...and an unsigned fork block at the same slot arrives afterwards.
        let fork = make_storage_block(1, OLBlockId::from(Buf32::from([7u8; 32])));
        let fork_blkid = fork.header().compute_blkid();
        assert_ne!(fork_blkid, *canonical_commitment.blkid());

        ctx.storage()
            .put_executed_block(
                genesis,
                make_genesis_state().into_container(),
                BlockStatus::Valid,
            )
            .await;
        ctx.storage()
            .put_executed_block(
                canonical,
                make_genesis_state().into_container(),
                BlockStatus::Valid,
            )
            .await;
        ctx.storage().put_ol_block(fork).await;
        ctx.storage().set_block_high_watermark(canonical_commitment);
        ctx.storage().seed_canonical_genesis(genesis_blkid);

        let mut fcm_state = init_fcm_service_state(ctx.clone()).await?;

        process_fc_message(&ForkChoiceMessage::NewBlock(fork_blkid), &mut fcm_state).await?;

        assert_eq!(
            ctx.storage().get_block_status(fork_blkid).await?,
            Some(BlockStatus::Invalid)
        );
        // The fork block is not the high-watermark: the canonical chain's
        // indexing rows must stay untouched and the high-watermark kept.
        assert_eq!(ctx.storage().indexing_rollbacks(), vec![]);
        assert_eq!(
            ctx.storage().block_high_watermark(),
            Some(canonical_commitment)
        );
        assert_eq!(
            *ctx.rejected_blocks.lock().unwrap(),
            vec![OLBlockCommitment::new(1, fork_blkid)]
        );

        Ok(())
    }

    #[tokio::test]
    async fn process_fc_message_signals_rejected_non_high_watermark_terminal_block(
    ) -> anyhow::Result<()> {
        let (_, pk) = test_schnorr_keypair();
        let genesis = make_storage_block(0, OLBlockId::from(Buf32::zero()));
        let genesis_blkid = genesis.header().compute_blkid();
        let genesis_commitment = OLBlockCommitment::new(genesis.header().slot(), genesis_blkid);
        let genesis_epoch = EpochCommitment::new(0, genesis_commitment.slot(), genesis_blkid);
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch))
                .with_sequencer_predicate(schnorr_predicate(&pk)),
        );

        // An accepted canonical block holds the high-watermark at slot 1...
        let canonical = make_storage_block_in_epoch(1, 1, genesis_blkid, false);
        let canonical_commitment = OLBlockCommitment::new(
            canonical.header().slot(),
            canonical.header().compute_blkid(),
        );

        // ...and an unsigned *terminal* fork block at the same slot arrives.
        let fork = make_terminal_storage_block(1, OLBlockId::from(Buf32::from([7u8; 32])));
        let fork_blkid = fork.header().compute_blkid();

        ctx.storage()
            .put_executed_block(
                genesis,
                make_genesis_state().into_container(),
                BlockStatus::Valid,
            )
            .await;
        ctx.storage()
            .put_executed_block(
                canonical,
                make_genesis_state().into_container(),
                BlockStatus::Valid,
            )
            .await;
        ctx.storage().put_ol_block(fork).await;
        ctx.storage().set_block_high_watermark(canonical_commitment);
        ctx.storage().seed_canonical_genesis(genesis_blkid);

        let mut fcm_state = init_fcm_service_state(ctx.clone()).await?;

        process_fc_message(&ForkChoiceMessage::NewBlock(fork_blkid), &mut fcm_state).await?;

        assert_eq!(
            ctx.storage().get_block_status(fork_blkid).await?,
            Some(BlockStatus::Invalid)
        );
        // Signal rejection even when the block does not hold the high-watermark.
        assert_eq!(
            *ctx.rejected_blocks.lock().unwrap(),
            vec![OLBlockCommitment::new(1, fork_blkid)]
        );
        // The suffix-shaped cleanup stays gated: no indexing rollback and the
        // canonical high-watermark is kept.
        assert_eq!(ctx.storage().indexing_rollbacks(), vec![]);
        assert_eq!(
            ctx.storage().block_high_watermark(),
            Some(canonical_commitment)
        );

        Ok(())
    }

    #[test]
    fn accepts_unsigned_block_when_always_accept() {
        let predicate = PredicateKey::always_accept();
        let block = make_block(1, None);
        let blkid = block.header().compute_blkid();

        let result = check_ol_block_proposal_valid(&blkid, &block, &predicate);

        assert!(result.is_ok());
    }

    #[test]
    fn rejects_unsigned_block_when_checked() {
        let (_, pk) = test_schnorr_keypair();
        let predicate = schnorr_predicate(&pk);
        let block = make_block(1, None);
        let blkid = block.header().compute_blkid();

        let err = check_ol_block_proposal_valid(&blkid, &block, &predicate)
            .expect_err("missing signature should be rejected");

        assert!(matches!(err, Error::MissingBlockSignature(_)));
    }

    #[test]
    fn rejects_invalid_signature() {
        let (_, pk) = test_schnorr_keypair();
        let predicate = schnorr_predicate(&pk);
        let block = make_block(1, Some(Buf64::zero()));
        let blkid = block.header().compute_blkid();

        let err = check_ol_block_proposal_valid(&blkid, &block, &predicate)
            .expect_err("invalid signature should be rejected");

        assert!(matches!(err, Error::InvalidBlockSignature(_)));
    }

    #[test]
    fn accepts_garbage_signature_when_always_accept() {
        let predicate = PredicateKey::always_accept();
        let block = make_block(1, Some(Buf64::zero()));
        let blkid = block.header().compute_blkid();

        let result = check_ol_block_proposal_valid(&blkid, &block, &predicate);

        assert!(result.is_ok());
    }

    #[test]
    fn accepts_valid_signature() {
        let (sk, pk) = test_schnorr_keypair();
        let predicate = schnorr_predicate(&pk);
        let block = make_block(1, Some(Buf64::zero()));
        let signature = sign_block(&block, &sk);
        let block = make_block(1, Some(signature));
        let blkid = block.header().compute_blkid();

        let result = check_ol_block_proposal_valid(&blkid, &block, &predicate);

        assert!(result.is_ok());
    }

    #[test]
    fn rejects_genesis_block_proposal() {
        let (_, pk) = test_schnorr_keypair();
        let predicate = schnorr_predicate(&pk);
        let block = make_block(0, None);
        let blkid = block.header().compute_blkid();

        let err = check_ol_block_proposal_valid(&blkid, &block, &predicate)
            .expect_err("slot-0 proposals should be rejected");

        assert!(matches!(err, Error::UnexpectedGenesisBlock(_)));
    }

    fn sign_executed_block(block: &OLBlockV1, sk: &Buf32) -> OLBlockV1 {
        let signature = sign_block(block, sk);
        let signed_header = SignedOLBlockHeaderV1::new(block.header().clone(), signature);
        OLBlockV1::new(signed_header, block.body().clone())
    }

    fn keypair_from_seed(seed: u8) -> (Buf32, Buf32) {
        let sk = [seed; 32];
        let kp = Keypair::from_seckey_slice(SECP256K1, &sk).expect("test: valid secret key");
        let (xonly, _) = XOnlyPublicKey::from_keypair(&kp);
        (Buf32::from(sk), Buf32::from(xonly.serialize()))
    }

    #[tokio::test]
    async fn process_fc_message_tracks_rotated_sequencer_predicate() -> anyhow::Result<()> {
        let (old_sk, old_pk) = test_schnorr_keypair();
        let (new_sk, new_pk) = keypair_from_seed(0x22);
        assert_ne!(old_pk, new_pk);

        let chain = LinearChain::new();
        let genesis = chain.genesis.block.clone();
        let genesis_blkid = genesis.header().compute_blkid();
        let genesis_epoch = EpochCommitment::new(0, genesis.header().slot(), genesis_blkid);
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch))
                .with_sequencer_predicate(schnorr_predicate(&old_pk)),
        );
        ctx.storage()
            .put_executed_block(genesis, chain.genesis.state.clone(), BlockStatus::Valid)
            .await;
        ctx.storage().seed_canonical_genesis(genesis_blkid);

        let mut fcm_state = init_fcm_service_state(ctx.clone()).await?;

        // Before rotation: block signed with the initial key is accepted.
        let block1 = sign_executed_block(&chain.x1.block, &old_sk);
        let blkid1 = block1.header().compute_blkid();
        let commitment1 = OLBlockCommitment::new(block1.header().slot(), blkid1);
        ctx.storage().put_ol_block(block1).await;
        ctx.storage()
            .set_block_status(blkid1, BlockStatus::Unchecked)
            .await?;
        ctx.storage()
            .put_toplevel_ol_state(commitment1, chain.x1.state.clone())
            .await;
        ctx.storage().set_block_high_watermark(commitment1);

        process_fc_message(&ForkChoiceMessage::NewBlock(blkid1), &mut fcm_state).await?;
        assert_eq!(fcm_state.cur_best_block(), commitment1);
        assert_eq!(
            ctx.storage().get_block_status(blkid1).await?,
            Some(BlockStatus::Valid)
        );

        // Rotate the active sequencer predicate to the new key.
        ctx.set_sequencer_predicate(Some(schnorr_predicate(&new_pk)));

        // A proposal signed by the retired key must be rejected and clear its high-watermark.
        let mut stale_header = chain.x2.block.header().clone();
        stale_header.timestamp += 1;
        let stale_unsigned = OLBlockV1::new(
            SignedOLBlockHeaderV1::new(stale_header, Buf64::zero()),
            chain.x2.block.body().clone(),
        );
        let stale_block2 = sign_executed_block(&stale_unsigned, &old_sk);
        let stale_blkid2 = stale_block2.header().compute_blkid();
        let stale_commitment2 = OLBlockCommitment::new(stale_block2.header().slot(), stale_blkid2);
        ctx.storage().put_ol_block(stale_block2).await;
        ctx.storage()
            .set_block_status(stale_blkid2, BlockStatus::Unchecked)
            .await?;
        ctx.storage().set_block_high_watermark(stale_commitment2);

        process_fc_message(&ForkChoiceMessage::NewBlock(stale_blkid2), &mut fcm_state).await?;
        assert_eq!(
            ctx.storage().get_block_status(stale_blkid2).await?,
            Some(BlockStatus::Invalid)
        );
        assert_eq!(ctx.storage().block_high_watermark(), None);
        assert_eq!(fcm_state.cur_best_block(), commitment1);

        // Once the new predicate resolves, a proposal signed by the new key extends the chain.
        let valid_block2 = sign_executed_block(&chain.x2.block, &new_sk);
        let valid_blkid2 = valid_block2.header().compute_blkid();
        let valid_commitment2 = OLBlockCommitment::new(valid_block2.header().slot(), valid_blkid2);
        ctx.storage().put_ol_block(valid_block2).await;
        ctx.storage()
            .set_block_status(valid_blkid2, BlockStatus::Unchecked)
            .await?;
        ctx.storage()
            .put_toplevel_ol_state(valid_commitment2, chain.x2.state.clone())
            .await;
        ctx.storage().set_block_high_watermark(valid_commitment2);

        process_fc_message(&ForkChoiceMessage::NewBlock(valid_blkid2), &mut fcm_state).await?;
        assert_eq!(
            ctx.storage().get_block_status(valid_blkid2).await?,
            Some(BlockStatus::Valid)
        );
        assert_eq!(fcm_state.cur_best_block(), valid_commitment2);

        Ok(())
    }

    #[tokio::test]
    async fn process_fc_message_keeps_block_retryable_on_sequencer_predicate_lookup_failure(
    ) -> anyhow::Result<()> {
        let (new_sk, new_pk) = keypair_from_seed(0x22);

        let chain = LinearChain::new();
        let genesis = chain.genesis.block.clone();
        let genesis_blkid = genesis.header().compute_blkid();
        let genesis_commitment = OLBlockCommitment::new(genesis.header().slot(), genesis_blkid);
        let genesis_epoch = EpochCommitment::new(0, genesis.header().slot(), genesis_blkid);
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch)),
        );
        ctx.set_sequencer_predicate(None);
        ctx.storage()
            .put_executed_block(genesis, chain.genesis.state.clone(), BlockStatus::Valid)
            .await;
        ctx.storage().seed_canonical_genesis(genesis_blkid);

        let block1 = sign_executed_block(&chain.x1.block, &new_sk);
        let blkid1 = block1.header().compute_blkid();
        let commitment1 = OLBlockCommitment::new(block1.header().slot(), blkid1);
        ctx.storage().put_ol_block(block1).await;
        ctx.storage()
            .set_block_status(blkid1, BlockStatus::Unchecked)
            .await?;
        ctx.storage()
            .put_toplevel_ol_state(commitment1, chain.x1.state.clone())
            .await;
        ctx.storage().set_block_high_watermark(commitment1);

        let mut fcm_state = init_fcm_service_state(ctx.clone()).await?;

        // A transient canonical ASM lookup failure must fail closed without crashing
        // FCM, marking the block invalid, or clearing its high-watermark.
        process_fc_message(&ForkChoiceMessage::NewBlock(blkid1), &mut fcm_state).await?;
        assert_eq!(
            ctx.storage().get_block_status(blkid1).await?,
            Some(BlockStatus::Unchecked)
        );
        assert_eq!(ctx.storage().block_high_watermark(), Some(commitment1));
        assert!(ctx.storage().indexing_rollbacks().is_empty());
        assert!(ctx.rejected_blocks.lock().unwrap().is_empty());
        assert!(ctx.executed_blocks().is_empty());
        assert_eq!(fcm_state.cur_best_block(), genesis_commitment);

        // Once the predicate lookup recovers, the same unchecked block can be retried
        // (including across startup replay) and accepted.
        ctx.set_sequencer_predicate(Some(schnorr_predicate(&new_pk)));
        let mut replayed_fcm_state = init_fcm_service_state(ctx.clone()).await?;
        <FcmService<StubFcmContext> as AsyncService>::on_launch(&mut replayed_fcm_state).await?;

        assert_eq!(
            ctx.storage().get_block_status(blkid1).await?,
            Some(BlockStatus::Valid)
        );
        assert_eq!(ctx.executed_blocks(), vec![commitment1]);
        assert_eq!(replayed_fcm_state.cur_best_block(), commitment1);

        Ok(())
    }

    #[tokio::test]
    async fn startup_replay_after_sequencer_key_rotation_keeps_valid_and_rejects_unchecked_old_key(
    ) -> anyhow::Result<()> {
        let (old_sk, old_pk) = test_schnorr_keypair();
        let (new_sk, new_pk) = keypair_from_seed(0x22);
        assert_ne!(old_pk, new_pk);

        let chain = LinearChain::new();
        let genesis = chain.genesis.block.clone();
        let genesis_blkid = genesis.header().compute_blkid();
        let genesis_epoch = EpochCommitment::new(0, genesis.header().slot(), genesis_blkid);
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch))
                .with_sequencer_predicate(schnorr_predicate(&old_pk)),
        );
        ctx.storage()
            .put_executed_block(genesis, chain.genesis.state.clone(), BlockStatus::Valid)
            .await;
        ctx.storage().seed_canonical_genesis(genesis_blkid);

        // Block 1 was signed by the initial key and already accepted before rotation.
        let block1 = sign_executed_block(&chain.x1.block, &old_sk);
        let blkid1 = block1.header().compute_blkid();
        let commitment1 = OLBlockCommitment::new(block1.header().slot(), blkid1);
        ctx.storage()
            .put_executed_block(block1, chain.x1.state.clone(), BlockStatus::Valid)
            .await;

        // Block 2 was signed by the initial key and persisted as Unchecked at the
        // high-watermark before a restart, while ASM rotated to the new key.
        let mut pre_rotation_header2 = chain.x2.block.header().clone();
        pre_rotation_header2.timestamp += 1;
        let pre_rotation_unsigned2 = OLBlockV1::new(
            SignedOLBlockHeaderV1::new(pre_rotation_header2, Buf64::zero()),
            chain.x2.block.body().clone(),
        );
        let pre_rotation_block2 = sign_executed_block(&pre_rotation_unsigned2, &old_sk);
        let pre_rotation_blkid2 = pre_rotation_block2.header().compute_blkid();
        let pre_rotation_commitment2 =
            OLBlockCommitment::new(pre_rotation_block2.header().slot(), pre_rotation_blkid2);
        ctx.storage().put_ol_block(pre_rotation_block2).await;
        ctx.storage()
            .set_block_status(pre_rotation_blkid2, BlockStatus::Unchecked)
            .await?;
        ctx.storage()
            .set_block_high_watermark(pre_rotation_commitment2);

        // Canonical ASM rotates to the new key before FCM startup replay runs.
        ctx.set_sequencer_predicate(Some(schnorr_predicate(&new_pk)));

        let mut fcm_state = init_fcm_service_state(ctx.clone()).await?;
        <FcmService<StubFcmContext> as AsyncService>::on_launch(&mut fcm_state).await?;

        // Already-valid pre-rotation block 1 stays valid and canonical; the unexecuted
        // block 2 signed with the retired key is rejected and clears its high-watermark.
        assert_eq!(
            ctx.storage().get_block_status(blkid1).await?,
            Some(BlockStatus::Valid)
        );
        assert_eq!(
            ctx.storage().get_block_status(pre_rotation_blkid2).await?,
            Some(BlockStatus::Invalid)
        );
        assert_eq!(ctx.storage().block_high_watermark(), None);
        assert_eq!(
            *ctx.rejected_blocks.lock().unwrap(),
            vec![pre_rotation_commitment2]
        );
        assert_eq!(fcm_state.cur_best_block(), commitment1);

        // With the high-watermark cleared, a replacement block 2 signed by the rotated
        // key is accepted and advances the tip.
        let replacement_block2 = sign_executed_block(&chain.x2.block, &new_sk);
        let replacement_blkid2 = replacement_block2.header().compute_blkid();
        let replacement_commitment2 =
            OLBlockCommitment::new(replacement_block2.header().slot(), replacement_blkid2);
        ctx.storage().put_ol_block(replacement_block2).await;
        ctx.storage()
            .set_block_status(replacement_blkid2, BlockStatus::Unchecked)
            .await?;
        ctx.storage()
            .put_toplevel_ol_state(replacement_commitment2, chain.x2.state.clone())
            .await;
        ctx.storage()
            .set_block_high_watermark(replacement_commitment2);

        process_fc_message(
            &ForkChoiceMessage::NewBlock(replacement_blkid2),
            &mut fcm_state,
        )
        .await?;
        assert_eq!(
            ctx.storage().get_block_status(replacement_blkid2).await?,
            Some(BlockStatus::Valid)
        );
        assert_eq!(fcm_state.cur_best_block(), replacement_commitment2);

        Ok(())
    }

    #[tokio::test]
    async fn fcm_service_automatically_retries_deferred_block_on_timer() -> anyhow::Result<()> {
        let (new_sk, new_pk) = keypair_from_seed(0x22);

        let chain = LinearChain::new();
        let genesis = chain.genesis.block.clone();
        let genesis_blkid = genesis.header().compute_blkid();
        let genesis_epoch = EpochCommitment::new(0, genesis.header().slot(), genesis_blkid);
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch)),
        );
        ctx.set_sequencer_predicate(None);
        ctx.storage()
            .put_executed_block(genesis, chain.genesis.state.clone(), BlockStatus::Valid)
            .await;
        ctx.storage().seed_canonical_genesis(genesis_blkid);

        let block1 = sign_executed_block(&chain.x1.block, &new_sk);
        let blkid1 = block1.header().compute_blkid();
        let commitment1 = OLBlockCommitment::new(block1.header().slot(), blkid1);
        ctx.storage().put_ol_block(block1).await;
        ctx.storage()
            .set_block_status(blkid1, BlockStatus::Unchecked)
            .await?;
        ctx.storage()
            .put_toplevel_ol_state(commitment1, chain.x1.state.clone())
            .await;
        ctx.storage().set_block_high_watermark(commitment1);

        let task_manager = TaskManager::new(Handle::current());
        let executor = Arc::new(task_manager.create_executor());
        let (checkpoint_state_tx, checkpoint_state_rx) = watch::channel(CheckpointState::default());
        let fcm_handle = start_fcm_service_with_retry_interval(
            ctx.clone(),
            checkpoint_state_rx,
            executor,
            Duration::from_millis(20),
        )
        .await?;

        // Submit the block once while canonical ASM predicate lookup is failing.
        assert!(
            fcm_handle
                .submit_chain_tip_msg_async(ForkChoiceMessage::NewBlock(blkid1))
                .await
        );

        // Wait for both the initial attempt and at least one automatic timer retry
        // to observe the lookup failure.
        ctx.wait_for_predicate_lookups(2).await?;
        assert_eq!(
            ctx.storage().get_block_status(blkid1).await?,
            Some(BlockStatus::Unchecked)
        );
        assert_eq!(ctx.storage().block_high_watermark(), Some(commitment1));
        assert!(ctx.storage().indexing_rollbacks().is_empty());
        assert!(ctx.rejected_blocks.lock().unwrap().is_empty());
        assert!(ctx.executed_blocks().is_empty());
        assert!(ctx.published_statuses().is_empty());

        // Once the lookup recovers, FCM automatically retries and accepts the block
        // without restarting or receiving another NewBlock notification.
        ctx.set_sequencer_predicate(Some(schnorr_predicate(&new_pk)));
        ctx.wait_for_published_statuses(1).await?;

        assert_eq!(
            ctx.storage().get_block_status(blkid1).await?,
            Some(BlockStatus::Valid)
        );
        assert_eq!(ctx.executed_blocks(), vec![commitment1]);
        assert_eq!(
            ctx.published_statuses().last().map(|s| s.tip()),
            Some(commitment1)
        );

        drop(fcm_handle);
        drop(checkpoint_state_tx);
        Ok(())
    }

    #[tokio::test]
    async fn fcm_service_retries_deferred_blocks_on_csm_update_and_preserves_invalid_rejection(
    ) -> anyhow::Result<()> {
        let (old_sk, old_pk) = test_schnorr_keypair();
        let (new_sk, new_pk) = keypair_from_seed(0x22);
        assert_ne!(old_pk, new_pk);

        let chain = LinearChain::new();
        let genesis = chain.genesis.block.clone();
        let genesis_blkid = genesis.header().compute_blkid();
        let genesis_epoch = EpochCommitment::new(0, genesis.header().slot(), genesis_blkid);
        let ctx = Arc::new(
            StubFcmContext::new()
                .await
                .with_last_finalized_epoch(Some(genesis_epoch))
                .with_last_confirmed_epoch(Some(genesis_epoch)),
        );
        ctx.set_sequencer_predicate(None);
        ctx.storage()
            .put_executed_block(genesis, chain.genesis.state.clone(), BlockStatus::Valid)
            .await;
        ctx.storage().seed_canonical_genesis(genesis_blkid);

        let task_manager = TaskManager::new(Handle::current());
        let executor = Arc::new(task_manager.create_executor());
        let (checkpoint_state_tx, checkpoint_state_rx) = watch::channel(CheckpointState::default());
        let fcm_handle = start_fcm_service_with_retry_interval(
            ctx.clone(),
            checkpoint_state_rx,
            executor,
            Duration::from_secs(60),
        )
        .await?;

        // Defer a block signed by the retired key while lookup fails.
        let mut stale_header = chain.x1.block.header().clone();
        stale_header.timestamp += 1;
        let stale_unsigned = OLBlockV1::new(
            SignedOLBlockHeaderV1::new(stale_header, Buf64::zero()),
            chain.x1.block.body().clone(),
        );
        let stale_block1 = sign_executed_block(&stale_unsigned, &old_sk);
        let stale_blkid1 = stale_block1.header().compute_blkid();
        let stale_commitment1 = OLBlockCommitment::new(stale_block1.header().slot(), stale_blkid1);
        ctx.storage().put_ol_block(stale_block1).await;
        ctx.storage()
            .set_block_status(stale_blkid1, BlockStatus::Unchecked)
            .await?;
        ctx.storage().set_block_high_watermark(stale_commitment1);

        assert!(
            fcm_handle
                .submit_chain_tip_msg_async(ForkChoiceMessage::NewBlock(stale_blkid1))
                .await
        );
        ctx.wait_for_predicate_lookups(1).await?;
        assert_eq!(
            ctx.storage().get_block_status(stale_blkid1).await?,
            Some(BlockStatus::Unchecked)
        );
        assert_eq!(
            ctx.storage().block_high_watermark(),
            Some(stale_commitment1)
        );

        // Recovering lookup with the rotated key and emitting a CSM update retries
        // immediately (without waiting for the 60s timer) and marks the retired-key
        // block Invalid.
        ctx.set_sequencer_predicate(Some(schnorr_predicate(&new_pk)));
        checkpoint_state_tx.send_modify(|_| {});
        ctx.wait_for_rejected_blocks(1).await?;

        assert_eq!(
            ctx.storage().get_block_status(stale_blkid1).await?,
            Some(BlockStatus::Invalid)
        );
        assert_eq!(ctx.storage().block_high_watermark(), None);
        assert_eq!(
            *ctx.rejected_blocks.lock().unwrap(),
            vec![stale_commitment1]
        );

        // Defer a valid block signed by the rotated key, then recover on a CSM update.
        ctx.set_sequencer_predicate(None);
        let valid_block1 = sign_executed_block(&chain.x1.block, &new_sk);
        let valid_blkid1 = valid_block1.header().compute_blkid();
        let valid_commitment1 = OLBlockCommitment::new(valid_block1.header().slot(), valid_blkid1);
        ctx.storage().put_ol_block(valid_block1).await;
        ctx.storage()
            .set_block_status(valid_blkid1, BlockStatus::Unchecked)
            .await?;
        ctx.storage()
            .put_toplevel_ol_state(valid_commitment1, chain.x1.state.clone())
            .await;
        ctx.storage().set_block_high_watermark(valid_commitment1);

        assert!(
            fcm_handle
                .submit_chain_tip_msg_async(ForkChoiceMessage::NewBlock(valid_blkid1))
                .await
        );
        ctx.wait_for_predicate_lookups(3).await?;
        assert_eq!(
            ctx.storage().get_block_status(valid_blkid1).await?,
            Some(BlockStatus::Unchecked)
        );

        ctx.set_sequencer_predicate(Some(schnorr_predicate(&new_pk)));
        checkpoint_state_tx.send_modify(|_| {});
        ctx.wait_for_published_statuses(1).await?;

        assert_eq!(
            ctx.storage().get_block_status(valid_blkid1).await?,
            Some(BlockStatus::Valid)
        );
        assert_eq!(
            ctx.published_statuses().last().map(|s| s.tip()),
            Some(valid_commitment1)
        );

        drop(fcm_handle);
        drop(checkpoint_state_tx);
        Ok(())
    }
}
