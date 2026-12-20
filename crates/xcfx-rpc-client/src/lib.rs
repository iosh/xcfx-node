//! HTTP/JSON-RPC client for Conflux Core Space, PoS, and eSpace endpoints.

mod core;
mod espace;
mod response;

pub use core::CoreRpcClient;
pub use espace::EspaceRpcClient;
pub use response::{
  CoreFeeHistoryResponse, EthereumBlock, EthereumFeeHistoryResponse, PosBlock, PosPivotDecision,
};

use std::time::Duration;

use alloy_rpc_client::{ClientBuilder, RpcClient};
use alloy_transport::layers::RetryBackoffLayer;
use cfx_rpc_cfx_types::EpochNumber;
use cfx_types::H256;
use serde::Serialize;

/// Selects a Core Space epoch or a specific block hash for state and receipt RPCs.
///
/// Serializes to the JSON-RPC wire format accepted by Conflux Core nodes:
/// either an epoch tag/hex number or `{ "blockHash": "0x...", "requirePivot": true|false }`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(untagged)]
pub enum EpochOrPivot {
  /// Standard Conflux epoch selector (e.g. `latest_state`, `0x10`).
  Epoch(EpochNumber),
  /// Block-hash selector in object form `{ blockHash, requirePivot }`.
  Pivot {
    #[serde(rename = "blockHash")]
    block_hash: H256,
    #[serde(rename = "requirePivot")]
    require_pivot: bool,
  },
}

impl EpochOrPivot {
  /// Selects a specific block and requires it to lie on the pivot chain.
  pub const fn pivot(block_hash: H256) -> Self {
    Self::Pivot {
      block_hash,
      require_pivot: true,
    }
  }

  /// Selects a specific block hash with an explicit `requirePivot` flag.
  pub const fn block_hash(block_hash: H256, require_pivot: bool) -> Self {
    Self::Pivot {
      block_hash,
      require_pivot,
    }
  }
}

impl From<EpochNumber> for EpochOrPivot {
  fn from(epoch: EpochNumber) -> Self {
    Self::Epoch(epoch)
  }
}

/// HTTP timeout and retry policy shared by Core and eSpace RPC clients.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HttpRpcConfig {
  /// Timeout for one HTTP attempt, including its complete response body.
  /// Retry delays and subsequent attempts are outside this timeout.
  pub request_timeout: Duration,
  /// Retries after the initial attempt, for errors Alloy marks as retryable.
  /// Zero disables retries.
  pub max_retries: u32,
  /// Fallback delay between retries in milliseconds; remote hints take precedence.
  pub retry_backoff_ms: u64,
}

impl Default for HttpRpcConfig {
  fn default() -> Self {
    Self {
      request_timeout: Duration::from_secs(45),
      max_retries: 5,
      retry_backoff_ms: 1_000,
    }
  }
}

/// Combined RPC client for Conflux Core Space (including PoS) and eSpace endpoints.
#[derive(Clone, Debug)]
pub struct ConfluxRpcClient {
  core: CoreRpcClient,
  espace: EspaceRpcClient,
}

impl ConfluxRpcClient {
  /// Combines pre-built Core Space and eSpace RPC clients.
  pub const fn new(core: CoreRpcClient, espace: EspaceRpcClient) -> Self {
    Self { core, espace }
  }

  /// Builds HTTP clients for both endpoints sharing one underlying HTTP connection pool.
  /// No RPC requests are sent during construction.
  ///
  /// # Errors
  /// Returns the underlying error if the HTTP client cannot be built.
  pub fn http(
    core: reqwest::Url,
    espace: reqwest::Url,
    config: &HttpRpcConfig,
  ) -> Result<Self, reqwest::Error> {
    let http = build_http_client(config)?;
    Ok(Self::new(
      CoreRpcClient::new(build_rpc_client(http.clone(), core, config)),
      EspaceRpcClient::new(build_rpc_client(http, espace, config)),
    ))
  }

  /// Returns the Core Space (and PoS) RPC client.
  pub const fn core(&self) -> &CoreRpcClient {
    &self.core
  }

  /// Returns the eSpace RPC client.
  pub const fn espace(&self) -> &EspaceRpcClient {
    &self.espace
  }
}

pub(crate) fn build_http_client(config: &HttpRpcConfig) -> Result<reqwest::Client, reqwest::Error> {
  reqwest::Client::builder()
    .timeout(config.request_timeout)
    // Alloy owns retries; disable reqwest's independent retry policy.
    .retry(reqwest::retry::never())
    .build()
}

pub(crate) fn build_rpc_client(
  http: reqwest::Client,
  url: reqwest::Url,
  config: &HttpRpcConfig,
) -> RpcClient {
  let builder = ClientBuilder::default();
  if config.max_retries == 0 {
    builder.http_with_client(http, url)
  } else {
    builder
      .layer(RetryBackoffLayer::new(
        config.max_retries,
        config.retry_backoff_ms,
        // Do not add a provider-specific compute-unit delay.
        u64::MAX,
      ))
      .http_with_client(http, url)
  }
}

#[cfg(test)]
mod tests {
  use cfx_rpc_cfx_types::EpochNumber;
  use cfx_types::{Address, H256, U64};
  use serde_json::json;

  use super::{EpochOrPivot, EthereumBlock};

  #[test]
  fn epoch_or_pivot_wire_format_matches_conflux_rpc() {
    let hash = H256::from_low_u64_be(7);

    assert_eq!(
      serde_json::to_value(EpochOrPivot::from(EpochNumber::LatestState)).unwrap(),
      json!("latest_state")
    );
    assert_eq!(
      serde_json::to_value(EpochOrPivot::pivot(hash)).unwrap(),
      json!({ "blockHash": hash, "requirePivot": true })
    );
    assert_eq!(
      serde_json::to_value(EpochOrPivot::block_hash(hash, false)).unwrap(),
      json!({ "blockHash": hash, "requirePivot": false })
    );
  }

  #[test]
  fn empty_ethereum_block_transactions_remain_valid_for_full_block_reads() {
    let block: EthereumBlock = serde_json::from_value(json!({
      "hash": H256::from_low_u64_be(1),
      "parentHash": H256::zero(),
      "sha3Uncles": H256::zero(),
      "author": Address::zero(),
      "miner": Address::zero(),
      "stateRoot": H256::zero(),
      "transactionsRoot": H256::zero(),
      "receiptsRoot": H256::zero(),
      "number": "0x3",
      "gasUsed": "0x0",
      "gasLimit": "0x1000",
      "espaceGasLimit": "0x800",
      "extraData": "0x",
      "logsBloom": format!("0x{}", "00".repeat(256)),
      "timestamp": "0x100",
      "difficulty": "0x1",
      "totalDifficulty": "0x1",
      "baseFeePerGas": "0x10",
      "size": "0x200",
      "nonce": "0x0000000000000000",
      "mixHash": H256::zero(),
      "transactions": [],
      "uncles": []
    }))
    .unwrap();

    assert_eq!(block.header.number, U64::from(3));
    assert_eq!(block.header.espace_gas_limit, 0x800.into());
    assert_eq!(block.full_transactions().unwrap().len(), 0);
  }
}
