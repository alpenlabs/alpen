use std::{fmt, net::IpAddr, path::PathBuf, time::Duration};

use bitcoin::Network;
use serde::{Deserialize, Serialize};
use strata_ol_checkpoint_artifacts::CheckpointArtifactConfig;
use zeroize::ZeroizeOnDrop;

use crate::{btcio::BtcioConfig, BitcoinRpcSettings};

/// Default value for `rpc_port` in [`ClientConfig`].
const DEFAULT_RPC_PORT: u16 = 8542;

/// Default value for `admin_rpc_host` in [`ClientConfig`].
const DEFAULT_ADMIN_RPC_HOST: &str = "127.0.0.1";

/// Default value for `admin_rpc_port` in [`ClientConfig`].
const DEFAULT_ADMIN_RPC_PORT: u16 = 8544;

/// Default value for `submit_rpc_host` in [`ClientConfig`].
const DEFAULT_SUBMIT_RPC_HOST: &str = "127.0.0.1";

/// Default value for `submit_rpc_port` in [`ClientConfig`].
const DEFAULT_SUBMIT_RPC_PORT: u16 = 8545;

/// Default value for `p2p_port` in [`ClientConfig`].
const DEFAULT_P2P_PORT: u16 = 8543;

/// Default value for `datadir` in [`ClientConfig`].
const DEFAULT_DATADIR: &str = "strata-data";

/// Default DB retry delay in ms.
const DEFAULT_DB_RETRY_DELAY: u64 = 200;

/// Default maximum number of headers returned in a single `getHeadersInRange` RPC query.
const DEFAULT_MAX_HEADERS_RANGE: usize = 5_000;

/// Default maximum number of JSON-RPC entries allowed in a single public batch request.
pub const DEFAULT_RPC_MAX_BATCH_CALLS: u32 = 32;

/// Default maximum request body size in bytes for the public JSON-RPC server (128 KiB).
pub const DEFAULT_RPC_MAX_REQUEST_BODY_SIZE: u32 = 128 * 1024;

/// Default maximum response body size in bytes for the public JSON-RPC server (10 MiB).
pub const DEFAULT_RPC_MAX_RESPONSE_BODY_SIZE: u32 = 10 * 1024 * 1024;

/// Default maximum transactions per block.
const DEFAULT_MAX_TXS_PER_BLOCK: usize = 1000;

/// Default TTL for pending block templates in seconds.
const DEFAULT_BLOCK_TEMPLATE_TTL_SECS: u64 = 60;

/// Default target OL block time in milliseconds.
const DEFAULT_OL_BLOCK_TIME_MS: u64 = 5_000;

