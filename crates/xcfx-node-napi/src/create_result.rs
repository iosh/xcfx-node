//! Creation output and its preparation before native ownership is transferred.

use cfx_addr::{EncodingOptions, Network, cfx_addr_encode};
use cfx_types::U256;
use napi_derive::napi;
use xcfx_node::{ForkOptions, MiningMode, NodeInfo};

use crate::{node::NativeNode, options::NativeMiningMode};

/// A fully created node and its effective creation settings.
/// Network IDs, fork positions and the initial Drip balance are decimal strings.
/// Later controls do not change the creation values.
#[napi(object, object_from_js = false)]
pub struct NativeCreateNodeResult {
  pub instance_id: String,
  pub chain_id: u32,
  pub espace_chain_id: u32,
  pub network_id: String,
  pub core_accounts: Vec<String>,
  pub espace_accounts: Vec<String>,
  /// Decimal Drip assigned to each startup account in each Space.
  /// Omitted when initial funding was skipped because a state file was loaded.
  pub initial_account_balance: Option<String>,
  pub mining: NativeMiningMode,
  pub fork: Option<NativeForkInfo>,
  // Transfer the resource only after converting the creation data to JavaScript.
  pub node: NativeNode,
}

/// Conversion completes while startup can still await service cleanup on failure.
pub(crate) struct CreationData {
  instance_id: String,
  chain_id: u32,
  espace_chain_id: u32,
  network_id: String,
  core_accounts: Vec<String>,
  espace_accounts: Vec<String>,
  initial_account_balance: Option<String>,
  mining: NativeMiningMode,
  fork: Option<NativeForkInfo>,
}

impl NativeCreateNodeResult {
  pub(crate) fn new(node: NativeNode, data: CreationData) -> Self {
    let CreationData {
      instance_id,
      chain_id,
      espace_chain_id,
      network_id,
      core_accounts,
      espace_accounts,
      initial_account_balance,
      mining,
      fork,
    } = data;
    Self {
      instance_id,
      chain_id,
      espace_chain_id,
      network_id,
      core_accounts,
      espace_accounts,
      initial_account_balance,
      mining,
      fork,
      node,
    }
  }
}

/// Remote source identity before local overrides, with the fixed baseline position.
#[napi(object, object_from_js = false)]
pub struct NativeForkInfo {
  /// Endpoint origins omit user information, paths, query strings, and fragments.
  /// Omitted when restoring a forked state file offline without remote endpoints.
  pub core_origin: Option<String>,
  pub espace_origin: Option<String>,
  pub chain_id: u32,
  pub espace_chain_id: u32,
  pub network_id: String,
  pub genesis_hash: String,
  pub epoch_height: String,
  pub pivot_hash: String,
  pub core_block_number: String,
}

pub(crate) struct ForkOrigins {
  core: String,
  espace: String,
}

impl From<&ForkOptions> for ForkOrigins {
  fn from(fork: &ForkOptions) -> Self {
    Self {
      core: fork.core_url.origin().ascii_serialization(),
      espace: fork.espace_url.origin().ascii_serialization(),
    }
  }
}

impl CreationData {
  pub(crate) fn new(
    info: NodeInfo,
    initial_account_balance: U256,
    fork_origins: Option<ForkOrigins>,
  ) -> Self {
    let ids = info.chain_ids();
    let network = match ids.network_id {
      1 => Network::Test,
      1029 => Network::Main,
      value => Network::Id(value),
    };
    let core_accounts = info
      .core_accounts()
      .iter()
      .map(|address| {
        cfx_addr_encode(address.as_bytes(), network, EncodingOptions::Simple)
          .expect("a 20-byte account and canonical network must encode as a Core address")
      })
      .collect();
    Self {
      instance_id: format!("{:#x}", info.instance_id()),
      chain_id: ids.chain_id,
      espace_chain_id: ids.espace_chain_id,
      network_id: ids.network_id.to_string(),
      core_accounts,
      espace_accounts: info
        .espace_accounts()
        .iter()
        .map(|address| format!("{address:#x}"))
        .collect(),
      initial_account_balance: (!info.loaded_from_state_file())
        .then(|| initial_account_balance.to_string()),
      mining: match info.mining_mode() {
        MiningMode::Auto => NativeMiningMode::Auto {},
        MiningMode::Manual => NativeMiningMode::Manual {},
        MiningMode::Interval(period) => NativeMiningMode::Interval {
          interval_ms: period.as_millis() as f64,
        },
      },
      fork: info.fork().map(|fork| {
        let ids = fork.chain_ids();
        let (core_origin, espace_origin) = match fork_origins {
          Some(origins) => (Some(origins.core), Some(origins.espace)),
          None => (None, None),
        };
        NativeForkInfo {
          core_origin,
          espace_origin,
          chain_id: ids.chain_id,
          espace_chain_id: ids.espace_chain_id,
          network_id: ids.network_id.to_string(),
          genesis_hash: format!("{:#x}", fork.genesis_hash()),
          epoch_height: fork.epoch_height().to_string(),
          pivot_hash: format!("{:#x}", fork.pivot_hash()),
          core_block_number: fork.core_block_number().to_string(),
        }
      }),
    }
  }
}
