//! Core Space, PoS, and debug JSON-RPC client.

use alloy_rpc_client::RpcClient;
use alloy_transport::TransportResult;
use cfx_rpc_cfx_types::{
  Account, Block, Bytes, CheckBalanceAgainstTransactionResponse, EpochNumber, Log, PoSEconomics,
  Receipt, RewardInfo, RpcAddress, SponsorInfo, Status, StorageCollateralInfo, TokenSupplyInfo,
  Transaction, TransactionRequest, VoteParamsInfo,
};
use cfx_types::{H256, U64, U256};
use primitives::{DepositInfo, VoteStakeInfo};
use serde::Serialize;

use crate::{
  EpochOrPivot, HttpRpcConfig, build_http_client, build_rpc_client,
  response::{CoreDebugTransactionResponse, CoreFeeHistoryResponse, PosBlock},
};

/// JSON-RPC client for a Conflux Core Space (and PoS) endpoint.
#[derive(Clone, Debug)]
pub struct CoreRpcClient {
  client: RpcClient,
}

impl CoreRpcClient {
  /// Wraps a caller-configured transport, including its timeout and retry policy.
  pub const fn new(client: RpcClient) -> Self {
    Self { client }
  }

  /// Builds an HTTP Core Space client with the supplied timeout and retry policy.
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

  pub async fn cfx_get_status(&self) -> TransportResult<Status> {
    self.client.request_noparams("cfx_getStatus").await
  }

  /// Executes a call against the selected epoch or pivot block without publishing changes.
  pub async fn cfx_call(
    &self,
    request: &TransactionRequest,
    epoch: impl Into<EpochOrPivot>,
  ) -> TransportResult<Bytes> {
    self
      .client
      .request("cfx_call", (request, epoch.into()))
      .await
  }

  pub async fn cfx_get_block_by_epoch_number(
    &self,
    epoch: EpochNumber,
    include_txs: bool,
  ) -> TransportResult<Option<Block>> {
    self
      .client
      .request("cfx_getBlockByEpochNumber", (epoch, include_txs))
      .await
  }

  pub async fn cfx_get_blocks_by_epoch(&self, epoch: EpochNumber) -> TransportResult<Vec<H256>> {
    self.client.request("cfx_getBlocksByEpoch", (epoch,)).await
  }

  pub async fn cfx_get_skipped_blocks_by_epoch(
    &self,
    epoch: EpochNumber,
  ) -> TransportResult<Vec<H256>> {
    self
      .client
      .request("cfx_getSkippedBlocksByEpoch", (epoch,))
      .await
  }

  pub async fn cfx_get_block_by_hash_with_pivot_assumption(
    &self,
    hash: H256,
    pivot: H256,
    epoch: U64,
  ) -> TransportResult<Block> {
    self
      .client
      .request(
        "cfx_getBlockByHashWithPivotAssumption",
        (hash, pivot, epoch),
      )
      .await
  }

  pub async fn cfx_get_epoch_receipts(
    &self,
    epoch: impl Into<EpochOrPivot>,
    include_espace: bool,
  ) -> TransportResult<Option<Vec<Vec<Receipt>>>> {
    self
      .client
      .request("cfx_getEpochReceipts", (epoch.into(), include_espace))
      .await
  }

  pub async fn cfx_get_block_by_hash(
    &self,
    hash: H256,
    include_txs: bool,
  ) -> TransportResult<Option<Block>> {
    self
      .client
      .request("cfx_getBlockByHash", (hash, include_txs))
      .await
  }

  pub async fn cfx_get_block_by_block_number(
    &self,
    number: U64,
    include_txs: bool,
  ) -> TransportResult<Option<Block>> {
    self
      .client
      .request("cfx_getBlockByBlockNumber", (number, include_txs))
      .await
  }

  pub async fn cfx_get_transaction_by_hash(
    &self,
    hash: H256,
  ) -> TransportResult<Option<Transaction>> {
    self
      .client
      .request("cfx_getTransactionByHash", (hash,))
      .await
  }

  pub async fn cfx_get_transaction_receipt(&self, hash: H256) -> TransportResult<Option<Receipt>> {
    self
      .client
      .request("cfx_getTransactionReceipt", (hash,))
      .await
  }

  pub async fn cfx_get_logs(&self, block_hashes: Vec<H256>) -> TransportResult<Vec<Log>> {
    #[derive(Clone, Debug, Serialize)]
    #[serde(rename_all = "camelCase")]
    struct BlockHashFilter {
      block_hashes: Vec<H256>,
    }

    self
      .client
      .request("cfx_getLogs", (BlockHashFilter { block_hashes },))
      .await
  }

  pub async fn cfx_get_block_reward_info(
    &self,
    epoch: EpochNumber,
  ) -> TransportResult<Vec<RewardInfo>> {
    self
      .client
      .request("cfx_getBlockRewardInfo", (epoch,))
      .await
  }

  pub async fn debug_get_transactions_by_block(
    &self,
    hash: H256,
  ) -> TransportResult<Vec<cfx_rpc_eth_types::WrapTransaction>> {
    let transactions: Vec<CoreDebugTransactionResponse> = self
      .client
      .request("debug_getTransactionsByBlock", (hash,))
      .await?;

    Ok(
      transactions
        .into_iter()
        .map(|transaction| transaction.0)
        .collect(),
    )
  }