/// Secret configuration value that redacts itself from debug output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, ZeroizeOnDrop)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    /// Converts a non-empty string into a secret.
    pub fn new_non_empty(secret: String) -> Option<Self> {
        (!secret.is_empty()).then(|| Self(secret))
    }

    /// Returns the underlying secret value.
    pub fn expose_secret(&self) -> &str {
        &self.0
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretString(***)")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(Default))]
pub struct ClientConfig {
    /// Addr that the client rpc will listen to.
    pub rpc_host: String,

    /// Port that the client rpc will listen to.
    #[serde(default = "default_rpc_port")]
    pub rpc_port: u16,

    /// Addr that the admin rpc will listen to.
    #[serde(default = "default_admin_rpc_host")]
    pub admin_rpc_host: String,

    /// Port that the admin rpc will listen to.
    #[serde(default = "default_admin_rpc_port")]
    pub admin_rpc_port: u16,

    /// Bearer token required by the admin rpc listener.
    #[serde(default)]
    pub admin_rpc_bearer_token: Option<SecretString>,

    /// Addr that the submit rpc will listen to.
    #[serde(default = "default_submit_rpc_host")]
    pub submit_rpc_host: String,

    /// Port that the submit rpc will listen to.
    #[serde(default = "default_submit_rpc_port")]
    pub submit_rpc_port: u16,

    /// Bearer token required by the submit rpc listener.
    #[serde(default)]
    pub submit_rpc_bearer_token: Option<SecretString>,

    /// P2P port that the client will listen to.
    /// NOTE: This is not used at the moment since we don't actually have p2p.
    #[serde(default = "default_p2p_port")]
    pub p2p_port: u16,

    /// How many l2 blocks to fetch at once while syncing.
    pub l2_blocks_fetch_limit: u64,

    /// The data directory where database contents reside.
    #[serde(default = "default_datadir")]
    pub datadir: PathBuf,

    /// For optimistic transactions, how many times to retry if a write fails.
    pub db_retry_count: u16,

    /// Db retry delay in ms.
    #[serde(default = "default_db_retry_delay")]
    pub db_retry_delay_ms: u64,

    /// If sequencer tasks should run or not. Default to false.
    #[serde(default)]
    pub is_sequencer: bool,

    /// Maximum number of headers returned in a single `getHeadersInRange` RPC query.
    #[serde(default = "default_max_headers_range")]
    pub max_headers_range: usize,

    /// Maximum number of JSON-RPC entries allowed in a single public batch request.
    ///
    /// Set to `0` to disable batch requests on the public RPC server.
    #[serde(default = "default_rpc_max_batch_calls")]
    pub rpc_max_batch_calls: u32,

    /// Optional maximum cumulative work units allowed in a single public batch request.
    ///
    /// When omitted, defaults to `max(rpc_max_batch_calls, 8)` (the heavy-method work cost)
    /// while batching is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_max_batch_work: Option<u32>,

    /// Maximum request body size in bytes for the public JSON-RPC server.
    #[serde(default = "default_rpc_max_request_body_size")]
    pub rpc_max_request_body_size: u32,

    /// Maximum response body size in bytes for the public JSON-RPC server.
    #[serde(default = "default_rpc_max_response_body_size")]
    pub rpc_max_response_body_size: u32,
}

fn default_p2p_port() -> u16 {
    DEFAULT_P2P_PORT
}

fn default_rpc_port() -> u16 {
    DEFAULT_RPC_PORT
}

fn default_admin_rpc_host() -> String {
    DEFAULT_ADMIN_RPC_HOST.to_string()
}

fn default_admin_rpc_port() -> u16 {
    DEFAULT_ADMIN_RPC_PORT
}

fn default_submit_rpc_host() -> String {
    DEFAULT_SUBMIT_RPC_HOST.to_string()
}

fn default_submit_rpc_port() -> u16 {
    DEFAULT_SUBMIT_RPC_PORT
}

fn default_datadir() -> PathBuf {
    DEFAULT_DATADIR.into()
}

fn default_db_retry_delay() -> u64 {
    DEFAULT_DB_RETRY_DELAY
}

fn default_max_headers_range() -> usize {
    DEFAULT_MAX_HEADERS_RANGE
}

fn default_rpc_max_batch_calls() -> u32 {
    DEFAULT_RPC_MAX_BATCH_CALLS
}

fn default_rpc_max_request_body_size() -> u32 {
    DEFAULT_RPC_MAX_REQUEST_BODY_SIZE
}

fn default_rpc_max_response_body_size() -> u32 {
    DEFAULT_RPC_MAX_RESPONSE_BODY_SIZE
}

fn default_max_txs_per_block() -> usize {
    DEFAULT_MAX_TXS_PER_BLOCK
}

fn default_block_template_ttl_secs() -> u64 {
    DEFAULT_BLOCK_TEMPLATE_TTL_SECS
}

fn default_ol_block_time_ms() -> u64 {
    DEFAULT_OL_BLOCK_TIME_MS
}

/// Configuration owned by OL block assembly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockAssemblyConfig {
    ol_block_time: Duration,
}

impl BlockAssemblyConfig {
    /// Create a new block assembly config.
    pub fn new(ol_block_time: Duration) -> Self {
        Self { ol_block_time }
    }

    /// Return the configured OL block interval.
    pub fn ol_block_time(&self) -> Duration {
        self.ol_block_time
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequencerConfig {
    /// Target OL block time in milliseconds.
    #[serde(default = "default_ol_block_time_ms")]
    pub ol_block_time_ms: u64,

    /// Maximum number of transactions to include in a block.
    #[serde(default = "default_max_txs_per_block")]
    pub max_txs_per_block: usize,

    /// TTL for pending block templates in seconds.
    ///
    /// Templates that are not completed within this duration are expired and cleaned up.
    #[serde(default = "default_block_template_ttl_secs")]
    pub block_template_ttl_secs: u64,
}

impl Default for SequencerConfig {
    fn default() -> Self {
        Self {
            ol_block_time_ms: DEFAULT_OL_BLOCK_TIME_MS,
            max_txs_per_block: DEFAULT_MAX_TXS_PER_BLOCK,
            block_template_ttl_secs: DEFAULT_BLOCK_TEMPLATE_TTL_SECS,
        }
    }
}

/// Configuration loaded from `sequencer.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequencerRuntimeConfig {
    pub sequencer: SequencerConfig,

    pub fee_model: SequencerFeeModelConfig,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub epoch_sealing: Option<EpochSealingConfig>,
}

fn default_l1_fee_rate_source() -> L1FeeRateSourceConfig {
    L1FeeRateSourceConfig::BtcioWriter
}

/// Configuration for the v1 L2 fee model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequencerFeeModelConfig {
    /// Static proving fee charged per unit of raw EVM gas.
    pub(crate) prover_fee_per_gas_wei: u64,

    /// Basis-points multiplier applied to the estimated DA fee.
    pub(crate) da_overhead_multiplier_bps: u32,

