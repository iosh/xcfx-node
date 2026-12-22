//! Typed startup input shared by embedded and network entry points.

use std::{
  num::{NonZeroU64, NonZeroUsize},
  time::Duration,
};

use cfx_types::U256;
use reqwest::Url;
use thiserror::Error;

use crate::signing::AccountSource;
use xcfx_fork::{base::ForkEpoch, service::ForkCacheConfig};
use xcfx_rpc_client::HttpRpcConfig;

/// Scheduling uses monotonic time, independently of block timestamp controls.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MiningMode {
  /// Produces blocks after successful writes until their effects are visible.
  #[default]
  Auto,
  /// Produces blocks only when explicitly requested.
  Manual,
  /// Produces blocks on a nonzero monotonic interval.
  Interval(Duration),
}

/// Color policy for this instance's stderr runtime logs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LogColor {
  /// Uses color on an interactive terminal, unless CI, NO_COLOR or TERM=dumb disables it.
  #[default]
  Auto,
  /// Enables color even in CI, redirected output or NO_COLOR environments.
  Always,
  /// Disables all color and text effects.
  Never,
}

/// Signing sources and the initial balance assigned to each address in each Space.
/// Secret-bearing configuration deliberately has no `Debug` or serialization impl.
pub struct AccountConfig {
  /// Keys to make available in both spaces.
  pub source: AccountSource,
  /// Initial balance in Drip for each configured account in each space.
  pub balance: U256,
}

impl Default for AccountConfig {
  fn default() -> Self {
    Self {
      source: AccountSource::default(),
      balance: U256::from(10_000) * U256::exp10(18),
    }
  }
}

/// Parsed remote endpoints and policies. Formatting must not expose URL credentials.
pub struct ForkOptions {
  /// Core HTTP(S) endpoint for the source network.
  pub core_url: Url,
  /// eSpace HTTP(S) endpoint for the same source network.
  pub espace_url: Url,
  /// Remote epoch to resolve into a fixed baseline at startup.
  pub epoch: ForkEpoch,
  /// Timeout and retry policy shared by both endpoints.
  pub http: HttpRpcConfig,
  /// Retention limits for successfully fetched remote data.
  pub cache: ForkCacheConfig,
  /// Source network's Core epochs per consensus era, used to align checkpoints.
  /// `None` defaults to Conflux's standard era length (`20000`).
  /// Set explicitly when forking a network with a custom era length.
  /// The remote checkpoint must be aligned with the resolved length.
  pub era_epoch_count: Option<NonZeroU64>,
}

impl ForkOptions {
  /// Uses the latest executed epoch and the core defaults for HTTP and caching.
  /// Endpoint and source-network constraints are checked during node startup.
  pub fn new(core_url: Url, espace_url: Url) -> Self {
    Self {
      core_url,
      espace_url,
      epoch: ForkEpoch::LatestState,
      http: HttpRpcConfig::default(),
      cache: ForkCacheConfig::default(),
      era_epoch_count: None,
    }
  }

  fn validate(&self) -> Result<(), ConfigError> {
    validate_fork_endpoints(&self.core_url, &self.espace_url)
      .map_err(|field| ConfigError::InvalidForkEndpoint { field })
  }
}

pub(crate) fn validate_fork_endpoints(
  core_url: &Url,
  espace_url: &Url,
) -> Result<(), &'static str> {
  for (field, url) in [("core_url", core_url), ("espace_url", espace_url)] {
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
      return Err(field);
    }
  }
  Ok(())
}

/// Parsed instance configuration. Transport listeners have their own configuration.
/// Chain IDs remain optional so startup can distinguish overrides from defaults.
///
/// Start from [`Self::default`] and change the fields needed by the caller.
/// Omitted identities are resolved by startup using the local defaults or the
/// selected fork's source identity.
pub struct NodeConfig {
  /// Optional Core transaction chain ID override.
  pub chain_id: Option<u32>,
  /// Optional eSpace transaction chain ID override.
  pub espace_chain_id: Option<u32>,
  /// Optional Core address-network ID override.
  pub network_id: Option<u64>,
  /// Signing sources and initial balances.
  pub accounts: AccountConfig,
  /// Initial block-production mode.
  pub mining: MiningMode,
  /// Epochs behind `latest_state` for local confirmation, independent of consensus risk.
  /// Must not exceed `finalized_depth`. Zero adds no confirmation delay; the initial baseline
  /// and finalized lower bound still apply.
  pub confirmed_depth: u64,
  /// Epochs behind `latest_state` for local finality, independent of PoS decisions.
  /// Zero adds no finality delay; the baseline and monotonicity still apply.
  pub finalized_depth: u64,
  /// Fixed remote baseline; `None` starts a local genesis.
  pub fork: Option<ForkOptions>,
  /// Maximum number of transactions retained in the local pool.
  pub max_transactions: usize,
  /// Maximum number of pending persistent state controls.
  pub max_state_controls: usize,
  /// Recent queryable epochs whose executable states are retained. None keeps all.
  /// Execution anchors and saved checkpoints retain their required states separately.
  pub state_history_limit: Option<NonZeroUsize>,
  /// Startup state loading and file output.
  pub state_file: Option<crate::StateFileConfig>,
  /// Idle time before a polling filter may be reclaimed.
  pub filter_idle_timeout: Duration,
  /// Enables this instance's runtime logs on stderr. Disabled by default.
  pub logging: bool,
  /// Color policy resolved when runtime logging starts. Defaults to automatic detection.
  pub log_color: LogColor,
  /// Optional runtime log label. None or an empty label omits the prefix.
  pub log_label: Option<String>,
}

impl Default for NodeConfig {
  fn default() -> Self {
    Self {
      chain_id: None,
      espace_chain_id: None,
      network_id: None,
      accounts: AccountConfig::default(),
      mining: MiningMode::default(),
      confirmed_depth: 32,
      finalized_depth: 64,
      fork: None,
      max_transactions: 4_096,
      max_state_controls: 4_096,
      state_history_limit: NonZeroUsize::new(4_096),
      state_file: None,
      filter_idle_timeout: Duration::from_secs(300),
      logging: false,
      log_color: LogColor::default(),
      log_label: None,
    }
  }
}

impl NodeConfig {
  /// Checks local constraints before allocating network or execution resources.
  /// Fork identity and state-dependent funding checks follow remote loading.
  pub(crate) fn validate(&self) -> Result<(), ConfigError> {
    if matches!(self.mining, MiningMode::Interval(interval) if interval.is_zero()) {
      return Err(ConfigError::ZeroMiningInterval);
    }
    if self.confirmed_depth > self.finalized_depth {
      return Err(ConfigError::ConfirmedDepthExceedsFinalized);
    }
    if let Some(fork) = &self.fork {
      fork.validate()?;
    }
    if let Some(state) = &self.state_file {
      state.validate().map_err(ConfigError::StateFile)?;
    }
    Ok(())
  }
}

/// Startup configuration failures, independent of any RPC or N-API error format.
#[derive(Debug, Error)]
pub(crate) enum ConfigError {
  #[error("state file: {0}")]
  StateFile(&'static str),
  #[error("mining interval must be greater than zero")]
  ZeroMiningInterval,
  #[error("confirmed depth must not exceed finalized depth")]
  ConfirmedDepthExceedsFinalized,
  #[error("fork {field} must be an HTTP or HTTPS endpoint with a host")]
  InvalidForkEndpoint { field: &'static str },
}
