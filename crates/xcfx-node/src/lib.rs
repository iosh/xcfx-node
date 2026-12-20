//! Local Conflux development node runtime, state persistence, and Core/eSpace RPC servers.

mod block_producer;
mod chain;
mod config;
mod execution;
mod genesis;
mod logs;
mod mpt;
mod node;
mod pos;
mod production_environment;
mod rewards;
mod rpc;
mod runtime;
mod server;
mod signing;
mod state;
mod state_file;
mod state_overlay;
mod transaction_pool;
mod transaction_selector;

pub use config::{AccountConfig, ForkOptions, LogColor, MiningMode, NodeConfig};
pub use node::{
  ForkInfo, InvalidMiningInterval, MineRequest, MineTiming, MiningError, MiningOutcome, NodeCall,
  NodeError, NodeHandle, NodeInfo, NodeService, NodeStartError, NodeStatus, ProductionInfo,
  RequestError, ResetError, ResetForkRequest, StateControlError,
};
pub use production_environment::ProductionTimeError;
pub use rpc::{Connection, ConnectionHandle, RpcService};
pub use runtime::{
  BlockPreparationError, ChainInfo, CheckpointId, CoreEpochQueryError, CoreStorageRootError,
  EpochSelector, EspaceBlockSelector, FeeQueryError, NodeLimits, RuntimeBlockProductionError,
  RuntimeSimulationError, RuntimeTransactionError, StateQueryError, StateSelectionError,
  StateSelector, StateUnavailable,
};
pub use server::{Cors, EndpointUrls, ListenError, ListenOptions, Listener, ListenerUrls};
pub use signing::{
  AccountConfigError, AccountSource, DerivationPathPrefix, MessageSigningError,
  MnemonicAccountConfig, MnemonicPhrase, SigningKeyConflict,
};
pub use state::StateError;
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
  fn reports_product_and_conflux_versions() {
    let info = build_info();
    assert!(!info.version.is_empty());
    assert!(!info.conflux_version.is_empty());
  }

  #[test]
  fn reports_compilation_identity() {
    let info = build_info();
    assert!(info.target.starts_with(std::env::consts::ARCH));
  }
}
