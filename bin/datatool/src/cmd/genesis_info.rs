//! Shared genesis-info helpers used by the ASM and OL params generators.

use std::fs;

use strata_btc_verification::L1Anchor;
use strata_primitives::L1Height;

use crate::args::CmdContext;
#[cfg(feature = "btc-client")]
use crate::btc_client::fetch_l1_anchor_with_config;

/// The default L1 genesis height to use.
#[cfg(feature = "btc-client")]
const DEFAULT_L1_GENESIS_HEIGHT: L1Height = 100;

/// Retrieves the genesis L1 anchor from a file or Bitcoin RPC client.
///
/// Priority:
/// 1. If `l1_anchor_file` is provided, load the [`L1Anchor`] from that JSON file
/// 2. If `btc-client` feature is enabled and an RPC URL is available, fetch from Bitcoin node
/// 3. Otherwise, return an error
pub(super) fn retrieve_l1_anchor(
    l1_anchor_file: Option<&str>,
    genesis_l1_height: Option<L1Height>,
    ctx: &CmdContext,
) -> anyhow::Result<L1Anchor> {
    // Priority 1: Use file if provided
    if let Some(file) = l1_anchor_file {
        let content = fs::read_to_string(file)
            .map_err(|e| anyhow::anyhow!("Failed to read L1 anchor file {:?}: {}", file, e))?;

        let anchor: L1Anchor = serde_json::from_str(&content)
            .map_err(|e| anyhow::anyhow!("Failed to parse L1 anchor JSON: {}", e))?;

        return Ok(anchor);
    }

    #[cfg(feature = "btc-client")]
    {
        fetch_l1_anchor_with_config(
            &ctx.bitcoin_rpc,
            genesis_l1_height.unwrap_or(DEFAULT_L1_GENESIS_HEIGHT),
        )
    }
    #[cfg(not(feature = "btc-client"))]
    {
        let _ = (ctx, genesis_l1_height);
        anyhow::bail!("provide --l1-anchor-file when built without btc-client")
    }
}

#[cfg(test)]
mod tests {
    use argh::FromArgs;
    use bitcoin::Network;

    use super::*;
    use crate::args::{resolve_context_and_subcommand, Args};

    #[test]
    fn offline_commands_and_file_anchors_ignore_rpc_settings() {
        let options = [
            "-b",
            "regtest",
            #[cfg(feature = "btc-client")]
            "--bitcoin-rpc-user",
            #[cfg(feature = "btc-client")]
            "incomplete",
            "genxpriv",
            "unused",
        ];
        let args = Args::from_args(&["strata-datatool"], &options).unwrap();
        let (ctx, _) = resolve_context_and_subcommand(args).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("anchor.json");
        fs::write(&path, r#"{
            "block": {"height": 0, "blkid": "0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206"},
            "next_target": 545259519, "epoch_start_timestamp": 1296688602, "network": "regtest"
        }"#).unwrap();
        let anchor = retrieve_l1_anchor(path.to_str(), None, &ctx).unwrap();
        assert_eq!(anchor.network, Network::Regtest);
        assert_eq!(anchor.block.height(), 0);
    }
}
