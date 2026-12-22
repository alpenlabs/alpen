//! Error types for initialization and configuration.

use std::{io, path};

use format_serde_error::SerdeError;
use strata_config::BitcoinRpcError;
use strata_db_types::DbError;
use strata_identifiers::EpochCommitment;
use strata_primitives::OLBlockCommitment;
use thiserror::Error;
use toml::de;

use crate::rpc::limits::PublicRpcLimitsError;

#[derive(Debug, Error)]
pub(crate) enum InitError {
    #[error("io: {0}")]
    Io(#[from] io::Error),

    #[error("unparsable params file: {0}")]
    UnparsableParamsFile(#[from] SerdeError),

    #[error("failed to parse sequencer TOML configuration: {0}")]
    UnparsableSequencerConfigFile(#[source] de::Error),

    #[error("config: {0}")]
    MalformedConfig(#[from] ConfigError),

    #[error("invalid public RPC limits: {0}")]
    InvalidPublicRpcLimits(#[from] PublicRpcLimitsError),

    #[error("missing ASM params path in arguments")]
    MissingAsmParams,

    #[error("could not read ASM execution parameters at {path}: {source}")]
    AsmExecutionParamsRead {
        path: path::PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("missing OL params path in arguments")]
    MissingOLParams,

    #[error("inconsistent ASM and OL parameters: {0}")]
    InconsistentNetworkParams(String),

    #[error("invalid datadir path: {0:?}")]
    InvalidDatadirPath(path::PathBuf),

    #[error("failed to build tokio runtime: {0}")]
    RuntimeBuild(#[source] io::Error),

    #[error("failed to create node storage: {0}")]
    StorageCreation(String),

    #[error("could not verify V0 archive: {0:#}")]
    HistoryArchiveRead(#[source] anyhow::Error),

    #[error(
        "V0 archive failed verification: {source:#}. With the node stopped, run: \
         strata-v0-history-importer remove --target-datadir '{path}' \
         --terminal-id {id:?} --terminal-slot {slot} --terminal-epoch {epoch}",
        path = datadir.display().to_string().replace('\'', "'\\''"),
        id = terminal.last_blkid(),
        slot = terminal.last_slot(),
        epoch = terminal.epoch()
    )]
    HistoryArchiveInvalid {
        datadir: path::PathBuf,
        terminal: EpochCommitment,
        #[source]
        source: anyhow::Error,
    },

    #[error("missing OL tip header for {0}")]
    MissingOLTipHeader(OLBlockCommitment),

    #[error("missing sequencer config file: {0}")]
    MissingSequencerConfig(path::PathBuf),

    #[error("invalid OL block time ms: {0}")]
    InvalidOlBlockTimeMs(u64),

    #[error("failed to parse TOML configuration: {0}")]
    TomlParse(#[source] de::Error),

    #[error("config: {0}")]
    BitcoinRpc(#[from] BitcoinRpcError),

    #[error("failed to create bitcoin RPC client: {0}")]
    BitcoinClientCreation(String),

    #[error("database: {0}")]
    Database(#[from] DbError),
}

#[derive(Debug, Error)]
pub(crate) enum ConfigError {
    #[error("expected override in the form key.path=value")]
    MalformedOverride,

    #[error(
        "unknown Bitcoin RPC option (expected rpc_url, rpc_user, rpc_password, rpc_auth or rpc_bearer_token)"
    )]
    UnknownBitcoinRpcOption,

    #[error("bitcoind.{0} must be a quoted string")]
    BitcoinRpcType(String),

    #[error("missing key '{key}' in path '{path}'")]
    MissingKey { key: String, path: String },

    #[error("attempt to traverse into non-table at key '{key}' in path '{path}'")]
    TraverseNonTableAt { key: String, path: String },

    #[error("invalid override string '{override_str}' (expected format: 'key.path=value')")]
    InvalidOverride { override_str: String },
}
