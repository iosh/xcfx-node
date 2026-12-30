//! Local Conflux development node engine and state persistence.

mod block_producer;
mod chain;
mod config;
mod execution;
mod genesis;
pub mod logs;
mod mpt;
mod node;
mod pos;
mod production_environment;
mod rewards;
mod runtime;
mod signing;
mod state;
mod state_file;
mod state_overlay;
mod transaction_pool;
mod transaction_selector;

/// Read-only chain views and block/transaction/receipt/trace query results.
pub mod query {
  pub use crate::block_producer::RuntimeBlock;
  pub use crate::chain::{
    EpochRecord, EspaceBlockView, EspaceReceiptRef, EspaceTransactionRef, EspaceTransactionView,
    MinedBlockView, MinedTransactionView, SettledRewardView, TransactionReceiptView,
  };
  pub use crate::node::NodeMetadata;
  pub use crate::rewards::{BlockReward, SettledEpochReward};
  pub use crate::runtime::{
    CheckpointInfo, CoreBlock, CoreBlockQueryError, CoreBlockRewards, CoreBlockRewardsError,
    CoreBlockSelector, CoreBlockTrace, CoreDebugTransactions, CoreEpochReceipts, CoreEpochTrace,
    CoreReceipt, CoreTransaction, EspaceBlock, EspaceBlockReceipts, EspaceReceipt,
    EspaceTransaction, GethBlockTraceEntry, GethTracer, RuntimeTraceError,
  };
}

/// Transaction pool inspection snapshots and query scopes.
pub mod pool {
  pub use crate::runtime::{
    AccountPoolTransactions, CorePoolStatus, PoolAccountInfo, PoolContent, PoolDrop,
    PoolDropReason, PoolQueryScope, PoolTransactionCounts, PoolTransactionInfo,
    PoolTransactionStatus, QueuedReason,
  };
}

/// Local reorg inputs, chain-change diffs, and error types.
pub mod reorg {
  pub use crate::chain::GraphError;
  pub use crate::node::ReorgExecutionError;
  pub use crate::runtime::{
    BlockTransactionInput, ChainChange, ChainChangeReason, EpochHistoryChange, ReorgError,
  };
}

/// Low-level IO runtime, batched execution, cancellation, and ordered event hooks for protocol hosts.
pub mod host {
  pub use crate::node::{
    BatchResult, CallId, Cancellation, MessageId, MiningCause, NodeEvent, NodeEvents, NodeRequest,
    NodeTask, Observation, ObservationRequest,
  };
  pub use crate::runtime::RuntimeCommitOutcome;
}

pub use config::{AccountConfig, ForkOptions, LogColor, MiningMode, NodeConfig};
pub use node::{
  ForkInfo, InvalidMiningInterval, MineRequest, MineTiming, MiningError, MiningOutcome, NodeCall,
  NodeError, NodeHandle, NodeInfo, NodeService, NodeStartError, NodeStatus, ProductionInfo,
  RequestError, ResetError, ResetForkRequest, StateControlError,
};
pub use production_environment::ProductionTimeError;
pub use runtime::{
  BlockPreparationError, ChainInfo, CheckpointId, CoreEpochQueryError, CoreStorageRootError,
  EpochSelector, EspaceBlockSelector, FeeQueryError, NodeLimits, RuntimeBlockProductionError,
  RuntimeSimulationError, RuntimeTransactionError, StateQueryError, StateSelectionError,
  StateSelector, StateUnavailable,
};
pub use signing::{
  AccountConfigError, AccountSource, DerivationPathPrefix, MessageSigningError,
  MnemonicAccountConfig, MnemonicPhrase, SigningKeyConflict,
};
pub use state::{StateError, StateResult};
pub use state_file::{StateDumpError, StateFileConfig, StateLoadError};
pub use state_overlay::{StateControlPreparationError, StateControlValidationError};
pub use xcfx_execution::chain_spec::ChainIds;
pub use xcfx_execution::transaction_request::TransactionRequest;
pub use xcfx_fork::{base::ForkEpoch, service::ForkCacheConfig};
pub use xcfx_rpc_client::HttpRpcConfig;

/// Identifies the Rust product code included in the current build.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuildInfo {
  /// Version of the `@xcfx/node` package included in the build.
  pub version: &'static str,
  /// Upstream Conflux protocol baseline version included in the build.
  pub conflux_version: &'static str,
  /// Rust target triple used to compile the crate.
  pub target: &'static str,
}

/// Returns deterministic metadata for the current Rust build.
#[must_use]
pub const fn build_info() -> BuildInfo {
  BuildInfo {
    version: env!("XCFX_NODE_VERSION"),
    conflux_version: env!("XCFX_NODE_CONFLUX_VERSION"),
    target: env!("XCFX_NODE_BUILD_TARGET"),
  }
}

#[cfg(test)]
mod tests {
  use super::build_info;

  #[test]
  fn reports_build_info() {
    let info = build_info();
    assert!(!info.version.is_empty());
    assert!(!info.conflux_version.is_empty());
    assert!(info.target.starts_with(std::env::consts::ARCH));
  }
}
