//! JavaScript startup options and their conversion to the core configuration.

use std::{
  num::{NonZeroU64, NonZeroUsize},
  path::PathBuf,
  time::Duration,
};

use cfx_types::U256;
use napi_derive::napi;
use xcfx_node::{
  AccountConfig, AccountSource, DerivationPathPrefix, ForkEpoch, ForkOptions, LogColor, MiningMode,
  MnemonicAccountConfig, MnemonicPhrase, NodeConfig, StateFileConfig,
};

use crate::error::{NativeResult, invalid_config};

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

pub(crate) fn non_negative_u64(value: f64, field: &str) -> NativeResult<u64> {
  if !value.is_finite() || value.fract() != 0.0 || !(0.0..=MAX_SAFE_INTEGER).contains(&value) {
    return Err(invalid_config(field, "expected a nonnegative safe integer"));
  }
  Ok(value as u64)
}

pub(crate) fn non_negative_u32(value: f64, field: &str) -> NativeResult<u32> {
  let value = non_negative_u64(value, field)?;
  u32::try_from(value).map_err(|_| invalid_config(field, "expected an integer in 0..4294967295"))
}

pub(crate) fn non_negative_usize(value: f64, field: &str) -> NativeResult<usize> {
  let value = non_negative_u64(value, field)?;
  usize::try_from(value).map_err(|_| invalid_config(field, "exceeds the supported integer range"))
}

/// Startup settings. Omitted values use the Rust node's defaults.
/// Numeric settings must be nonnegative safe integers.
/// Balances use decimal Drip strings.
/// Unknown properties are ignored without reading their values.
#[napi(object, object_to_js = false)]
#[derive(Default)]
pub struct NativeNodeOptions {
  pub chain_id: Option<f64>,
  pub espace_chain_id: Option<f64>,
  pub network_id: Option<f64>,
  pub accounts: Option<NativeAccountOptions>,
  pub mining: Option<NativeMiningMode>,
  pub confirmed_depth: Option<f64>,
  pub finalized_depth: Option<f64>,
  pub fork: Option<NativeForkOptions>,
  pub max_transactions: Option<f64>,
  pub max_state_controls: Option<f64>,
  /// Recent queryable epochs whose states are retained; defaults to 4096. Zero keeps all.
  /// Execution dependencies and saved snapshots retain additional states as needed.
  pub state_history_limit: Option<f64>,
  /// Load when present and save to the same path.
  pub state: Option<String>,
  pub load_state: Option<String>,
  pub dump_state: Option<String>,
  /// Zero disables periodic saves. Omit to use the core default.
  pub state_interval_ms: Option<f64>,
  /// Save all available historical state versions instead of only the active recovery window.
  pub preserve_historical_states: Option<bool>,
  pub filter_idle_timeout_ms: Option<f64>,
  /// Enables this instance's runtime logs on stderr.
  pub logging: Option<bool>,
  /// Runtime log color policy; defaults to auto when omitted.
  pub log_color: Option<NativeLogColor>,
  /// Runtime log label. No prefix when omitted or empty.
  pub log_label: Option<String>,
}

/// Runtime log colors and text effects, resolved independently for each instance.
#[napi(string_enum = "lowercase")]
pub enum NativeLogColor {
  Auto,
  Always,
  Never,
}

/// Private keys are mutually exclusive with mnemonic derivation settings.
#[napi(object, object_to_js = false)]
#[derive(Default)]
pub struct NativeAccountOptions {
  pub private_keys: Option<Vec<String>>,
  pub mnemonic: Option<String>,
  /// Number of accounts to derive. Zero is allowed.
  pub count: Option<f64>,
  pub derivation_path: Option<String>,
  /// Decimal Drip assigned to each account in each Space.
  pub balance: Option<String>,
}

/// Block production scheduling, independent of block timestamp controls.
#[napi(discriminant = "mode", discriminant_case = "camelCase")]
#[derive(Clone)]
pub enum NativeMiningMode {
  Auto {},
  Manual {},
  Interval { interval_ms: f64 },
}

