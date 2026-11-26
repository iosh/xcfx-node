//! JavaScript startup options and their conversion to the core configuration.

use std::{
  num::{NonZeroU64, NonZeroUsize},
  time::Duration,
};

use cfx_types::U256;
use napi_derive::napi;
use xcfx_node::{
  AccountConfig, AccountSource, DerivationPathPrefix, ForkEpoch, ForkOptions, LogColor, MiningMode,
  MnemonicAccountConfig, MnemonicPhrase, NodeConfig,
};

use crate::error::{NativeResult, invalid_config};

/// Startup settings. Omitted values use the Rust node's defaults.
/// Numbers use Node-API integer conversion, including truncation and wrapping.
/// Numeric u64 and usize settings use ordinary casts from napi's i64 result.
/// Balances use decimal Drip strings.
/// Unknown properties are ignored without reading their values.
#[napi(object, object_to_js = false)]
#[derive(Default)]
pub struct NativeNodeOptions {
  pub chain_id: Option<u32>,
  pub espace_chain_id: Option<u32>,
  pub network_id: Option<i64>,
  pub accounts: Option<NativeAccountOptions>,
  pub mining: Option<NativeMiningMode>,
  pub confirmed_depth: Option<i64>,
  pub finalized_depth: Option<i64>,
  pub fork: Option<NativeForkOptions>,
  pub max_transactions: Option<i64>,
  pub max_state_controls: Option<i64>,
  /// Recent queryable epochs whose states are retained; defaults to 4096. Zero keeps all.
  /// Execution dependencies and saved snapshots retain additional states as needed.
  pub state_history_limit: Option<i64>,
  pub filter_idle_timeout_ms: Option<i64>,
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
  pub count: Option<u32>,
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
  Interval { interval_ms: i64 },
}

/// Endpoints and policies for one fixed remote baseline.
#[napi(object, object_to_js = false)]
pub struct NativeForkOptions {
  pub core_url: String,
  pub espace_url: String,
  /// Defaults to latest_state when omitted.
  pub epoch: Option<i64>,
  pub http: Option<NativeHttpRpcOptions>,
  pub cache: Option<NativeForkCacheOptions>,
  pub era_epoch_count: Option<i64>,
}

/// HTTP policy shared by both fork endpoints. Times are integer milliseconds.
#[napi(object, object_to_js = false)]
pub struct NativeHttpRpcOptions {
  pub request_timeout_ms: Option<i64>,
  pub max_retries: Option<u32>,
  pub retry_backoff_ms: Option<i64>,
}

/// Retained remote data limits. Zero in either field disables caching.
#[napi(object, object_to_js = false)]
pub struct NativeForkCacheOptions {
  pub max_entries: Option<i64>,
  pub max_data_bytes: Option<i64>,
}

impl NativeNodeOptions {
  pub(crate) fn into_config(
    self,
    default_private_keys: Option<Vec<String>>,
  ) -> NativeResult<NodeConfig> {
    let mut config = NodeConfig::default();
    if let Some(value) = self.chain_id {
      config.chain_id = Some(value);
    }
    if let Some(value) = self.espace_chain_id {
      config.espace_chain_id = Some(value);
    }
    if let Some(value) = self.network_id {
      config.network_id = Some(value as u64);
    }
    config.accounts = account_config(self.accounts.unwrap_or_default(), default_private_keys)?;
    if let Some(mining) = self.mining {
      config.mining = match mining {
        NativeMiningMode::Auto {} => MiningMode::Auto,
        NativeMiningMode::Manual {} => MiningMode::Manual,
        NativeMiningMode::Interval { interval_ms } => {
          MiningMode::Interval(Duration::from_millis(interval_ms as u64))
        }
      };
    }
    if let Some(value) = self.confirmed_depth {
      config.confirmed_depth = value as u64;
    }
    if let Some(value) = self.finalized_depth {
      config.finalized_depth = value as u64;
    }
    if let Some(fork) = self.fork {
      config.fork = Some(fork_config(fork)?);
    }
    if let Some(value) = self.max_transactions {
      config.max_transactions = value as usize;
    }
    if let Some(value) = self.max_state_controls {
      config.max_state_controls = value as usize;
    }
    if let Some(value) = self.state_history_limit {
      config.state_history_limit = NonZeroUsize::new(value as usize);
    }
    if let Some(value) = self.filter_idle_timeout_ms {
      config.filter_idle_timeout = Duration::from_millis(value as u64);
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
        accounts.count = value;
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
    config.epoch = ForkEpoch::Number(value as u64);
  }
  if let Some(http) = options.http {
    if let Some(value) = http.request_timeout_ms {
      config.http.request_timeout = Duration::from_millis(value as u64);
    }
    if let Some(value) = http.max_retries {
      config.http.max_retries = value;
    }
    if let Some(value) = http.retry_backoff_ms {
      config.http.retry_backoff_ms = value as u64;
    }
  }
  if let Some(cache) = options.cache {
    if let Some(value) = cache.max_entries {
      config.cache.max_entries = value as usize;
    }
    if let Some(value) = cache.max_data_bytes {
      config.cache.max_data_bytes = value as usize;
    }
  }
  if let Some(value) = options.era_epoch_count {
    config.era_epoch_count = Some(
      NonZeroU64::new(value as u64)
        .ok_or_else(|| invalid_config("fork.eraEpochCount", "must be greater than zero"))?,
    );
  }
  Ok(config)
}
