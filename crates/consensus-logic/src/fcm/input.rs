use std::{future::pending, time::Duration};

use strata_csm_types::CheckpointState;
use strata_service::{AsyncServiceInput, ServiceInput};
use tokio::{
    sync::{mpsc, watch},
    time::{sleep_until, Instant},
};
use tracing::trace;

use crate::message::ForkChoiceMessage;

/// Interval between automatic retry attempts for blocks deferred by transient
/// sequencer-predicate lookup failures.
pub(crate) const DEFAULT_DEFERRED_BLOCK_RETRY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Debug)]
pub enum FcmEvent {
    NewFcmMsg(ForkChoiceMessage),
    NewStateUpdate,
    RetryDeferredBlocks,
    Abort,
}

#[derive(Debug)]
pub struct FcmInput {
    fcm_rx: mpsc::Receiver<ForkChoiceMessage>,
    // TODO(STR-3673): Rename CheckpointState to sth like ClientStateAtL1
    checkpoint_state_rx: watch::Receiver<CheckpointState>,
    has_deferred_rx: Option<watch::Receiver<bool>>,
    retry_interval: Duration,
    next_retry: Option<Instant>,
}

impl FcmInput {
    pub fn new(
        fcm_rx: mpsc::Receiver<ForkChoiceMessage>,
        checkpoint_state_rx: watch::Receiver<CheckpointState>,
    ) -> Self {
        Self {
            fcm_rx,
            checkpoint_state_rx,
            has_deferred_rx: None,
            retry_interval: DEFAULT_DEFERRED_BLOCK_RETRY_INTERVAL,
            next_retry: None,
        }
    }

    pub(crate) fn with_deferred_retry(
        mut self,
        has_deferred_rx: watch::Receiver<bool>,
        retry_interval: Duration,
    ) -> Self {
        self.has_deferred_rx = Some(has_deferred_rx);
        self.retry_interval = retry_interval;
        self
    }
}

impl ServiceInput for FcmInput {
    type Msg = FcmEvent;
}

impl AsyncServiceInput for FcmInput {
    async fn recv_next(&mut self) -> anyhow::Result<Option<Self::Msg>> {
        loop {
            let has_deferred = self
                .has_deferred_rx
                .as_mut()
                .is_some_and(|rx| *rx.borrow_and_update());

            if has_deferred {
                let deadline = *self
                    .next_retry
                    .get_or_insert_with(|| Instant::now() + self.retry_interval);

                let msg = tokio::select! {
                    m = self.fcm_rx.recv() => {
                        m.map(FcmEvent::NewFcmMsg).unwrap_or_else(|| {
                            trace!("input channel closed");
                            FcmEvent::Abort
                        })
                    }
                    c = wait_for_client_change(&mut self.checkpoint_state_rx) => {
                        self.next_retry = None;
                        c.map(|_| FcmEvent::NewStateUpdate).unwrap_or_else(|_| {
                            trace!("ClientState update channel closed");
                            FcmEvent::Abort
                        })
                    }
                    _ = sleep_until(deadline) => {
                        self.next_retry = None;
                        FcmEvent::RetryDeferredBlocks
                    }
                };
                return Ok(Some(msg));
            }

            self.next_retry = None;
            let msg = tokio::select! {
                m = self.fcm_rx.recv() => {
                    m.map(FcmEvent::NewFcmMsg).unwrap_or_else(|| {
                        trace!("input channel closed");
                        FcmEvent::Abort
                    })
                }
                c = wait_for_client_change(&mut self.checkpoint_state_rx) => {
                    c.map(|_| FcmEvent::NewStateUpdate).unwrap_or_else(|_| {
                        trace!("ClientState update channel closed");
                        FcmEvent::Abort
                    })
                }
                changed = wait_for_deferred_change(&mut self.has_deferred_rx) => {
                    if !changed {
                        self.has_deferred_rx = None;
                    }
                    continue;
                }
            };
            return Ok(Some(msg));
        }
    }
}

/// Waits until there's a new client state update.
async fn wait_for_client_change(
    cl_rx: &mut watch::Receiver<CheckpointState>,
) -> Result<(), watch::error::RecvError> {
    cl_rx.changed().await?;
    cl_rx.borrow_and_update();
    Ok(())
}

async fn wait_for_deferred_change(rx: &mut Option<watch::Receiver<bool>>) -> bool {
    match rx {
        Some(rx) => rx.changed().await.is_ok(),
        None => pending().await,
    }
}
