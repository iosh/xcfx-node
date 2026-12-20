//! Complete Core operations executed and captured on the worker.

mod pool;

use std::sync::Arc;

use cfx_types::{Address, AddressSpaceUtil, H256, U256};

use crate::{
  runtime::{
    ChainInfo, CoreBlock, CoreBlockQueryError, CoreBlockRewards, CoreBlockRewardsError,
    CoreBlockSelector, CoreDebugTransactions, CoreEpochQueryError, CoreEpochReceipts, CoreReceipt,
    CoreStorageRootError, CoreTransaction, EpochSelector, FeeQueryError, RuntimeSimulationError,
    RuntimeTransactionError, StateQueryError, StateSelectionError, StateSelector,
  },
  state::StateResult,
};
use xcfx_execution::{simulation::TransactionEstimate, transaction_request::TransactionRequest};
use xcfx_fork::{
  fee_history::{FeeHistory, RewardPercentiles},
  native_state,
  service::ForkReadError,
};

use super::NodeCall;

impl NodeCall<'_, '_> {
  pub(crate) fn core_block_rewards(
    &self,
    selector: EpochSelector,
  ) -> Result<CoreBlockRewards, CoreBlockRewardsError> {
    self.worker.node.runtime().core_block_rewards(selector)
  }

  pub fn core_balance_at(
    &self,
    address: Address,
    selector: StateSelector,
  ) -> Result<U256, StateQueryError> {
    self
      .worker
      .node
      .runtime()
      .core_balance_at(address, selector)
  }

  pub fn core_nonce_at(
    &self,
    address: Address,
    selector: StateSelector,
  ) -> Result<U256, StateQueryError> {
    self.worker.node.runtime().core_nonce_at(address, selector)
  }

  pub fn core_pending_nonce(&self, address: Address) -> StateResult<U256> {
    self
      .worker
      .node
      .runtime()
      .pending_nonce(address.with_native_space())
  }

  pub fn core_code_at(
    &self,
    address: Address,
    selector: StateSelector,
  ) -> Result<Arc<Vec<u8>>, StateQueryError> {
    self.worker.node.runtime().core_code_at(address, selector)
  }

  pub fn core_storage_at(
    &self,
    address: Address,
    position: H256,
    selector: StateSelector,
  ) -> Result<Option<H256>, StateQueryError> {
    self
      .worker
      .node
      .runtime()
      .core_storage_at(address, position, selector)
  }

  pub fn core_admin_at(
    &self,
    address: Address,
    selector: EpochSelector,
  ) -> Result<Option<Address>, StateQueryError> {
    self.worker.node.runtime().core_admin_at(address, selector)
  }

  pub fn core_sponsor_info_at(
    &self,
    address: Address,
    selector: EpochSelector,
  ) -> Result<native_state::SponsorInfo, StateQueryError> {
    self
      .worker
      .node
      .runtime()
      .core_sponsor_info_at(address, selector)
  }

  pub fn core_staking_balance_at(
    &self,
    address: Address,
    selector: EpochSelector,
  ) -> Result<U256, StateQueryError> {
    self
      .worker
      .node
      .runtime()
      .core_staking_balance_at(address, selector)
  }

  pub fn core_deposit_list_at(
    &self,
    address: Address,
    selector: EpochSelector,
  ) -> Result<Vec<primitives::DepositInfo>, StateQueryError> {
    self
      .worker
      .node
      .runtime()
      .core_deposit_list_at(address, selector)
  }

  pub fn core_vote_list_at(
    &self,
    address: Address,
    selector: EpochSelector,
  ) -> Result<Vec<primitives::VoteStakeInfo>, StateQueryError> {
    self
      .worker
      .node
      .runtime()
      .core_vote_list_at(address, selector)
  }

  pub fn core_collateral_for_storage_at(
    &self,
    address: Address,
    selector: EpochSelector,
  ) -> Result<U256, StateQueryError> {
    self
      .worker
      .node
      .runtime()
      .core_collateral_for_storage_at(address, selector)
  }

  pub fn core_account_at(
    &self,
    address: Address,
    selector: EpochSelector,
  ) -> Result<native_state::AccountInfo, StateQueryError> {
    self
      .worker
      .node
      .runtime()
      .core_account_at(address, selector)
  }

  pub fn core_interest_rate_at(&self, selector: EpochSelector) -> Result<U256, StateQueryError> {
    self.worker.node.runtime().core_interest_rate_at(selector)
  }

  pub fn core_accumulated_interest_rate_at(
    &self,
    selector: EpochSelector,
  ) -> Result<U256, StateQueryError> {
    self
      .worker
      .node
      .runtime()
      .core_accumulated_interest_rate_at(selector)
  }

  pub fn core_pos_economics_at(
    &self,
    selector: EpochSelector,
  ) -> Result<native_state::PosEconomics, StateQueryError> {
    self.worker.node.runtime().core_pos_economics_at(selector)
  }

