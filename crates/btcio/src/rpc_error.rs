use std::fmt;

use anyhow::Error as AnyhowError;
use bitcoind_async_client::error::ClientError;
use strata_config::redact_bitcoin_rpc_response;

use crate::{
    broadcaster::BroadcasterError,
    writer::{builder::EnvelopeError, FeeRateError},
};

/// Returns `true` when a Bitcoin RPC error may be resolved by retrying later.
pub(crate) fn is_retryable_client_error(err: &ClientError) -> bool {
    err.is_retriable() || is_bitcoind_warmup_error(err)
}

fn is_bitcoin_rpc_timeout(err: &FeeRateError) -> bool {
    match err {
        FeeRateError::BitcoinRpcTimeout { .. } => true,
        FeeRateError::Fallback { bitcoin_rpc, .. } => is_bitcoin_rpc_timeout(bitcoin_rpc),
        _ => false,
    }
}

/// Returns `true` when a fee rate resolution failure may be resolved by retrying later.
///
/// A fallback failure is classified by its Bitcoin RPC leg, since that is the source of last
/// resort: an explorer outage alone does not make the lookup retryable.
pub(crate) fn is_retryable_fee_rate_error(err: &FeeRateError) -> bool {
    match err {
        FeeRateError::BitcoinRpcTimeout { .. } => true,
        FeeRateError::BitcoinRpc { source, .. } => is_retryable_client_error(source),
        FeeRateError::Fallback { bitcoin_rpc, .. } => is_retryable_fee_rate_error(bitcoin_rpc),
        FeeRateError::InvalidExplorerResponse { source, .. } => {
            source.is_connect() || source.is_timeout()
        }
        FeeRateError::ExplorerTimeout { .. }
        | FeeRateError::InvalidExplorerConfiguration { .. }
        | FeeRateError::ExplorerResponseTooLarge { .. }
        | FeeRateError::InvalidExplorerJson { .. }
        | FeeRateError::InvalidExplorerFeeRate(_)
        | FeeRateError::SmartFeeUnavailable { .. } => false,
    }
}

/// Returns `true` when bitcoind is reachable but still in RPC warmup.
pub fn is_bitcoind_warmup_error(err: &ClientError) -> bool {
    matches!(err, ClientError::Server(-28, _))
}

/// Returns `true` when bitcoind reports a missing block height.
pub fn is_block_height_out_of_range_error(err: &ClientError) -> bool {
    match err {
        ClientError::Server(-8, msg) => {
            let msg = msg.to_ascii_lowercase();
            msg.contains("height") && msg.contains("out of range")
        }
        _ => false,
    }
}

/// Redacts provider responses while preserving the reader's height-specific retry signal.
pub fn redact_reader_error(err: ClientError) -> ClientError {
    if is_block_height_out_of_range_error(&err) {
        ClientError::Server(-8, "Block height out of range".into())
    } else {
        redact_bitcoin_rpc_response(err)
    }
}

/// Returns `true` when an [`anyhow::Error`] wraps a missing block height error.
pub(crate) fn is_missing_block_height_anyhow_error(err: &AnyhowError) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<ClientError>()
            .is_some_and(is_block_height_out_of_range_error)
    })
}

/// Returns `true` when an [`anyhow::Error`] wraps a retryable Bitcoin RPC error.
pub(crate) fn is_retryable_anyhow_error(err: &AnyhowError) -> bool {
    if err.chain().any(|cause| {
        cause
            .downcast_ref::<ClientError>()
            .is_some_and(is_retryable_client_error)
    }) {
        return true;
    }

    if err.chain().any(|cause| {
        cause
            .downcast_ref::<FeeRateError>()
            .is_some_and(is_bitcoin_rpc_timeout)
    }) {
        return true;
    }

    err.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|err| err.is_connect() || err.is_timeout())
    })
}

/// Returns `true` when an envelope error represents a retryable Bitcoin RPC outage.
pub(crate) fn is_retryable_envelope_error(err: &EnvelopeError) -> bool {
    match err {
        EnvelopeError::PrereqFetch(err)
        | EnvelopeError::SignRawTransaction(err)
        | EnvelopeError::Broadcaster(BroadcasterError::Rpc(err)) => is_retryable_client_error(err),
        EnvelopeError::FeeRate(err) => is_retryable_fee_rate_error(err),
        EnvelopeError::RevealReplacement(err) => err.is_retryable(),
        EnvelopeError::Broadcaster(_)
        | EnvelopeError::TaprootFinalize
        | EnvelopeError::MissingControlBlock
        | EnvelopeError::KeyGeneration(_)
        | EnvelopeError::InvalidRevealSignature(_)
        | EnvelopeError::InvalidStoredTransaction(_)
        | EnvelopeError::InvalidPendingFeeRate(_)
        | EnvelopeError::MissingPreviousRevealEntry(_)
        | EnvelopeError::PendingReplacementVanished(_)
        | EnvelopeError::EmptyPayload
        | EnvelopeError::FeeOverflow
        | EnvelopeError::ResolvedFeeRateAboveMax { .. }
        | EnvelopeError::BuiltFeeRateAboveMax { .. }
        | EnvelopeError::CommitFeeBoundsNotSatisfied { .. }
        | EnvelopeError::NotEnoughUtxos(_, _)
        | EnvelopeError::MissingEnvelopePubkey
        | EnvelopeError::P2trChangeAddressUnsupported
        | EnvelopeError::Taproot(_)
        | EnvelopeError::Tag(_)
        | EnvelopeError::EnvelopeBuild(_)
        | EnvelopeError::Sighash(_) => false,
    }
}

