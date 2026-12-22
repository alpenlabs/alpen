//! Bitcoin client functionality for Strata `datatool` binary.
//!
//! This module contains Bitcoin RPC client operations and is feature-gated
//! behind the `btc-client` feature flag.

use anyhow::Context;
use bitcoin::{params::Params, CompactTarget};
use bitcoind_async_client::{traits::Reader, Client, ClientResult};
use strata_btc_types::BlockHashExt;
use strata_btc_verification::{get_relative_difficulty_adjustment_height, L1Anchor};
use strata_config::{redact_bitcoin_rpc_response, BitcoinRpcSettings};
use strata_primitives::l1::{BtcParams, L1BlockCommitment, L1Height};
use tokio::runtime;

/// Fetches the genesis L1 anchor using the provided Bitcoin RPC configuration.
///
/// Creates a Bitcoin client from the config and fetches the [`L1Anchor`] at the
/// specified block height.
pub(crate) fn fetch_l1_anchor_with_config(
    overrides: &BitcoinRpcSettings,
    block_height: L1Height,
) -> anyhow::Result<L1Anchor> {
    let mut config = BitcoinRpcSettings::from_env()?;
    config.apply(overrides.clone());
    let (url, auth) = config.resolve().context(
        "check --bitcoin-rpc-url and --bitcoin-rpc-* options or BITCOIND_RPC_* variables",
    )?;
    let client = Client::new(
        url.expose_secret().to_owned(),
        auth.into(),
        None,
        None,
        None,
    )?;
    runtime::Runtime::new()?
        .block_on(fetch_l1_anchor(&client, block_height))
        .map_err(redact_bitcoin_rpc_response)
        .context("failed to fetch L1 anchor from Bitcoin RPC")
}

async fn fetch_l1_anchor(client: &impl Reader, block_height: L1Height) -> ClientResult<L1Anchor> {
    // Create BTC parameters based on the current network.
    let network = client.network().await?;
    let btc_params = BtcParams::from(Params::from(network));

    // Get the difficulty adjustment block just before the given block height,
    // representing the start of the current epoch.
    let current_epoch_start_height =
        get_relative_difficulty_adjustment_height(0, block_height, btc_params.inner());
    let current_epoch_start_header = client
        .get_block_header_at(current_epoch_start_height as u64)
        .await?;

    // Fetch the block header at the height.
    let block_header = client.get_block_header_at(block_height as u64).await?;

    // Compute the block ID for the verified block.
    let block_id = block_header.block_hash().to_l1_block_id();

    // If (block_height + 1) is the start of the new epoch, we need to calculate the
    // next_target, else next_target will be the current block's target.
    let next_target =
        if (block_height as u64 + 1).is_multiple_of(btc_params.difficulty_adjustment_interval()) {
            CompactTarget::from_next_work_required(
                block_header.bits,
                (block_header.time - current_epoch_start_header.time) as u64,
                &btc_params,
            )
            .to_consensus()
        } else {
            block_header.target().to_compact_lossy().to_consensus()
        };

    Ok(L1Anchor {
        block: L1BlockCommitment::new(block_height, block_id),
        next_target,
        epoch_start_timestamp: current_epoch_start_header.time,
        network,
    })
}