/// Endpoints and policies for one fixed remote baseline.
#[napi(object, object_to_js = false)]
pub struct NativeForkOptions {
  pub core_url: String,
  pub espace_url: String,
  /// Defaults to latest_state when omitted.
  pub epoch: Option<f64>,
  pub http: Option<NativeHttpRpcOptions>,
  pub cache: Option<NativeForkCacheOptions>,
  pub era_epoch_count: Option<f64>,
}

/// HTTP policy shared by both fork endpoints. Times are integer milliseconds.
#[napi(object, object_to_js = false)]
pub struct NativeHttpRpcOptions {
  pub request_timeout_ms: Option<f64>,
  pub max_retries: Option<f64>,
  pub retry_backoff_ms: Option<f64>,
}

/// Retained remote data limits. Zero in either field disables caching.
#[napi(object, object_to_js = false)]
pub struct NativeForkCacheOptions {
  pub max_entries: Option<f64>,
  pub max_data_bytes: Option<f64>,
}

impl NativeNodeOptions {
  pub(crate) fn into_config(
    self,
    default_private_keys: Option<Vec<String>>,
  ) -> NativeResult<NodeConfig> {
    let mut config = NodeConfig::default();
    if let Some(value) = self.chain_id {
      config.chain_id = Some(non_negative_u32(value, "chainId")?);
    }
    if let Some(value) = self.espace_chain_id {
      config.espace_chain_id = Some(non_negative_u32(value, "espaceChainId")?);
    }
    if let Some(value) = self.network_id {
      config.network_id = Some(non_negative_u64(value, "networkId")?);
    }
    config.accounts = account_config(self.accounts.unwrap_or_default(), default_private_keys)?;
    if let Some(mining) = self.mining {
      config.mining = match mining {
        NativeMiningMode::Auto {} => MiningMode::Auto,
        NativeMiningMode::Manual {} => MiningMode::Manual,
        NativeMiningMode::Interval { interval_ms } => MiningMode::Interval(Duration::from_millis(
          non_negative_u64(interval_ms, "mining.intervalMs")?,
        )),
      };
    }
    if let Some(value) = self.confirmed_depth {
      config.confirmed_depth = non_negative_u64(value, "confirmedDepth")?;
    }
    if let Some(value) = self.finalized_depth {
      config.finalized_depth = non_negative_u64(value, "finalizedDepth")?;
    }
    if let Some(fork) = self.fork {
      config.fork = Some(fork_config(fork)?);
    }
    if let Some(value) = self.max_transactions {
      config.max_transactions = non_negative_usize(value, "maxTransactions")?;
    }
    if let Some(value) = self.max_state_controls {
      config.max_state_controls = non_negative_usize(value, "maxStateControls")?;
    }
    if let Some(value) = self.state_history_limit {
      config.state_history_limit =
        NonZeroUsize::new(non_negative_usize(value, "stateHistoryLimit")?);
    }
    if self.state.is_some() && (self.load_state.is_some() || self.dump_state.is_some()) {
      return Err(invalid_config(
        "state",
        "conflicts with loadState and dumpState",
      ));
    }
    for (field, path) in [
      ("state", self.state.as_ref()),
      ("loadState", self.load_state.as_ref()),
      ("dumpState", self.dump_state.as_ref()),
    ] {
      if path.is_some_and(String::is_empty) {
        return Err(invalid_config(field, "expected a nonempty path"));
      }
    }
    let load_if_exists = self.state.is_some();
    let load_path = self.state.clone().or(self.load_state).map(PathBuf::from);
    let dump_path = self.state.or(self.dump_state).map(PathBuf::from);
    let dump_interval = self
      .state_interval_ms
      .map(|value| non_negative_u64(value, "stateIntervalMs").map(Duration::from_millis))
      .transpose()?;
    if dump_interval.is_some() && dump_path.is_none() {
      return Err(invalid_config(
        "stateIntervalMs",
        "requires state or dumpState",
      ));
    }
    if load_path.is_some() || dump_path.is_some() || self.preserve_historical_states.is_some() {
      config.state_file = Some(StateFileConfig {
        load_path,
        dump_path,
        load_if_exists,
        dump_interval,
        preserve_historical_states: self.preserve_historical_states.unwrap_or_default(),
      });
    }
    if let Some(value) = self.filter_idle_timeout_ms {
      config.filter_idle_timeout =
        Duration::from_millis(non_negative_u64(value, "filterIdleTimeoutMs")?);
    }
    if let Some(value) = self.logging {
      config.logging = value;
    }
    if let Some(color) = self.log_color {
      config.log_color = match color {
        NativeLogColor::Auto => LogColor::Auto,
        NativeLogColor::Always => LogColor::Always,
        NativeLogColor::Never => LogColor::Never,
      };
    }
    config.log_label = self.log_label;
    Ok(config)
  }
}