    /// Small additive fee charged for OL and infrastructure overhead.
    pub(crate) ol_overhead_wei: u64,

    /// Source used to resolve the current L1 fee rate.
    #[serde(default = "default_l1_fee_rate_source")]
    pub(crate) l1_fee_rate_source: L1FeeRateSourceConfig,
}

impl SequencerFeeModelConfig {
    /// Creates a v1 L2 fee-model configuration.
    pub fn new(
        prover_fee_per_gas_wei: u64,
        da_overhead_multiplier_bps: u32,
        ol_overhead_wei: u64,
        l1_fee_rate_source: L1FeeRateSourceConfig,
    ) -> Self {
        Self {
            prover_fee_per_gas_wei,
            da_overhead_multiplier_bps,
            ol_overhead_wei,
            l1_fee_rate_source,
        }
    }

    /// Returns the proving fee charged per unit of raw EVM gas.
    pub fn prover_fee_per_gas_wei(&self) -> u64 {
        self.prover_fee_per_gas_wei
    }

    /// Returns the basis-points multiplier applied to the estimated DA fee.
    pub fn da_overhead_multiplier_bps(&self) -> u32 {
        self.da_overhead_multiplier_bps
    }

    /// Returns the additive OL and infrastructure overhead fee.
    pub fn ol_overhead_wei(&self) -> u64 {
        self.ol_overhead_wei
    }

    /// Returns the source used to resolve the current L1 fee rate.
    pub fn l1_fee_rate_source(&self) -> L1FeeRateSourceConfig {
        self.l1_fee_rate_source
    }
}

/// Source for the L1 fee rate used by the fee model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum L1FeeRateSourceConfig {
    /// Reuse the btcio writer policy used for actual Bitcoin publication.
    BtcioWriter,
}

/// Default slots per epoch for epoch sealing.
const DEFAULT_SLOTS_PER_EPOCH: u64 = 64;

fn default_slots_per_epoch() -> u64 {
    DEFAULT_SLOTS_PER_EPOCH
}

/// Configuration for epoch sealing policy.
///
/// Determines when epochs should be sealed (i.e., when to create terminal blocks).
/// Different variants support different sealing strategies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "policy")]
pub enum EpochSealingConfig {
    /// Seal every N slots.
    FixedSlot {
        #[serde(default = "default_slots_per_epoch")]
        slots_per_epoch: u64,
    },
}

impl Default for EpochSealingConfig {
    fn default() -> Self {
        Self::FixedSlot {
            slots_per_epoch: DEFAULT_SLOTS_PER_EPOCH,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BitcoindConfig {
    /// Outbound connection settings, resolved after applying overrides.
    #[serde(flatten)]
    pub rpc: BitcoinRpcSettings,
    pub network: Network,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_count: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_interval: Option<u64>,
}

/// Default number of workers for the selected prover backend.
const DEFAULT_PROVER_WORKERS: usize = 1;

/// Proving backend selection.
///
/// Determines which zkVM backend the integrated prover uses at runtime.
/// The feature flag gates *compilation* (can this backend be built?),
/// while this config gates *selection* (should this backend be used?).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProverBackend {
    /// Direct execution without proof generation. Fast, for development.
    #[default]
    Native,
    /// SP1 proving via remote network. Requires `sp1` feature at compile time.
    Sp1,
}

/// Integrated prover configuration.
///
/// Controls worker counts and backend selection for the in-process prover.
/// Only effective when the binary is built with the `prover` feature.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProverConfig {
    /// Which proving backend to use at runtime.
    ///
    /// Defaults to `native`. Set to `sp1` to use the SP1 prover network.
    /// The `sp1` feature must be enabled at compile time for `sp1` to work.
    pub backend: ProverBackend,

    /// Resident SP1 artifact bundles indexed by OL spec. V1 bundles contain the ELF,
    /// predicate, and manifest from one build. V0 bundles contain only an ELF and
    /// predicate for startup validation. SP1 requires at least one explicit entry.
    /// This list must be empty for native proving, which uses its built-in program.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<CheckpointArtifactConfig>,

    /// Maximum number of concurrent proof tasks for the selected backend.
    // TODO(STR-3064): the integrated prover submits epochs sequentially so this
    // value is effectively unused. Consider removing it once `paas` supports
    // defaulting unspecified backends to 0 workers (see also STR-1947).
    pub workers: usize,

    /// End-to-end deadline (seconds) passed to the SP1 prover network on
    /// every proof request. Only used when `backend = "sp1"`. When unset,
    /// the strata prover service applies a built-in default (see
    /// `DEFAULT_SP1_DEADLINE_SECS` in `bin/strata/src/prover/mod.rs`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sp1_proof_deadline_secs: Option<u64>,
}

impl Default for ProverConfig {
    fn default() -> Self {
        Self {
            backend: ProverBackend::default(),
            artifacts: Vec::new(),
            workers: DEFAULT_PROVER_WORKERS,
            sp1_proof_deadline_secs: None,
        }
    }
}

/// Logging configuration
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct LoggingConfig {
    /// Service label to append to the service name (e.g., "prod", "dev").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_label: Option<String>,

    /// OpenTelemetry OTLP endpoint URL for distributed tracing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub otlp_url: Option<String>,

    /// Directory path for file-based logging.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_dir: Option<PathBuf>,

    /// Prefix for log file names.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_file_prefix: Option<String>,

    /// Use JSON format for logs instead of compact format.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub json_format: Option<bool>,

    /// Host for the Prometheus `/metrics` HTTP endpoint.
    ///
    /// Defaults to `127.0.0.1` when `metrics_port` is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics_host: Option<IpAddr>,

    /// Port for the Prometheus `/metrics` HTTP endpoint. Disabled if not set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metrics_port: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub client: ClientConfig,
    pub bitcoind: BitcoindConfig,
    pub btcio: BtcioConfig,

    /// Path to trusted ASM execution-parameters JSON, relative to the node TOML file.
    pub asm_execution: PathBuf,

    /// Sequencer configuration (only required if client.is_sequencer = true).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sequencer: Option<SequencerConfig>,

    /// Epoch sealing configuration (only required if client.is_sequencer = true).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub epoch_sealing: Option<EpochSealingConfig>,

    /// Logging configuration (optional section in TOML).
    #[serde(default)]
    pub logging: LoggingConfig,

    /// Integrated prover configuration (optional, only used with `prover` feature).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prover: Option<ProverConfig>,
}

#[cfg(test)]
mod test {
    use bitcoin::FeeRate;

