//! Command line arguments for Strata's `datatool` binary.

use std::{num::NonZero, path::PathBuf};

use argh::FromArgs;
use bitcoin::Network;
use rand_core::OsRng;
#[cfg(feature = "btc-client")]
use strata_config::BitcoinRpcSettings;
use strata_primitives::L1Height;

use crate::util::resolve_network;

/// Args.
#[derive(FromArgs)]
pub(crate) struct Args {
    #[argh(
        option,
        description = "bitcoin network name accepted by `bitcoin::Network`",
        short = 'b'
    )]
    pub(crate) bitcoin_network: Option<Network>,

    #[cfg(feature = "btc-client")]
    #[argh(
        option,
        description = "bitcoin RPC URL for fetching an L1 anchor (or BITCOIND_RPC_URL). A URL alone sends no Authorization header"
    )]
    bitcoin_rpc_url: Option<String>,

    #[cfg(feature = "btc-client")]
    #[argh(
        option,
        description = "bitcoin RPC auth mode (none, basic or bearer). Defaults to the supplied credentials"
    )]
    bitcoin_rpc_auth: Option<String>,

    #[cfg(feature = "btc-client")]
    #[argh(option, description = "bitcoin RPC Basic username (requires password)")]
    bitcoin_rpc_user: Option<String>,

    #[cfg(feature = "btc-client")]
    #[argh(
        option,
        description = "bitcoin RPC Basic password (prefer BITCOIND_RPC_PASSWORD)"
    )]
    bitcoin_rpc_password: Option<String>,

    #[cfg(feature = "btc-client")]
    #[argh(
        option,
        description = "bitcoin RPC Bearer token (prefer BITCOIND_RPC_BEARER_TOKEN)"
    )]
    bitcoin_rpc_bearer_token: Option<String>,

    #[argh(
        option,
        description = "data directory (unused) (default cwd)",
        short = 'd'
    )]
    pub(crate) datadir: Option<PathBuf>,

    #[argh(subcommand)]
    pub(crate) subc: Subcommand,
}

#[derive(FromArgs, PartialEq, Debug)]
#[argh(subcommand)]
pub(crate) enum Subcommand {
    Xpriv(SubcXpriv),
    SeqPubkey(SubcSeqPubkey),
    SeqPrivkey(SubcSeqPrivkey),
    OpPubkey(SubcOpPubkey),
    AsmParams(SubcAsmParams),
    OlParams(SubcOlParams),
    #[cfg(feature = "btc-client")]
    GenL1Anchor(SubcGenL1Anchor),
}

#[derive(FromArgs, PartialEq, Debug)]
#[argh(
    subcommand,
    name = "genxpriv",
    description = "generates a master xpriv and writes it to a file"
)]
pub(crate) struct SubcXpriv {
    #[argh(positional, description = "output path")]
    pub(crate) path: PathBuf,

    #[argh(switch, description = "force overwrite", short = 'f')]
    pub(crate) force: bool,
}

/// Generate the sequencer pubkey to pass around.
#[derive(FromArgs, PartialEq, Debug)]
#[argh(
    subcommand,
    name = "genseqpubkey",
    description = "generates a sequencer pubkey from a master xpriv"
)]
pub(crate) struct SubcSeqPubkey {
    #[argh(option, description = "reads key from specified file", short = 'f')]
    pub(crate) key_file: Option<PathBuf>,

    #[argh(
        switch,
        description = "reads key from envvar STRATA_SEQ_KEY",
        short = 'E'
    )]
    pub(crate) key_from_env: bool,
}

/// Generate the sequencer pubkey to pass around.
#[derive(FromArgs, PartialEq, Debug)]
#[argh(
    subcommand,
    name = "genseqprivkey",
    description = "generates a sequencer privkey from a master xpriv"
)]
pub(crate) struct SubcSeqPrivkey {
    #[argh(option, description = "reads key from specified file", short = 'f')]
    pub(crate) key_file: Option<PathBuf>,

    #[argh(
        switch,
        description = "reads key from envvar STRATA_SEQ_KEY",
        short = 'E'
    )]
    pub(crate) key_from_env: bool,
}