fn account_config(
  options: NativeAccountOptions,
  default_private_keys: Option<Vec<String>>,
) -> NativeResult<AccountConfig> {
  let mut config = AccountConfig::default();
  config.source = match (
    options.private_keys,
    options.mnemonic,
    options.count,
    options.derivation_path,
  ) {
    (keys, None, None, None) => match keys.or(default_private_keys) {
      Some(keys) => AccountSource::parse_private_keys(keys)
        .map_err(|error| invalid_config("accounts.privateKeys", &error.to_string()))?,
      None => config.source,
    },
    (None, mnemonic, count, path) => {
      let mut accounts = MnemonicAccountConfig::default();
      if let Some(value) = mnemonic {
        accounts.phrase = Some(
          value
            .parse::<MnemonicPhrase>()
            .map_err(|error| invalid_config("accounts.mnemonic", &error.to_string()))?,
        );
      }
      if let Some(value) = count {
        accounts.count = non_negative_u32(value, "accounts.count")?;
      }
      if let Some(value) = path {
        accounts.derivation_path_prefix = value
          .parse::<DerivationPathPrefix>()
          .map_err(|error| invalid_config("accounts.derivationPath", &error.to_string()))?;
      }
      AccountSource::Mnemonic(accounts)
    }
    _ => {
      return Err(invalid_config(
        "accounts",
        "privateKeys cannot be combined with mnemonic, count, or derivationPath",
      ));
    }
  };
  if let Some(value) = options.balance {
    if value.is_empty() {
      return Err(invalid_config(
        "accounts.balance",
        "expected a nonempty decimal Drip string",
      ));
    }
    config.balance = U256::from_dec_str(&value).map_err(|_| {
      invalid_config(
        "accounts.balance",
        "expected decimal Drip within the U256 range",
      )
    })?;
  }
  Ok(config)
}

fn fork_config(options: NativeForkOptions) -> NativeResult<ForkOptions> {
  let core_url = options
    .core_url
    .parse()
    .map_err(|_| invalid_config("fork.coreUrl", "expected a valid URL"))?;
  let espace_url = options
    .espace_url
    .parse()
    .map_err(|_| invalid_config("fork.espaceUrl", "expected a valid URL"))?;
  let mut config = ForkOptions::new(core_url, espace_url);
  if let Some(value) = options.epoch {
    config.epoch = ForkEpoch::Number(non_negative_u64(value, "fork.epoch")?);
  }
  if let Some(http) = options.http {
    if let Some(value) = http.request_timeout_ms {
      config.http.request_timeout =
        Duration::from_millis(non_negative_u64(value, "fork.http.requestTimeoutMs")?);
    }
    if let Some(value) = http.max_retries {
      config.http.max_retries = non_negative_u32(value, "fork.http.maxRetries")?;
    }
    if let Some(value) = http.retry_backoff_ms {
      config.http.retry_backoff_ms = non_negative_u64(value, "fork.http.retryBackoffMs")?;
    }
  }
  if let Some(cache) = options.cache {
    if let Some(value) = cache.max_entries {
      config.cache.max_entries = non_negative_usize(value, "fork.cache.maxEntries")?;
    }
    if let Some(value) = cache.max_data_bytes {
      config.cache.max_data_bytes = non_negative_usize(value, "fork.cache.maxDataBytes")?;
    }
  }
  if let Some(value) = options.era_epoch_count {
    let count = non_negative_u64(value, "fork.eraEpochCount")?;
    config.era_epoch_count = Some(
      NonZeroU64::new(count)
        .ok_or_else(|| invalid_config("fork.eraEpochCount", "must be greater than zero"))?,
    );
  }
  Ok(config)
}
