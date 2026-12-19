//! Public Native state facts, independent of RPC encoding and execution ownership.

use cfx_types::{Address, H256, U256};

#[derive(Clone, Debug)]
pub struct AccountInfo {
  pub address: Address,
  pub balance: U256,
  pub nonce: U256,
  pub code_hash: H256,
  pub staking_balance: U256,
  /// Token collateral plus the drip value of used storage points.
  pub collateral_for_storage: U256,
  pub accumulated_interest_return: U256,
  pub admin: Address,
}

#[derive(Clone, Debug)]
pub struct SponsorInfo {
  pub sponsor_for_gas: Address,
  pub sponsor_for_collateral: Address,
  pub sponsor_gas_bound: U256,
  pub sponsor_balance_for_gas: U256,
  pub sponsor_balance_for_collateral: U256,
  /// Public storage-point quantities are counts of bytes, rounded down.
  pub available_storage_points: U256,
  pub used_storage_points: U256,
}

#[derive(Clone, Debug)]
pub struct PosEconomics {
  pub total_pos_staking_tokens: U256,
  pub distributable_pos_interest: U256,
  pub last_distribute_block: u64,
}

#[derive(Clone, Debug)]
pub struct TokenSupplyInfo {
  pub total_circulating: U256,
  pub total_issued: U256,
  pub total_staking: U256,
  pub total_collateral: U256,
  pub total_espace_tokens: U256,
}

#[derive(Clone, Debug)]
pub struct StorageCollateralInfo {
  pub total_storage_tokens: U256,
  /// Public storage-point quantities are counts of bytes, rounded down.
  pub converted_storage_points: U256,
  pub used_storage_points: U256,
}

#[derive(Clone, Debug)]
pub struct VoteParams {
  pub pow_base_reward: U256,
  /// Interest per block, unlike the annualized value stored in state.
  pub interest_rate: U256,
  pub storage_point_prop: U256,
  pub base_fee_share_prop: U256,
}

/// Declared costs and participants for a read-only sponsorship and balance check.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct BalanceCheckRequest {
  pub account: Address,
  pub contract: Address,
  pub gas_limit: U256,
  pub gas_price: U256,
  pub storage_limit: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct BalanceCheckResult {
  pub will_pay_tx_fee: bool,
  pub will_pay_collateral: bool,
  pub is_balance_enough: bool,
}