  pub async fn cfx_fee_history(
    &self,
    block_count: U64,
    newest_epoch: EpochNumber,
    reward_percentiles: &[f64],
  ) -> TransportResult<CoreFeeHistoryResponse> {
    self
      .client
      .request(
        "cfx_feeHistory",
        (block_count, newest_epoch, reward_percentiles),
      )
      .await
  }

  pub async fn cfx_get_balance(
    &self,
    address: RpcAddress,
    epoch: impl Into<EpochOrPivot>,
  ) -> TransportResult<U256> {
    self
      .client
      .request("cfx_getBalance", (address, epoch.into()))
      .await
  }

  pub async fn cfx_get_admin(
    &self,
    address: RpcAddress,
    epoch: EpochNumber,
  ) -> TransportResult<Option<RpcAddress>> {
    self.client.request("cfx_getAdmin", (address, epoch)).await
  }

  pub async fn cfx_get_next_nonce(
    &self,
    address: RpcAddress,
    epoch: impl Into<EpochOrPivot>,
  ) -> TransportResult<U256> {
    self
      .client
      .request("cfx_getNextNonce", (address, epoch.into()))
      .await
  }

  pub async fn cfx_get_account(
    &self,
    address: RpcAddress,
    epoch: EpochNumber,
  ) -> TransportResult<Account> {
    self
      .client
      .request("cfx_getAccount", (address, epoch))
      .await
  }

  pub async fn cfx_get_sponsor_info(
    &self,
    address: RpcAddress,
    epoch: EpochNumber,
  ) -> TransportResult<SponsorInfo> {
    self
      .client
      .request("cfx_getSponsorInfo", (address, epoch))
      .await
  }

  pub async fn cfx_get_staking_balance(
    &self,
    address: RpcAddress,
    epoch: EpochNumber,
  ) -> TransportResult<U256> {
    self
      .client
      .request("cfx_getStakingBalance", (address, epoch))
      .await
  }

  pub async fn cfx_get_collateral_for_storage(
    &self,
    address: RpcAddress,
    epoch: EpochNumber,
  ) -> TransportResult<U256> {
    self
      .client
      .request("cfx_getCollateralForStorage", (address, epoch))
      .await
  }

  pub async fn cfx_get_code(
    &self,
    address: RpcAddress,
    epoch: impl Into<EpochOrPivot>,
  ) -> TransportResult<Bytes> {
    self
      .client
      .request("cfx_getCode", (address, epoch.into()))
      .await
  }

  pub async fn cfx_get_storage_at(
    &self,
    address: RpcAddress,
    slot: U256,
    epoch: impl Into<EpochOrPivot>,
  ) -> TransportResult<Option<H256>> {
    self
      .client
      .request("cfx_getStorageAt", (address, slot, epoch.into()))
      .await
  }

  pub async fn cfx_get_deposit_list(
    &self,
    address: RpcAddress,
    epoch: EpochNumber,
  ) -> TransportResult<Vec<DepositInfo>> {
    self
      .client
      .request("cfx_getDepositList", (address, epoch))
      .await
  }

  pub async fn cfx_get_vote_list(
    &self,
    address: RpcAddress,
    epoch: EpochNumber,
  ) -> TransportResult<Vec<VoteStakeInfo>> {
    self
      .client
      .request("cfx_getVoteList", (address, epoch))
      .await
  }

  pub async fn cfx_get_interest_rate(&self, epoch: EpochNumber) -> TransportResult<U256> {
    self.client.request("cfx_getInterestRate", (epoch,)).await
  }

  pub async fn cfx_get_accumulate_interest_rate(
    &self,
    epoch: EpochNumber,
  ) -> TransportResult<U256> {
    self
      .client
      .request("cfx_getAccumulateInterestRate", (epoch,))
      .await
  }

  pub async fn cfx_get_supply_info(&self, epoch: EpochNumber) -> TransportResult<TokenSupplyInfo> {
    self.client.request("cfx_getSupplyInfo", (epoch,)).await
  }

  pub async fn cfx_get_pos_economics(&self, epoch: EpochNumber) -> TransportResult<PoSEconomics> {
    self.client.request("cfx_getPoSEconomics", (epoch,)).await
  }

  pub async fn cfx_get_params_from_vote(
    &self,
    epoch: EpochNumber,
  ) -> TransportResult<VoteParamsInfo> {
    self.client.request("cfx_getParamsFromVote", (epoch,)).await
  }

  pub async fn cfx_get_fee_burnt(&self, epoch: EpochNumber) -> TransportResult<U256> {
    self.client.request("cfx_getFeeBurnt", (epoch,)).await
  }

  pub async fn cfx_get_collateral_info(
    &self,
    epoch: EpochNumber,
  ) -> TransportResult<StorageCollateralInfo> {
    self.client.request("cfx_getCollateralInfo", (epoch,)).await
  }

  pub async fn cfx_check_balance_against_transaction(
    &self,
    account: RpcAddress,
    contract: RpcAddress,
    gas_limit: U256,
    gas_price: U256,
    storage_limit: U256,
    epoch: EpochNumber,
  ) -> TransportResult<CheckBalanceAgainstTransactionResponse> {
    self
      .client
      .request(
        "cfx_checkBalanceAgainstTransaction",
        (
          account,
          contract,
          gas_limit,
          gas_price,
          storage_limit,
          epoch,
        ),
      )
      .await
  }

  pub async fn pos_get_block_by_hash(&self, hash: H256) -> TransportResult<Option<PosBlock>> {
    self.client.request("pos_getBlockByHash", (hash,)).await
  }
}