  pub fn core_supply_info_at(
    &self,
    selector: EpochSelector,
  ) -> Result<native_state::TokenSupplyInfo, StateQueryError> {
    self.worker.node.runtime().core_supply_info_at(selector)
  }

  pub fn core_collateral_info_at(
    &self,
    selector: EpochSelector,
  ) -> Result<native_state::StorageCollateralInfo, StateQueryError> {
    self.worker.node.runtime().core_collateral_info_at(selector)
  }

  pub fn core_fee_burnt_at(&self, selector: EpochSelector) -> Result<U256, StateQueryError> {
    self.worker.node.runtime().core_fee_burnt_at(selector)
  }

  pub fn core_vote_params_at(
    &self,
    selector: EpochSelector,
  ) -> Result<native_state::VoteParams, StateQueryError> {
    self.worker.node.runtime().core_vote_params_at(selector)
  }

  pub fn core_check_balance_at(
    &self,
    request: native_state::BalanceCheckRequest,
    selector: EpochSelector,
  ) -> Result<native_state::BalanceCheckResult, StateQueryError> {
    self
      .worker
      .node
      .runtime()
      .core_check_balance_at(request, selector)
  }

  pub fn core_storage_root(
    &self,
    address: Address,
    selector: EpochSelector,
  ) -> Result<primitives::StorageRoot, CoreStorageRootError> {
    self
      .worker
      .node
      .runtime()
      .core_storage_root(address, selector)
  }

  pub fn core_status(&self) -> ChainInfo {
    self.worker.node.runtime().chain_info()
  }

  pub fn core_confirmation_risk(&self, hash: H256) -> Result<Option<U256>, ForkReadError> {
    self.worker.node.runtime().core_confirmation_risk(hash)
  }

  pub(crate) fn core_block(
    &self,
    selector: CoreBlockSelector,
    full: bool,
  ) -> Result<Option<CoreBlock>, CoreEpochQueryError> {
    self.worker.node.runtime().core_block(selector, full)
  }

  pub(crate) fn core_block_with_pivot(
    &self,
    hash: H256,
    pivot: H256,
    epoch_height: u64,
  ) -> Result<CoreBlock, CoreBlockQueryError> {
    self
      .worker
      .node
      .runtime()
      .core_block_with_pivot(hash, pivot, epoch_height)
  }

  pub(crate) fn core_transaction_by_hash(
    &self,
    hash: H256,
  ) -> Result<Option<CoreTransaction>, ForkReadError> {
    self.worker.node.runtime().core_transaction_by_hash(hash)
  }

  pub(crate) fn core_transaction_receipt(
    &self,
    hash: H256,
  ) -> Result<Option<CoreReceipt>, ForkReadError> {
    self.worker.node.runtime().core_transaction_receipt(hash)
  }

  pub(crate) fn core_epoch_receipts(
    &self,
    selector: StateSelector,
    include_espace: bool,
  ) -> Result<Option<CoreEpochReceipts>, StateSelectionError> {
    self
      .worker
      .node
      .runtime()
      .core_epoch_receipts(selector, include_espace)
  }

  pub(crate) fn core_debug_epoch(
    &self,
    epoch_height: u64,
  ) -> Result<CoreDebugTransactions, CoreEpochQueryError> {
    self.worker.node.runtime().core_debug_epoch(epoch_height)
  }

  pub(crate) fn core_debug_block(
    &self,
    hash: H256,
  ) -> Result<Option<CoreDebugTransactions>, ForkReadError> {
    self.worker.node.runtime().core_debug_block(hash)
  }

  pub fn core_fee_history(
    &self,
    count: u64,
    newest: EpochSelector,
    percentiles: RewardPercentiles,
  ) -> Result<FeeHistory, FeeQueryError> {
    self
      .worker
      .node
      .runtime()
      .core_fee_history(count, newest, &percentiles)
  }

  pub fn core_max_priority_fee_per_gas(&self) -> Result<U256, ForkReadError> {
    self.worker.node.runtime().core_max_priority_fee_per_gas()
  }

  pub fn core_gas_price(&self) -> Result<U256, ForkReadError> {
    self.worker.node.runtime().core_gas_price()
  }

  /// Submits a raw signed transaction using Core RPC rules, which accept both
  /// Native and Ethereum-space transactions into the shared pool.
  pub fn core_send_raw_transaction(&mut self, raw: &[u8]) -> Result<H256, RuntimeTransactionError> {
    let hash = self
      .worker
      .node
      .runtime_mut()
      .submit_core_raw_transaction(raw)?;
    Ok(self.transaction_admitted(hash))
  }

  pub fn core_call(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
  ) -> Result<Vec<u8>, RuntimeSimulationError> {
    self.worker.node.runtime().core_call(request, selector)
  }

  pub fn core_estimate(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
  ) -> Result<TransactionEstimate, RuntimeSimulationError> {
    self.worker.node.runtime().core_estimate(request, selector)
  }
}
