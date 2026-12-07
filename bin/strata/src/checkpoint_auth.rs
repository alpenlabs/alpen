//! Runtime sequencer authentication state derived from canonical ASM state.
//!
//! Checkpoint envelope authentication and OL block proposal verification both
//! resolve the active sequencer key from the same canonical ASM anchor snapshot,
//! defining a single activation boundary across sequencer key rotations.

#[cfg(feature = "sequencer")]
use std::error::Error;
use std::{fmt, sync::Arc};

#[cfg(feature = "sequencer")]
use async_trait::async_trait;
use bitcoin::secp256k1::{Error as Secp256k1Error, XOnlyPublicKey};
use strata_asm_common::{AnchorState, AsmError, SectionStateExt, Subprotocol};
use strata_asm_proto_checkpoint::CheckpointSubprotocol;
#[cfg(feature = "sequencer")]
use strata_btcio::writer::{EnvelopeSigningMode, EnvelopeSigningModeProvider};
use strata_db_types::errors::DbError;
use strata_identifiers::L1BlockCommitment;
#[cfg(feature = "sequencer")]
use strata_ol_block_assembly::SequencerPredicateProvider;
use strata_predicate::{PredicateKey, PredicateTypeId};
use strata_storage::NodeStorage;

/// Errors produced while resolving sequencer authentication from canonical ASM state.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CheckpointAuthError {
    /// The canonical ASM state could not be loaded from storage.
    #[error("failed to fetch canonical ASM state")]
    FetchCanonicalAsmState(#[source] DbError),

    /// No canonical ASM state exists yet.
    #[error("canonical ASM state is not available")]
    MissingCanonicalAsmState,

    /// The checkpoint subprotocol section is missing from ASM state.
    #[error("canonical ASM state is missing checkpoint subprotocol state")]
    MissingCheckpointState,

    /// The checkpoint subprotocol section could not be decoded.
    #[error("failed to decode checkpoint subprotocol state")]
    DecodeCheckpointState(#[source] AsmError),

    /// The checkpoint sequencer key is not a valid BIP340 x-only public key.
    #[error("invalid checkpoint sequencer x-only pubkey")]
    InvalidSchnorrPubkey(#[source] Secp256k1Error),
}

/// Resolves the active sequencer key from canonical ASM anchor state.
///
/// Shared by checkpoint envelope signing, reveal-signature RPC verification,
/// OL block assembly, and fork choice so every signature duty switches at the
/// same canonical ASM enactment boundary.
#[derive(Clone)]
pub(crate) struct CheckpointSequencerKeyProvider {
    storage: Arc<NodeStorage>,
    genesis_l1_block: L1BlockCommitment,
}

impl fmt::Debug for CheckpointSequencerKeyProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CheckpointSequencerKeyProvider")
            .field("genesis_l1_block", &self.genesis_l1_block)
            .finish_non_exhaustive()
    }
}

impl CheckpointSequencerKeyProvider {
    pub(crate) fn new(storage: Arc<NodeStorage>, genesis_l1_block: L1BlockCommitment) -> Self {
        Self {
            storage,
            genesis_l1_block,
        }
    }

    #[cfg(feature = "sequencer")]
    fn resolve_canonical_anchor_blocking(&self) -> Result<AnchorState, CheckpointAuthError> {
        if let Some((_, anchor)) = self
            .storage
            .fetch_canonical_asm_anchor_state_blocking()
            .map_err(CheckpointAuthError::FetchCanonicalAsmState)?
        {
            return Ok(anchor);
        }

        // Before the L1 reader populates its canonical index, accept only the
        // persisted configured genesis anchor with no later anchor.
        let latest = self
            .storage
            .asm()
            .fetch_most_recent_anchor_state_blocking()
            .map_err(CheckpointAuthError::FetchCanonicalAsmState)?;
        if let Some((block, anchor)) = latest
            && block == self.genesis_l1_block
            && self
                .storage
                .l1()
                .get_canonical_chain_tip()
                .map_err(CheckpointAuthError::FetchCanonicalAsmState)?
                .is_none()
        {
            return Ok(anchor);
        }

        self.storage
            .fetch_canonical_asm_anchor_state_blocking()
            .map_err(CheckpointAuthError::FetchCanonicalAsmState)?
            .map(|(_, anchor)| anchor)
            .ok_or(CheckpointAuthError::MissingCanonicalAsmState)
    }