/// Derive the operator compressed public key from a master xpriv.
#[derive(FromArgs, PartialEq, Debug)]
#[argh(
    subcommand,
    name = "genoppubkey",
    description = "derives an operator compressed public key from a master xpriv"
)]
pub(crate) struct SubcOpPubkey {
    #[argh(option, description = "reads key from specified file", short = 'f')]
    pub(crate) key_file: PathBuf,
}

/// Generate an ASM params file from inputs.
#[derive(FromArgs, PartialEq, Debug)]
#[argh(
    subcommand,
    name = "gen-asm-params",
    description = "generates ASM params from inputs"
)]
pub(crate) struct SubcAsmParams {
    #[argh(
        option,
        description = "output file path .json (default stdout)",
        short = 'o'
    )]
    pub(crate) output: Option<PathBuf>,

    #[argh(
        option,
        description = "output file path for an alpen-cli network profile toml derived from these params"
    )]
    pub(crate) cli_config: Option<PathBuf>,

    #[argh(
        option,
        description = "network name / magic bytes (default ALPN)",
        short = 'n'
    )]
    pub(crate) name: Option<String>,

    #[argh(
        option,
        description = "sequencer x-only public key, 32-byte hex (required for ASM authentication)",
        short = 's'
    )]
    pub(crate) seq_pk: Option<String>,

    #[argh(
        option,
        description = "add a bridge operator compressed public key (33-byte hex with a parity `02`/`03` prefix)",
        short = 'b'
    )]
    pub(crate) op_pk: Vec<String>,

    #[argh(
        option,
        description = "read bridge operator compressed public keys by line from file",
        short = 'B'
    )]
    pub(crate) op_pks: Option<PathBuf>,

    #[argh(
        option,
        description = "deposit amount in sats; must equal the OL params bridge denomination \
                       (defaults to it)"
    )]
    pub(crate) deposit_sats: Option<String>,

    #[argh(
        option,
        description = "genesis L1 block height (default 100)",
        short = 'g'
    )]
    pub(crate) genesis_l1_height: Option<L1Height>,

    #[argh(
        option,
        description = "path to JSON-serialized L1 anchor (required when btc-client feature is disabled)"
    )]
    pub(crate) l1_anchor_file: Option<String>,

    #[argh(
        option,
        description = "path to JSON-serialized OL params (required to compute genesis OL block ID)"
    )]
    pub(crate) ol_params: PathBuf,

    #[argh(
        option,
        description = "path to JSON string containing the checkpoint predicate metadata"
    )]
    pub(crate) checkpoint_predicate_file: PathBuf,

    #[argh(option, description = "assignment duration in blocks (default 64)")]
    pub(crate) assignment_duration: Option<u16>,

    #[argh(option, description = "recovery delay in blocks (default 1008)")]
    pub(crate) recovery_delay: Option<u16>,

    #[argh(option, description = "operator fee in sats (default 50000000)")]
    pub(crate) operator_fee: Option<u64>,

    #[argh(
        option,
        description = "required P2TR BOSD descriptor for the safe harbour emergency sweep address"
    )]
    pub(crate) safe_harbour_address: String,

    #[argh(
        option,
        description = "confirmation depth for admin subprotocol (default 144)"
    )]
    pub(crate) confirmation_depth: Option<u16>,

    #[argh(
        option,
        description = "confirmation depth for admin subprotocol (default 100)"
    )]
    pub(crate) max_seqno_gap: Option<NonZero<u8>>,
}

