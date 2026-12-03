//! Block assembly API for OL.

mod block_assembly;
mod builder;
mod checkpoint_size;
mod command;
mod context;
mod epoch_sealing;
mod error;
mod handle;
mod mempool_provider;
mod resource_state;
mod service;
mod spec;
mod state;
#[cfg(any(test, feature = "test-utils"))]
pub mod test_utils;
#[cfg(test)]
mod tests;
mod types;

pub use builder::BlockasmBuilder;
pub use context::{
    AccumulatorProofGenerator, BlockAssemblyAnchorContext, BlockAssemblyContext,
    BlockAssemblyStateAccess, SequencerPredicateProvider, StaticSequencerPredicateProvider,
};
pub use epoch_sealing::{CadencePolicy, EpochSealingPolicy, FixedSlotSealing, LimitAwareSealing};
pub use error::BlockAssemblyError;
pub use handle::BlockasmHandle;
pub use mempool_provider::{MempoolProvider, MempoolProviderImpl};
#[cfg(test)]
use strata_codec as _;
pub use types::{BlockCompletionData, BlockGenerationConfig, BlockTemplate, FullBlockTemplate};

/// Result type for block assembly operations.
pub type BlockAssemblyResult<T> = Result<T, BlockAssemblyError>;
