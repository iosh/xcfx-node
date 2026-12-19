//! Local Conflux development node runtime, state persistence, and Core/eSpace RPC servers.

mod block_producer;
mod chain;
mod chain_spec;
mod config;
mod execution;
mod fee_history;
mod fork;
mod genesis;
mod logs;
mod mpt;
mod native_state;
mod node;
mod pos;
mod production_environment;
mod rewards;
mod rpc;
mod rpc_client;
mod runtime;
mod runtime_transaction;
mod server;
mod signing;
mod state;
mod state_file;
mod state_overlay;
mod tracing;
mod transaction_ingress;
mod transaction_pool;
mod transaction_request;
mod transaction_selector;
mod virtual_execution;

pub use chain_spec::ChainIds;
pub use config::{AccountConfig, ForkOptions, LogColor, MiningMode, NodeConfig};
pub use fork::{ForkCacheConfig, ForkEpoch};
pub use node::{ForkInfo, NodeError, NodeInfo, ProductionInfo, RequestError};
pub use rpc::{Connection, ConnectionHandle, NodeStartError, RpcService};
pub use rpc_client::HttpRpcConfig;
pub use runtime::{ChainInfo, NodeLimits};
pub use server::{Cors, EndpointUrls, ListenError, ListenOptions, Listener, ListenerUrls};
pub use signing::{
  AccountConfigError, AccountSource, DerivationPathPrefix, MnemonicAccountConfig, MnemonicPhrase,
  SigningKeyConflict,
};
pub use state_file::{StateDumpError, StateFileConfig, StateLoadError};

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