/// Generate an OL params file from inputs.
#[derive(FromArgs, PartialEq, Debug)]
#[argh(
    subcommand,
    name = "gen-ol-params",
    description = "generates OL params from inputs"
)]
pub(crate) struct SubcOlParams {
    #[argh(
        option,
        description = "output file path .json (default stdout)",
        short = 'o'
    )]
    pub(crate) output: Option<PathBuf>,

    #[argh(
        option,
        description = "genesis L1 block height (default 100)",
        short = 'g'
    )]
    pub(crate) genesis_l1_height: Option<L1Height>,

    #[argh(
        option,
        description = "path to JSON-serialized L1 anchor (required when btc-client feature is disabled)"
    )]
    pub(crate) l1_anchor_file: Option<String>,

    #[argh(
        option,
        description = "path to a JSON map of account id to genesis snark account data; each entry is pre-registered in the genesis state"
    )]
    pub(crate) genesis_accounts: Option<PathBuf>,

    #[argh(option, description = "bridge denomination in satoshis")]
    pub(crate) bridge_denomination_sats: u64,

    #[argh(
        option,
        description = "maximum withdrawal amount in satoshis; omit to leave withdrawals uncapped"
    )]
    pub(crate) max_withdrawal_amount_sats: Option<u64>,

    #[argh(
        option,
        description = "maximum withdrawal BOSD descriptor length in bytes, including the type tag"
    )]
    pub(crate) max_withdrawal_descriptor_len: u32,
}

#[cfg(feature = "btc-client")]
#[derive(FromArgs, PartialEq, Debug)]
#[argh(
    subcommand,
    name = "gen-l1-anchor",
    description = "generates the genesis L1 anchor at the given height"
)]
pub(crate) struct SubcGenL1Anchor {
    #[argh(option, description = "genesis L1 block height", short = 'g')]
    pub(crate) genesis_l1_height: L1Height,

    #[argh(
        option,
        description = "output file path .json (default stdout)",
        short = 'o'
    )]
    pub(crate) output: Option<PathBuf>,
}

pub(crate) struct CmdContext {
    /// Resolved datadir for the network.
    #[expect(
        unused,
        reason = "Field is used in command context but may not be directly accessed"
    )]
    pub(crate) datadir: PathBuf,

    /// The Bitcoin network we're building on top of.
    pub(crate) bitcoin_network: Network,

    /// Shared RNG, must be a cryptographically secure, high-entropy RNG.
    pub(crate) rng: OsRng,

    /// CLI overrides, resolved only when a command needs the network.
    #[cfg(feature = "btc-client")]
    pub(crate) bitcoin_rpc: BitcoinRpcSettings,
}

/// Resolves the command context and subcommand from the parsed command line arguments.
pub(crate) fn resolve_context_and_subcommand(
    args: Args,
) -> anyhow::Result<(CmdContext, Subcommand)> {
    let network = resolve_network(args.bitcoin_network)?;

    let ctx = CmdContext {
        datadir: args.datadir.unwrap_or_else(|| PathBuf::from(".")),
        bitcoin_network: network,
        rng: OsRng,
        #[cfg(feature = "btc-client")]
        bitcoin_rpc: BitcoinRpcSettings {
            rpc_url: args.bitcoin_rpc_url.map(Into::into),
            rpc_auth: args.bitcoin_rpc_auth,
            rpc_user: args.bitcoin_rpc_user.map(Into::into),
            rpc_password: args.bitcoin_rpc_password.map(Into::into),
            rpc_bearer_token: args.bitcoin_rpc_bearer_token.map(Into::into),
        },
    };

    Ok((ctx, args.subc))
}

#[cfg(all(test, feature = "btc-client"))]
mod tests {
    use strata_config::{BitcoinRpcAuth, BitcoinRpcError};

    use super::*;

    fn rpc_options(options: &[&str]) -> BitcoinRpcSettings {
        let mut args = vec!["-b", "regtest"];
        args.extend_from_slice(options);
        args.extend(["gen-l1-anchor", "-g", "100"]);
        let parsed = Args::from_args(&["strata-datatool"], &args).unwrap();
        resolve_context_and_subcommand(parsed)
            .unwrap()
            .0
            .bitcoin_rpc
    }

    #[test]
    fn url_alone_enables_rpc_but_missing_url_and_partial_basic_fail() {
        let url = "https://example.com/v2/private-key";
        assert_eq!(rpc_options(&[]).resolve(), Err(BitcoinRpcError::MissingUrl));
        let rpc = rpc_options(&["--bitcoin-rpc-url", url]);
        assert_eq!(rpc.resolve().unwrap().1, BitcoinRpcAuth::None);
        let partial = rpc_options(&["--bitcoin-rpc-url", url, "--bitcoin-rpc-user", "user"]);
        assert_eq!(partial.resolve(), Err(BitcoinRpcError::Basic));
    }
}