    async fn resolve_canonical_anchor_async(&self) -> Result<AnchorState, CheckpointAuthError> {
        if let Some((_, anchor)) = self
            .storage
            .fetch_canonical_asm_anchor_state_async()
            .await
            .map_err(CheckpointAuthError::FetchCanonicalAsmState)?
        {
            return Ok(anchor);
        }

        // Before the L1 reader populates its canonical index, accept only the
        // persisted configured genesis anchor with no later anchor.
        let latest = self
            .storage
            .asm()
            .fetch_most_recent_anchor_state_async()
            .await
            .map_err(CheckpointAuthError::FetchCanonicalAsmState)?;
        if let Some((block, anchor)) = latest
            && block == self.genesis_l1_block
            && self
                .storage
                .l1()
                .get_canonical_chain_tip_async()
                .await
                .map_err(CheckpointAuthError::FetchCanonicalAsmState)?
                .is_none()
        {
            return Ok(anchor);
        }

        self.storage
            .fetch_canonical_asm_anchor_state_async()
            .await
            .map_err(CheckpointAuthError::FetchCanonicalAsmState)?
            .map(|(_, anchor)| anchor)
            .ok_or(CheckpointAuthError::MissingCanonicalAsmState)
    }

    #[cfg(feature = "sequencer")]
    fn resolve_sequencer_key_blocking(&self) -> Result<XOnlyPublicKey, CheckpointAuthError> {
        let anchor = self.resolve_canonical_anchor_blocking()?;
        extract_sequencer_key(&anchor)
    }

    async fn resolve_sequencer_key_async(&self) -> Result<XOnlyPublicKey, CheckpointAuthError> {
        let anchor = self.resolve_canonical_anchor_async().await?;
        extract_sequencer_key(&anchor)
    }

    pub(crate) async fn resolve_sequencer_predicate_async(
        &self,
    ) -> Result<PredicateKey, CheckpointAuthError> {
        let pubkey = self.resolve_sequencer_key_async().await?;
        // TODO(STR-4467): Pass sequencer_key directly through block assembly and FCM.
        Ok(
            PredicateKey::try_new(PredicateTypeId::Bip340Schnorr, pubkey.serialize().to_vec())
                .expect("32-byte x-only pubkey fits Bip340Schnorr predicate"),
        )
    }
}

fn extract_sequencer_key(anchor: &AnchorState) -> Result<XOnlyPublicKey, CheckpointAuthError> {
    let checkpoint_section = anchor
        .find_section(<CheckpointSubprotocol as Subprotocol>::ID)
        .ok_or(CheckpointAuthError::MissingCheckpointState)?;

    let checkpoint_state = checkpoint_section
        .try_to_state::<CheckpointSubprotocol>()
        .map_err(CheckpointAuthError::DecodeCheckpointState)?;

    XOnlyPublicKey::from_slice(checkpoint_state.sequencer_key().as_ref())
        .map_err(CheckpointAuthError::InvalidSchnorrPubkey)
}

#[cfg(feature = "sequencer")]
impl EnvelopeSigningModeProvider for CheckpointSequencerKeyProvider {
    fn signing_mode(&self) -> anyhow::Result<EnvelopeSigningMode> {
        let pubkey = self.resolve_sequencer_key_blocking()?;
        Ok(EnvelopeSigningMode::External { pubkey })
    }
}