/// Formats a retryable error reason for status and logs.
pub(crate) fn retryable_reason(err: impl fmt::Display) -> String {
    err.to_string()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use bitcoind_async_client::error::ClientError;

    use super::{
        is_block_height_out_of_range_error, is_missing_block_height_anyhow_error,
        is_retryable_anyhow_error, is_retryable_client_error, is_retryable_envelope_error,
        redact_reader_error, retryable_reason,
    };
    use crate::{
        broadcaster::BroadcasterError,
        writer::{builder::EnvelopeError, FeeRateError},
    };

    fn fallback_prereq_error(bitcoin_rpc: FeeRateError) -> EnvelopeError {
        let source = FeeRateError::Fallback {
            explorer: Box::new(FeeRateError::ExplorerTimeout {
                timeout: Duration::from_secs(1),
            }),
            bitcoin_rpc: Box::new(bitcoin_rpc),
        };
        EnvelopeError::FeeRate(source)
    }

    #[test]
    fn reader_errors_hide_reflected_credentials_and_keep_retry_classification() {
        for err in [
            ClientError::Status(404, "Unknown path /v2/secret".into()),
            ClientError::Status(503, "Unavailable /v2/secret".into()),
            ClientError::Server(-32600, "Bearer secret".into()),
            ClientError::Server(-8, "Block height out of range /v2/secret".into()),
        ] {
            let retry = is_retryable_client_error(&err);
            let missing = is_block_height_out_of_range_error(&err);
            let redacted = redact_reader_error(err);
            assert!(!format!("{redacted:?} {redacted}").contains("secret"));
            assert_eq!(is_retryable_client_error(&redacted), retry);
            assert_eq!(is_block_height_out_of_range_error(&redacted), missing);
        }
    }

    #[test]
    fn client_errors_include_bitcoind_warmup() {
        assert!(is_retryable_client_error(&ClientError::Connection(
            "connection refused".into()
        )));
        assert!(is_retryable_client_error(&ClientError::Server(
            -28,
            "Loading block index...".into()
        )));
        assert!(!is_retryable_client_error(&ClientError::Server(
            -25,
            "bad-txns-inputs-missingorspent".into()
        )));
        assert!(!is_retryable_client_error(&ClientError::Server(
            -8,
            "Block height out of range".into()
        )));
    }

    #[test]
    fn anyhow_context_preserves_retryable_client_error_classification() {
        let err = anyhow::Error::from(ClientError::Connection("connection refused".into()))
            .context("failed to fetch envelope prerequisites");

        assert!(is_retryable_anyhow_error(&err));
    }

    #[test]
    fn anyhow_context_preserves_bitcoind_warmup_classification() {
        let err = anyhow::Error::from(ClientError::Server(-28, "Loading block index...".into()))
            .context("failed to poll Bitcoin client");

        assert!(is_retryable_anyhow_error(&err));
    }

    #[test]
    fn block_height_out_of_range_classification_is_scoped() {
        let err = ClientError::Server(-8, "Block height out of range".into());
        let wrapped = anyhow::Error::from(err.clone()).context("failed to fetch anchor block");

        assert!(is_block_height_out_of_range_error(&err));
        assert!(is_missing_block_height_anyhow_error(&wrapped));
        assert!(!is_retryable_client_error(&err));
        assert!(!is_retryable_anyhow_error(&wrapped));
    }

    #[test]
    fn envelope_prereq_fetch_uses_wrapped_retry_classification() {
        let err = EnvelopeError::PrereqFetch(ClientError::Timeout);

        assert!(is_retryable_envelope_error(&err));
    }

    #[test]
    fn envelope_broadcaster_rpc_outages_are_retryable() {
        let err = EnvelopeError::Broadcaster(BroadcasterError::Rpc(ClientError::Connection(
            "connection refused".into(),
        )));

        assert!(is_retryable_envelope_error(&err));
    }

    #[test]
    fn envelope_prereq_fetch_preserves_fallback_rpc_retry_classification() {
        let err = fallback_prereq_error(FeeRateError::BitcoinRpc {
            conf_target: 1,
            source: ClientError::Connection("connection refused".into()),
        });

        assert!(is_retryable_envelope_error(&err));
    }

    #[test]
    fn envelope_prereq_fetch_retries_fallback_rpc_timeout() {
        let err = fallback_prereq_error(FeeRateError::BitcoinRpcTimeout {
            conf_target: 1,
            timeout: Duration::from_secs(10),
        });

        assert!(is_retryable_envelope_error(&err));
    }

    #[test]
    fn envelope_prereq_fetch_does_not_retry_only_explorer_timeout() {
        let err = fallback_prereq_error(FeeRateError::SmartFeeUnavailable {
            conf_target: 1,
            errors: None,
        });

        assert!(!is_retryable_envelope_error(&err));
    }

    #[test]
    fn envelope_signing_rpc_outages_are_retryable() {
        let err =
            EnvelopeError::SignRawTransaction(ClientError::Connection("connection refused".into()));

        assert!(is_retryable_envelope_error(&err));
    }

    #[test]
    fn envelope_signing_bitcoind_warmup_is_retryable() {
        let err = EnvelopeError::SignRawTransaction(ClientError::Server(
            -28,
            "Loading block index...".into(),
        ));

        assert!(is_retryable_envelope_error(&err));
    }

    #[test]
    fn envelope_signing_permanent_failures_are_not_retryable() {
        let err = EnvelopeError::SignRawTransaction(ClientError::Server(
            -25,
            "bad-txns-inputs-missingorspent".into(),
        ));

        assert!(!is_retryable_envelope_error(&err));
    }

    #[test]
    fn retryable_reason_formats_display_value() {
        let reason = retryable_reason(ClientError::Timeout);

        assert_eq!(reason, "Timeout");
    }
}