    use super::*;
    use crate::btcio::{
        FeeBumpingConfig, FeePolicy, L1FeePolicyConfig, MempoolExplorerFeePolicy, WriterConfig,
    };

    #[test]
    fn checked_in_configs_require_standalone_execution_params() {
        for contents in [
            include_str!("../../../example_config.toml"),
            include_str!("../../../docker/configs/config.seq.toml"),
            include_str!("../../../docker/configs/config.checkpoint-sync.toml"),
        ] {
            let mut config: toml::Value = toml::from_str(contents).unwrap();
            let parsed: Config = config.clone().try_into().unwrap();
            assert_eq!(parsed.asm_execution.extension().unwrap(), "json");
            config.as_table_mut().unwrap().remove("asm_execution");
            assert!(config.try_into::<Config>().is_err());
        }
    }

    #[test]
    fn test_config_load() {
        let config_string_sequencer = r#"
            asm_execution = "asm-execution-params.json"

            [bitcoind]
            rpc_url = "http://localhost:18332"
            rpc_user = "alpen"
            rpc_password = "alpen"
            network = "regtest"

            [client]
            rpc_host = "0.0.0.0"
            rpc_port = 8432
            admin_rpc_host = "127.0.0.1"
            admin_rpc_port = 8434
            admin_rpc_bearer_token = "dev-only-change-me"
            submit_rpc_host = "127.0.0.1"
            submit_rpc_port = 8435
            submit_rpc_bearer_token = "dev-only-submit-token"
            l2_blocks_fetch_limit = 1_000
            datadir = "/path/to/data/directory"
            sequencer_bitcoin_address = "some_addr"
            sequencer_key = "/path/to/sequencer_key"
            seq_pubkey = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            db_retry_count = 5

            [btcio.reader]
            client_poll_dur_ms = 200

            [btcio.writer]
            write_poll_dur_ms = 200
            fee_policy = "mempool"
            mempool_base_url = "https://mempool.space/signet"
            reveal_amount = 100
            bundle_interval_ms = 1_000

            [btcio.broadcaster]
            poll_interval_ms = 1_000

            [sequencer]
            ol_block_time_ms = 5_000
            max_txs_per_block = 1_000
            block_template_ttl_secs = 30

            [epoch_sealing]
            policy = "FixedSlot"
            slots_per_epoch = 10

            [prover]
            backend = "sp1"
            workers = 4

            [[prover.artifacts]]
            spec = 1
            bundle_dir = "elfs/sp1/v1"
        "#;

        let config = toml::from_str::<Config>(config_string_sequencer);
        assert!(
            config.is_ok(),
            "should be able to load sequencer TOML config but got: {:?}",
            config.err()
        );
        let config = config.unwrap();
        assert!(
            config.sequencer.is_some(),
            "sequencer config should be present for sequencer"
        );

        let seq = config.sequencer.as_ref().unwrap();
        assert_eq!(
            seq.ol_block_time_ms, 5_000,
            "parsed ol_block_time_ms should match TOML value"
        );
        assert_eq!(
            seq.block_template_ttl_secs, 30,
            "parsed block_template_ttl_secs should match TOML value"
        );

        assert!(
            config.epoch_sealing.is_some(),
            "batch builder config should be present for sequencer"
        );

        match config.epoch_sealing.as_ref().unwrap() {
            EpochSealingConfig::FixedSlot { slots_per_epoch } => {
                assert_eq!(
                    *slots_per_epoch, 10,
                    "parsed slots_per_epoch should match TOML value"
                );
            }
        }

        let prover = config
            .prover
            .as_ref()
            .expect("prover config should be present for sequencer sample");
        assert_eq!(prover.backend, ProverBackend::Sp1);
        assert_eq!(prover.workers, 4);

        let config_string_fullnode = r#"
            asm_execution = "asm-execution-params.json"

            [bitcoind]
            rpc_url = "http://localhost:18332"
            rpc_user = "alpen"
            rpc_password = "alpen"
            network = "regtest"

            [client]
            rpc_host = "0.0.0.0"
            rpc_port = 8432
            admin_rpc_host = "127.0.0.1"
            admin_rpc_port = 8434
            admin_rpc_bearer_token = "dev-only-change-me"
            submit_rpc_host = "127.0.0.1"
            submit_rpc_port = 8435
            submit_rpc_bearer_token = "dev-only-submit-token"
            l2_blocks_fetch_limit = 1_000
            datadir = "/path/to/data/directory"
            sequencer_bitcoin_address = "some_addr"
            seq_pubkey = "123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0"
            db_retry_count = 5

            [btcio.reader]
            client_poll_dur_ms = 200

            [btcio.writer]
            write_poll_dur_ms = 200
            fee_policy = "mempool"
            mempool_base_url = "https://mempool.space/signet"
            reveal_amount = 100
            bundle_interval_ms = 1_000

            [btcio.broadcaster]
            poll_interval_ms = 1_000
        "#;

        let config = toml::from_str::<Config>(config_string_fullnode);
        assert!(
            config.is_ok(),
            "should be able to load full-node TOML config but got: {:?}",
            config.err()
        );
        let config = config.unwrap();
        assert!(
            config.sequencer.is_none(),
            "sequencer config should be absent for fullnode"
        );

        assert!(
            config.epoch_sealing.is_none(),
            "batcher config should be absent for fullnode"
        );
        assert!(
            config.prover.is_none(),
            "prover config should be absent when omitted"
        );
    }

