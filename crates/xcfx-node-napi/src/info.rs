//! JavaScript startup information without retained chain views or credentials.

use cfx_addr::{EncodingOptions, Network, cfx_addr_encode};
use cfx_types::U256;
use napi_derive::napi;
use xcfx_node::{ForkOptions, MiningMode, NodeInfo};

use crate::options::NativeMiningMode;

/// Effective identity, accounts, mining mode, and fork baseline captured at startup.
/// All u64 quantities are decimal strings. Later RPC controls do not change this snapshot.
#[napi(object, object_from_js = false)]
#[derive(Clone)]
pub struct NativeNodeInfo {
  pub instance_id: String,
  pub chain_id: u32,
  pub espace_chain_id: u32,
  pub network_id: String,
  pub core_accounts: Vec<String>,
  pub espace_accounts: Vec<String>,
  /// Decimal Drip assigned to each startup account in each Space.
  pub initial_account_balance: String,
  pub mining: NativeMiningMode,
  pub fork: Option<NativeForkInfo>,
}

/// Remote source identity before local overrides, with the fixed baseline position.
#[napi(object, object_from_js = false)]
#[derive(Clone)]
pub struct NativeForkInfo {
  /// Endpoint origins omit user information, paths, query strings, and fragments.
  pub core_origin: String,
  pub espace_origin: String,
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

impl NativeNodeInfo {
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
      initial_account_balance: initial_account_balance.to_string(),
      mining: match info.mining_mode() {
        MiningMode::Auto => NativeMiningMode::Auto {},
        MiningMode::Manual => NativeMiningMode::Manual {},
        MiningMode::Interval(period) => NativeMiningMode::Interval {
          // Preserve the signed representation used by the native millisecond input.
          interval_ms: period.as_millis() as i64,
        },
      },
      fork: info.fork().map(|fork| {
        let ids = fork.chain_ids();
        let origins = fork_origins.expect("fork startup information must have source endpoints");
        NativeForkInfo {
          core_origin: origins.core,
          espace_origin: origins.espace,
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
