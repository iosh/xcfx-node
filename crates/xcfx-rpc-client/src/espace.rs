//! eSpace JSON-RPC client.

use alloy_rpc_client::RpcClient;
use alloy_transport::TransportResult;
use cfx_rpc_eth_types::{BlockId, Bytes, Log, Receipt, Transaction};
use cfx_types::{Address, H256, U64, U256};
use serde::Serialize;

use crate::{
  HttpRpcConfig, build_http_client, build_rpc_client,
  response::{EthereumBlock, EthereumFeeHistoryResponse, EthereumReceiptResponse},
};

/// JSON-RPC client for a Conflux eSpace endpoint.
#[derive(Clone, Debug)]
pub struct EspaceRpcClient {
  client: RpcClient,
}

impl EspaceRpcClient {
  /// Wraps a caller-configured transport, including its timeout and retry policy.
  pub const fn new(client: RpcClient) -> Self {
    Self { client }
  }

  /// Builds an HTTP eSpace client with the supplied timeout and retry policy.
  /// No RPC requests are sent during construction.
  ///
  /// # Errors
  /// Returns the underlying error if the HTTP client cannot be built.
  pub fn http(url: reqwest::Url, config: &HttpRpcConfig) -> Result<Self, reqwest::Error> {
    let http = build_http_client(config)?;
    Ok(Self::new(build_rpc_client(http, url, config)))
  }

  /// Returns the underlying Alloy `RpcClient` for custom RPC requests.
  pub const fn inner(&self) -> &RpcClient {
    &self.client
  }

  pub async fn eth_get_block_by_number(
    &self,
    number: U64,
    full_transactions: bool,
  ) -> TransportResult<Option<EthereumBlock>> {
    self
      .client
      .request("eth_getBlockByNumber", (number, full_transactions))
      .await
  }

  pub async fn eth_get_balance(&self, address: Address, block: BlockId) -> TransportResult<U256> {
    self
      .client
      .request("eth_getBalance", (address, block))
      .await
  }

  pub async fn eth_fee_history(
    &self,
    block_count: U64,
    newest_block: BlockId,
    reward_percentiles: &[f64],
  ) -> TransportResult<EthereumFeeHistoryResponse> {
    self
      .client
      .request(
        "eth_feeHistory",
        (block_count, newest_block, reward_percentiles),
      )
      .await
  }

  pub async fn eth_get_transaction_count(
    &self,
    address: Address,
    block: BlockId,
  ) -> TransportResult<U256> {
    self
      .client
      .request("eth_getTransactionCount", (address, block))
      .await
  }

  pub async fn eth_get_code(&self, address: Address, block: BlockId) -> TransportResult<Bytes> {
    self.client.request("eth_getCode", (address, block)).await
  }

  pub async fn eth_get_storage_at(
    &self,
    address: Address,
    position: U256,
    block: BlockId,
  ) -> TransportResult<H256> {
    self
      .client
      .request("eth_getStorageAt", (address, position, block))
      .await
  }

  pub async fn eth_get_block_receipts(
    &self,
    block: BlockId,
  ) -> TransportResult<Option<Vec<Receipt>>> {
    let receipts: Option<Vec<EthereumReceiptResponse>> = self
      .client
      .request("eth_getBlockReceipts", (block,))
      .await?;
    Ok(receipts.map(|receipts| receipts.into_iter().map(|receipt| receipt.0).collect()))
  }

  pub async fn eth_get_block_by_hash(
    &self,
    hash: H256,
    full_transactions: bool,
  ) -> TransportResult<Option<EthereumBlock>> {
    self
      .client
      .request("eth_getBlockByHash", (hash, full_transactions))
      .await
  }

  pub async fn eth_get_transaction_by_block_hash_and_index(
    &self,
    hash: H256,
    index: U256,
  ) -> TransportResult<Option<Transaction>> {
    self
      .client
      .request("eth_getTransactionByBlockHashAndIndex", (hash, index))
      .await
  }

  pub async fn eth_get_transaction_by_hash(
    &self,
    hash: H256,
  ) -> TransportResult<Option<Transaction>> {
    self
      .client
      .request("eth_getTransactionByHash", (hash,))
      .await
  }

  pub async fn eth_get_transaction_receipt(&self, hash: H256) -> TransportResult<Option<Receipt>> {
    let receipt: Option<EthereumReceiptResponse> = self
      .client
      .request("eth_getTransactionReceipt", (hash,))
      .await?;

    Ok(receipt.map(|response| response.0))
  }

  pub async fn eth_get_logs(&self, block_hash: H256) -> TransportResult<Vec<Log>> {
    #[derive(Clone, Debug, Serialize)]
    #[serde(rename_all = "camelCase")]
    struct BlockHashFilter {
      block_hash: H256,
    }

    self
      .client
      .request("eth_getLogs", (BlockHashFilter { block_hash },))
      .await
  }
}