    #[test]
    fn test_client_config_admin_rpc_defaults() {
        let toml_str = r#"
            rpc_host = "0.0.0.0"
            l2_blocks_fetch_limit = 1_000
            db_retry_count = 5
        "#;

        let config: ClientConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.admin_rpc_host, DEFAULT_ADMIN_RPC_HOST);
        assert_eq!(config.admin_rpc_port, DEFAULT_ADMIN_RPC_PORT);
        assert_eq!(config.admin_rpc_bearer_token, None);
        assert_eq!(config.submit_rpc_host, DEFAULT_SUBMIT_RPC_HOST);
        assert_eq!(config.submit_rpc_port, DEFAULT_SUBMIT_RPC_PORT);
        assert_eq!(config.submit_rpc_bearer_token, None);
    }

    #[test]
    fn test_client_config_admin_rpc_token_parses() {
        let toml_str = r#"
            rpc_host = "0.0.0.0"
            admin_rpc_host = "127.0.0.1"
            admin_rpc_port = 8434
            admin_rpc_bearer_token = "test-token"
            l2_blocks_fetch_limit = 1_000
            db_retry_count = 5
        "#;

        let config: ClientConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.admin_rpc_host, "127.0.0.1");
        assert_eq!(config.admin_rpc_port, 8434);
        assert_eq!(
            config
                .admin_rpc_bearer_token
                .as_ref()
                .map(SecretString::expose_secret),
            Some("test-token")
        );
    }

    #[test]
    fn test_client_config_submit_rpc_token_parses() {
        let toml_str = r#"
            rpc_host = "0.0.0.0"
            submit_rpc_host = "127.0.0.1"
            submit_rpc_port = 8435
            submit_rpc_bearer_token = "test-submit-token"
            l2_blocks_fetch_limit = 1_000
            db_retry_count = 5
        "#;

        let config: ClientConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.submit_rpc_host, "127.0.0.1");
        assert_eq!(config.submit_rpc_port, 8435);
        assert_eq!(
            config
                .submit_rpc_bearer_token
                .as_ref()
                .map(SecretString::expose_secret),
            Some("test-submit-token")
        );
    }

    #[test]
    fn test_client_config_admin_rpc_token_debug_redacts_secret() {
        let token = SecretString::from("test-token".to_string());

        assert_eq!(format!("{token:?}"), "SecretString(***)");
    }

    #[test]
    fn test_client_config_public_rpc_limit_defaults() {
        let toml_str = r#"
            rpc_host = "0.0.0.0"
            l2_blocks_fetch_limit = 1_000
            db_retry_count = 5
        "#;

        let config: ClientConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.rpc_max_batch_calls, DEFAULT_RPC_MAX_BATCH_CALLS);
        assert_eq!(config.rpc_max_batch_work, None);
        assert_eq!(
            config.rpc_max_request_body_size,
            DEFAULT_RPC_MAX_REQUEST_BODY_SIZE
        );
        assert_eq!(
            config.rpc_max_response_body_size,
            DEFAULT_RPC_MAX_RESPONSE_BODY_SIZE
        );
    }

    #[test]
    fn test_client_config_public_rpc_limits_parse() {
        let toml_str = r#"
            rpc_host = "0.0.0.0"
            l2_blocks_fetch_limit = 1_000
            db_retry_count = 5
            rpc_max_batch_calls = 64
            rpc_max_batch_work = 96
            rpc_max_request_body_size = 262_144
            rpc_max_response_body_size = 20_971_520
        "#;

        let config: ClientConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.rpc_max_batch_calls, 64);
        assert_eq!(config.rpc_max_batch_work, Some(96));
        assert_eq!(config.rpc_max_request_body_size, 262_144);
        assert_eq!(config.rpc_max_response_body_size, 20_971_520);
    }

    #[test]
    fn test_prover_config_defaults_when_fields_omitted() {
        let config: ProverConfig = toml::from_str("").expect("empty prover config should default");
        assert_eq!(config.backend, ProverBackend::Native);
        assert_eq!(config.workers, DEFAULT_PROVER_WORKERS);
        assert_eq!(config.sp1_proof_deadline_secs, None);

        let backend_only: ProverConfig =
            toml::from_str(r#"backend = "sp1""#).expect("backend-only prover config should parse");
        assert_eq!(backend_only.backend, ProverBackend::Sp1);
        assert_eq!(backend_only.workers, DEFAULT_PROVER_WORKERS);
        assert_eq!(backend_only.sp1_proof_deadline_secs, None);

        let with_deadline: ProverConfig = toml::from_str(r#"sp1_proof_deadline_secs = 3600"#)
            .expect("prover config with deadline should parse");
        assert_eq!(with_deadline.sp1_proof_deadline_secs, Some(3600));
    }

    #[test]
    fn test_logging_config_metrics_port_defaults_and_parses() {
        let default_config: LoggingConfig =
            toml::from_str("").expect("empty logging config parses");
        assert_eq!(default_config.metrics_port, None);

        let config: LoggingConfig = toml::from_str(
            r#"
            metrics_host = "0.0.0.0"
            metrics_port = 9615
        "#,
        )
        .expect("metrics config should parse");
        assert_eq!(config.metrics_host, Some(IpAddr::from([0, 0, 0, 0])));
        assert_eq!(config.metrics_port, Some(9615));
    }

    #[test]
    fn test_sequencer_config_defaults() {
        // Both fields omitted: should use defaults.
        let config: SequencerConfig = toml::from_str("").unwrap();
        assert_eq!(config.ol_block_time_ms, DEFAULT_OL_BLOCK_TIME_MS);
        assert_eq!(config.max_txs_per_block, DEFAULT_MAX_TXS_PER_BLOCK);
        assert_eq!(
            config.block_template_ttl_secs,
            DEFAULT_BLOCK_TEMPLATE_TTL_SECS,
        );

        // Both fields explicit.
        let toml_str = r#"
            ol_block_time_ms = 3_000
            max_txs_per_block = 500
            block_template_ttl_secs = 120
        "#;
        let config: SequencerConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.ol_block_time_ms, 3_000);
        assert_eq!(config.max_txs_per_block, 500);
        assert_eq!(config.block_template_ttl_secs, 120);
    }

    #[test]
    fn test_sequencer_runtime_config_load() {
        let toml_str = r#"
            [sequencer]
            ol_block_time_ms = 3_000
            max_txs_per_block = 500
            block_template_ttl_secs = 120

            [fee_model]
            prover_fee_per_gas_wei = 15
            da_overhead_multiplier_bps = 12_500
            ol_overhead_wei = 42

            [epoch_sealing]
            policy = "FixedSlot"
            slots_per_epoch = 10
        "#;

        let config: SequencerRuntimeConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.sequencer.ol_block_time_ms, 3_000);
        assert_eq!(config.sequencer.max_txs_per_block, 500);
        assert_eq!(config.sequencer.block_template_ttl_secs, 120);
        assert_eq!(config.fee_model.prover_fee_per_gas_wei(), 15);
        assert_eq!(config.fee_model.da_overhead_multiplier_bps(), 12_500);
        assert_eq!(config.fee_model.ol_overhead_wei(), 42);
        assert_eq!(
            config.fee_model.l1_fee_rate_source(),
            L1FeeRateSourceConfig::BtcioWriter
        );

        match config.epoch_sealing.as_ref().unwrap() {
            EpochSealingConfig::FixedSlot { slots_per_epoch } => {
                assert_eq!(*slots_per_epoch, 10);
            }
        }
    }

    #[test]
    fn test_sequencer_runtime_config_defaults_l1_fee_rate_source() {
        let config: SequencerRuntimeConfig = toml::from_str(
            r#"
            [sequencer]
            ol_block_time_ms = 3_000

            [fee_model]
            prover_fee_per_gas_wei = 15
            da_overhead_multiplier_bps = 10_000
            ol_overhead_wei = 0
            "#,
        )
        .expect("sequencer runtime config should parse");

        assert_eq!(
            config.fee_model.l1_fee_rate_source(),
            L1FeeRateSourceConfig::BtcioWriter
        );
    }

    #[test]
    fn test_sequencer_runtime_config_requires_fee_model_fields() {
        let error = toml::from_str::<SequencerRuntimeConfig>(
            r#"
            [sequencer]
            ol_block_time_ms = 3_000

            [fee_model]
            da_overhead_multiplier_bps = 10_000
            ol_overhead_wei = 0
            "#,
        )
        .expect_err("missing prover fee must fail");

        assert!(
            error.to_string().contains("prover_fee_per_gas_wei"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn test_writer_config_loads_mempool_policy() {
        let config: WriterConfig = toml::from_str(
            r#"
            write_poll_dur_ms = 200
            fee_policy = "mempool"
            mempool_base_url = "https://mempool.space/signet"
            reveal_amount = 100
            bundle_interval_ms = 1_000
            "#,
        )
        .expect("writer config should parse");

        assert_eq!(
            config.l1_fee_policy_config.fee_policy(),
            &FeePolicy::MempoolExplorer {
                policy: MempoolExplorerFeePolicy::Fastest,
                mempool_base_url: "https://mempool.space/signet".to_string(),
                fallback_conf_target: 1,
            }
        );
    }

    #[test]
    fn test_writer_config_loads_specific_mempool_policy() {
        let config: WriterConfig = toml::from_str(
            r#"
            write_poll_dur_ms = 200
            fee_policy = "mempool"
            mempool_fee_policy = "economy"
            mempool_base_url = "https://mempool.space/signet"
            reveal_amount = 100
            bundle_interval_ms = 1_000
            "#,
        )
        .expect("writer config should parse");

        assert_eq!(
            config.l1_fee_policy_config.fee_policy(),
            &FeePolicy::MempoolExplorer {
                policy: MempoolExplorerFeePolicy::Economy,
                mempool_base_url: "https://mempool.space/signet".to_string(),
                fallback_conf_target: 1,
            }
        );
    }

    #[test]
    fn test_writer_config_rejects_mempool_policy_without_base_url() {
        let error = toml::from_str::<WriterConfig>(
            r#"
            write_poll_dur_ms = 200
            fee_policy = "mempool"
            reveal_amount = 100
            bundle_interval_ms = 1_000
            "#,
        )
        .expect_err("writer config should reject mempool policy without base URL");

        assert!(
            error.to_string().contains("mempool_base_url"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn test_writer_config_loads_bitcoind_conf_target() {
        let config: WriterConfig = toml::from_str(
            r#"
            write_poll_dur_ms = 200
            fee_policy = "bitcoind"
            bitcoind_conf_target = 6
            reveal_amount = 100
            bundle_interval_ms = 1_000
            "#,
        )
        .expect("writer config should parse");

        assert_eq!(
            config.l1_fee_policy_config.fee_policy(),
            &FeePolicy::BitcoinD { conf_target: 6 }
        );
    }

    #[test]
    fn test_writer_config_loads_fixed_sub_sat_fee_rate() {
        let config: WriterConfig = toml::from_str(
            r#"
            write_poll_dur_ms = 200
            fee_policy = "fixed"
            fixed_fee_rate = 0.5
            reveal_amount = 100
            bundle_interval_ms = 1_000
            "#,
        )
        .expect("writer config should parse");

        assert_eq!(
            config.l1_fee_policy_config.fee_policy(),
            &FeePolicy::Fixed {
                fee_rate: FeeRate::from_sat_per_kwu(125),
            }
        );
    }

    #[test]
    fn test_writer_config_serializes_bitcoind_conf_target() {
        let config = WriterConfig {
            write_poll_dur_ms: 200,
            reveal_amount: 100,
            bundle_interval_ms: 1_000,
            l1_fee_policy_config: L1FeePolicyConfig::new(FeePolicy::BitcoinD { conf_target: 6 }),
            fee_bumping: Default::default(),
        };

        let toml = toml::to_string(&config).expect("writer config should serialize");

        assert!(toml.contains("fee_policy = \"bitcoind\""));
        assert!(toml.contains("bitcoind_conf_target = 6"));
    }

    #[test]
    fn test_writer_config_serializes_fixed_fee_rate() {
        let config = WriterConfig {
            write_poll_dur_ms: 200,
            reveal_amount: 100,
            bundle_interval_ms: 1_000,
            l1_fee_policy_config: L1FeePolicyConfig::new(FeePolicy::Fixed {
                fee_rate: FeeRate::from_sat_per_kwu(125),
            }),
            fee_bumping: FeeBumpingConfig::default(),
        };

        let toml = toml::to_string(&config).expect("writer config should serialize");

        assert!(toml.contains("fee_policy = \"fixed\""));
        assert!(toml.contains("fixed_fee_rate = 0.5"));
    }

    #[test]
    fn test_writer_config_defaults_fee_bumping_parameters() {
        let config: WriterConfig = toml::from_str(
            r#"
            write_poll_dur_ms = 200
            fee_policy = "bitcoind"
            reveal_amount = 100
            bundle_interval_ms = 1_000
            "#,
        )
        .expect("writer config should parse");

        assert_eq!(config.fee_bumping.check_interval_ms.get(), 30_000);
        assert_eq!(config.fee_bumping.min_age_blocks.get(), 2);
        assert_eq!(config.fee_bumping.max_attempts.get(), 5);
        assert_eq!(config.fee_bumping.multiplier_bps, 12_500);
        assert_eq!(config.fee_bumping.min_fee_rate_delta_sat_vb.get(), 1);
        assert_eq!(config.fee_bumping.max_fee_rate_sat_vb.get(), 1_000);
    }

    #[test]
    fn test_writer_config_accepts_fee_bumping_overrides() {
        let config = toml::from_str::<WriterConfig>(
            r#"
            write_poll_dur_ms = 200
            fee_policy = "bitcoind"
            reveal_amount = 100
            bundle_interval_ms = 1_000

            [fee_bumping]
            check_interval_ms = 10_000
            min_age_blocks = 3
            max_attempts = 4
            multiplier_bps = 15_000
            min_fee_rate_delta_sat_vb = 2
            max_fee_rate_sat_vb = 500
            "#,
        )
        .expect("writer config should accept fee bumping overrides");

        assert_eq!(config.fee_bumping.check_interval_ms.get(), 10_000);
        assert_eq!(config.fee_bumping.min_age_blocks.get(), 3);
        assert_eq!(config.fee_bumping.max_attempts.get(), 4);
        assert_eq!(config.fee_bumping.multiplier_bps, 15_000);
        assert_eq!(config.fee_bumping.min_fee_rate_delta_sat_vb.get(), 2);
        assert_eq!(config.fee_bumping.max_fee_rate_sat_vb.get(), 500);
    }

    /// A `policy` key is what an operator config written against the earlier optional design
    /// carries. Fee bumping is unconditional now, so the key must be rejected loudly rather than
    /// silently ignored: `policy = "disabled"` reads as "off" and is not.
    #[test]
    fn test_writer_config_rejects_legacy_fee_bumping_policy_key() {
        let error = toml::from_str::<WriterConfig>(
            r#"
            write_poll_dur_ms = 200
            fee_policy = "bitcoind"
            reveal_amount = 100
            bundle_interval_ms = 1_000

            [fee_bumping]
            policy = "disabled"
            "#,
        )
        .expect_err("fee bumping config should reject the removed policy key");

        assert!(
            error.to_string().contains("policy"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn test_writer_config_rejects_fee_bumping_multiplier_below_one_hundred_percent() {
        let error = toml::from_str::<WriterConfig>(
            r#"
            write_poll_dur_ms = 200
            fee_policy = "bitcoind"
            reveal_amount = 100
            bundle_interval_ms = 1_000

            [fee_bumping]
            multiplier_bps = 9_999
            "#,
        )
        .expect_err("fee bumping config should reject fee-lowering multiplier");

        assert!(
            error.to_string().contains("must be at least 10_000"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn test_writer_config_rejects_zero_fee_bumping_nonzero_fields() {
        for field in [
            "check_interval_ms",
            "min_age_blocks",
            "max_attempts",
            "min_fee_rate_delta_sat_vb",
            "max_fee_rate_sat_vb",
        ] {
            let toml = format!(
                r#"
                write_poll_dur_ms = 200
                fee_policy = "bitcoind"
                reveal_amount = 100
                bundle_interval_ms = 1_000

                [fee_bumping]
                {field} = 0
                "#
            );

            toml::from_str::<WriterConfig>(&toml)
                .expect_err("fee bumping config should reject zero nonzero fields");
        }
    }
}