#[cfg(feature = "sequencer")]
#[async_trait]
impl SequencerPredicateProvider for CheckpointSequencerKeyProvider {
    async fn sequencer_predicate(&self) -> Result<PredicateKey, Box<dyn Error + Send + Sync>> {
        self.resolve_sequencer_predicate_async()
            .await
            .map_err(|err| Box::new(err) as Box<dyn Error + Send + Sync>)
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::secp256k1::{Keypair, SECP256K1, XOnlyPublicKey};
    use strata_asm_checkpoint_types::CheckpointInitConfig;
    use strata_asm_common::SectionState;
    use strata_asm_proto_checkpoint::CheckpointState;
    use strata_db_store_sled::test_utils::get_test_sled_backend;
    use strata_db_tests::asm_tests::make_test_asm_state;
    use strata_db_types::asm::AsmExecOutput;
    use strata_identifiers::{Buf32, L1BlockId, OLBlockId};
    use strata_storage::{create_node_storage, test_runtime_handle};

    use super::*;

    fn test_storage() -> Arc<NodeStorage> {
        Arc::new(create_node_storage(get_test_sled_backend(), test_runtime_handle()).unwrap())
    }

    fn pubkey_from_seed(seed: u8) -> XOnlyPublicKey {
        let kp = Keypair::from_seckey_slice(SECP256K1, &[seed; 32]).unwrap();
        XOnlyPublicKey::from_keypair(&kp).0
    }

    fn l1_block(height: u32, id_byte: u8) -> L1BlockCommitment {
        L1BlockCommitment::new(height, L1BlockId::from(Buf32::from([id_byte; 32])))
    }

    fn anchor_with_sequencer_key(pubkey: XOnlyPublicKey) -> AnchorState {
        let checkpoint = CheckpointState::init(CheckpointInitConfig {
            sequencer_key: Buf32::from(pubkey.serialize()),
            checkpoint_predicate: PredicateKey::always_accept(),
            genesis_l1_height: 1,
            genesis_ol_blkid: OLBlockId::from(Buf32::from([1; 32])),
        });
        let mut anchor = make_test_asm_state().state().clone();
        anchor.sections =
            vec![SectionState::from_state::<CheckpointSubprotocol>(&checkpoint).unwrap()]
                .try_into()
                .unwrap();
        anchor
    }

    fn expected_predicate(pubkey: XOnlyPublicKey) -> PredicateKey {
        PredicateKey::try_new(PredicateTypeId::Bip340Schnorr, pubkey.serialize().to_vec()).unwrap()
    }

    async fn assert_both_duties_resolve(
        provider: &CheckpointSequencerKeyProvider,
        expected: XOnlyPublicKey,
    ) {
        assert_eq!(
            provider.resolve_sequencer_predicate_async().await.unwrap(),
            expected_predicate(expected),
            "OL proposal predicate must match canonical ASM sequencer key"
        );
        #[cfg(feature = "sequencer")]
        {
            assert_eq!(
                provider.signing_mode().unwrap(),
                EnvelopeSigningMode::External { pubkey: expected },
                "checkpoint envelope signing mode must match canonical ASM sequencer key"
            );
            assert_eq!(
                provider.sequencer_predicate().await.unwrap(),
                expected_predicate(expected),
                "block assembly predicate provider must match canonical ASM sequencer key"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resolves_genesis_anchor_before_l1_index_and_rejects_conflicting_states() {
        let storage = test_storage();
        let key1 = pubkey_from_seed(0x11);
        let genesis = l1_block(1, 1);
        let provider = CheckpointSequencerKeyProvider::new(storage.clone(), genesis);

        // No anchor persisted yet -> fail closed.
        assert!(matches!(
            provider.resolve_sequencer_predicate_async().await,
            Err(CheckpointAuthError::MissingCanonicalAsmState)
        ));

        // Persisted genesis anchor without L1 canonical index -> resolves to genesis key.
        storage
            .asm()
            .put_anchor_state_blocking(genesis, anchor_with_sequencer_key(key1))
            .unwrap();
        assert_both_duties_resolve(&provider, key1).await;

        // A later unindexed anchor must not silently fall back to genesis.
        let later = l1_block(2, 2);
        storage
            .asm()
            .put_anchor_state_blocking(later, anchor_with_sequencer_key(pubkey_from_seed(0x22)))
            .unwrap();
        assert!(matches!(
            provider.resolve_sequencer_predicate_async().await,
            Err(CheckpointAuthError::MissingCanonicalAsmState)
        ));

        // A conflicting canonical L1 index entry at genesis height also fails closed.
        let conflicting = l1_block(1, 9);
        storage
            .l1()
            .extend_canonical_chain_async(conflicting.blkid(), conflicting.height())
            .await
            .unwrap();
        assert!(matches!(
            provider.resolve_sequencer_predicate_async().await,
            Err(CheckpointAuthError::MissingCanonicalAsmState)
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rotates_and_reverts_both_duties_at_canonical_asm_boundary() {
        let storage = test_storage();
        let key1 = pubkey_from_seed(0x11);
        let key2 = pubkey_from_seed(0x22);
        let key_orphan = pubkey_from_seed(0x33);
        let genesis = l1_block(1, 1);
        let provider = CheckpointSequencerKeyProvider::new(storage.clone(), genesis);

        // Canonical genesis anchor without logs resolves for both duties.
        storage
            .l1()
            .extend_canonical_chain_async(genesis.blkid(), genesis.height())
            .await
            .unwrap();
        storage
            .asm()
            .put_anchor_state_blocking(genesis, anchor_with_sequencer_key(key1))
            .unwrap();
        assert_both_duties_resolve(&provider, key1).await;

        // An orphaned higher-height or same-height sibling ASM state carrying a
        // different key must not affect either duty.
        for orphan in [l1_block(2, 99), l1_block(1, 200)] {
            storage
                .asm()
                .put_state_blocking(
                    orphan,
                    AsmExecOutput::new(anchor_with_sequencer_key(key_orphan), Vec::new()),
                )
                .unwrap();
            assert_both_duties_resolve(&provider, key1).await;
        }

        // Canonical enactment block rotates both checkpoint and OL duties together.
        let enacted = l1_block(2, 2);
        storage
            .l1()
            .extend_canonical_chain_async(enacted.blkid(), enacted.height())
            .await
            .unwrap();
        storage
            .asm()
            .put_state_blocking(
                enacted,
                AsmExecOutput::new(anchor_with_sequencer_key(key2), Vec::new()),
            )
            .unwrap();
        assert_both_duties_resolve(&provider, key2).await;

        // Rolling back the canonical L1 chain past the enactment reverts both duties together.
        storage.l1().revert_canonical_chain_async(1).await.unwrap();
        assert_both_duties_resolve(&provider, key1).await;
    }
}
