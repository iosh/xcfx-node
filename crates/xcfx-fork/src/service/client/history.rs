//! Historical prefix queries exposed through `ForkClient`.

use std::{num::NonZeroU64, sync::Arc};

use cfx_rpc_cfx_types::{
  Block, Log as CoreLog, Receipt as CoreReceipt, RewardInfo, Transaction as CoreTransaction,
};
use cfx_rpc_eth_types::{
  Log as EthereumLog, Receipt as EthereumReceipt, Transaction as EthereumTransaction,
  WrapTransaction,
};
use cfx_types::{Address, AddressSpaceUtil, BigEndianHash, H256, Space, U256};
use keccak_hash::KECCAK_EMPTY;
use primitives::{StorageKey, block::BlockHeight};
use tokio::sync::oneshot;
use xcfx_rpc_client::EthereumBlock;

use crate::{
  fee_history::{FeeHistoryRange, RewardPercentiles},
  native_state,
  service::{
    ForkReadError,
    rpc::history::{CoreStateQuery, EspaceStateQuery, HistoryBlockId, HistoryQuery, HistoryResult},
  },
  state::StateKey,
};

use super::{ForkClient, ReadRequest};

macro_rules! expect_history {
  ($self:expr, $query:expr, $variant:ident) => {{
    let HistoryResult::$variant(value) = $self.history($query)? else {
      unreachable!(concat!(
        "history query must return HistoryResult::",
        stringify!($variant)
      ));
    };
    value
  }};
}

impl ForkClient {
  /// Reads history only from the fixed remote prefix.
  ///
  /// # Errors
  ///
  /// Returns an error if a requested pivot assumption fails, required remote data
  /// is unavailable or inconsistent, or the read service cannot complete the request.
  fn history(&self, query: HistoryQuery) -> Result<HistoryResult, ForkReadError> {
    let (reply, response) = oneshot::channel();
    self.send(ReadRequest::History { query, reply })?;
    self.receive(response)
  }

  pub fn core_block_rewards(
    &self,
    epoch_height: BlockHeight,
  ) -> Result<Arc<[RewardInfo]>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::CoreBlockRewards { epoch_height },
      CoreBlockRewards
    ))
  }

  pub fn core_admin_at(
    &self,
    address: Address,
    epoch_height: BlockHeight,
  ) -> Result<Option<Address>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::Admin(address),
      },
      CoreAdmin
    ))
  }

  pub fn core_sponsor_info_at(
    &self,
    address: Address,
    epoch_height: BlockHeight,
  ) -> Result<native_state::SponsorInfo, ForkReadError> {
    Ok(Arc::unwrap_or_clone(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::SponsorInfo(address),
      },
      CoreSponsorInfo
    )))
  }

  pub fn core_staking_balance_at(
    &self,
    address: Address,
    epoch_height: BlockHeight,
  ) -> Result<U256, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::StakingBalance(address),
      },
      CoreQuantity
    ))
  }

  pub fn core_deposit_list_at(
    &self,
    address: Address,
    epoch_height: BlockHeight,
  ) -> Result<Vec<primitives::DepositInfo>, ForkReadError> {
    Ok(Arc::unwrap_or_clone(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::DepositList(address),
      },
      CoreDepositList
    )))
  }

  pub fn core_vote_list_at(
    &self,
    address: Address,
    epoch_height: BlockHeight,
  ) -> Result<Vec<primitives::VoteStakeInfo>, ForkReadError> {
    Ok(Arc::unwrap_or_clone(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::VoteList(address),
      },
      CoreVoteList
    )))
  }

  pub fn core_collateral_for_storage_at(
    &self,
    address: Address,
    epoch_height: BlockHeight,
  ) -> Result<U256, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::StorageCollateral(address),
      },
      CoreQuantity
    ))
  }

  pub fn core_account_at(
    &self,
    address: Address,
    epoch_height: BlockHeight,
  ) -> Result<native_state::AccountInfo, ForkReadError> {
    Ok(Arc::unwrap_or_clone(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::Account(address),
      },
      CoreAccount
    )))
  }

  pub fn core_interest_rate_at(&self, epoch_height: BlockHeight) -> Result<U256, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::InterestRate,
      },
      CoreQuantity
    ))
  }

  pub fn core_accumulated_interest_rate_at(
    &self,
    epoch_height: BlockHeight,
  ) -> Result<U256, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::AccumulateInterestRate,
      },
      CoreQuantity
    ))
  }

  pub fn core_pos_economics_at(
    &self,
    epoch_height: BlockHeight,
  ) -> Result<native_state::PosEconomics, ForkReadError> {
    Ok(Arc::unwrap_or_clone(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::PosEconomics,
      },
      CorePosEconomics
    )))
  }

  pub fn core_supply_info_at(
    &self,
    epoch_height: BlockHeight,
  ) -> Result<native_state::TokenSupplyInfo, ForkReadError> {
    Ok(Arc::unwrap_or_clone(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::SupplyInfo,
      },
      CoreSupplyInfo
    )))
  }

  pub fn core_collateral_info_at(
    &self,
    epoch_height: BlockHeight,
  ) -> Result<native_state::StorageCollateralInfo, ForkReadError> {
    Ok(Arc::unwrap_or_clone(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::CollateralInfo,
      },
      CoreCollateralInfo
    )))
  }

  pub fn core_fee_burnt_at(&self, epoch_height: BlockHeight) -> Result<U256, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::FeeBurnt,
      },
      CoreQuantity
    ))
  }

  pub fn core_vote_params_at(
    &self,
    epoch_height: BlockHeight,
  ) -> Result<native_state::VoteParams, ForkReadError> {
    Ok(Arc::unwrap_or_clone(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::VoteParams,
      },
      CoreVoteParams
    )))
  }

  pub fn core_check_balance_at(
    &self,
    request: native_state::BalanceCheckRequest,
    epoch_height: BlockHeight,
  ) -> Result<native_state::BalanceCheckResult, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::CheckBalance(request),
      },
      CoreBalanceCheck
    ))
  }

  pub fn core_debug_epoch(
    &self,
    epoch_height: BlockHeight,
  ) -> Result<Arc<[WrapTransaction]>, ForkReadError> {
    Ok(
      expect_history!(
        self,
        HistoryQuery::CoreDebugEpoch { epoch_height },
        CoreDebugTransactions
      )
      .expect("a successful debug epoch read returns its transaction list"),
    )
  }

  pub fn core_debug_block(
    &self,
    hash: H256,
  ) -> Result<Option<Arc<[WrapTransaction]>>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::CoreDebugBlock { hash },
      CoreDebugTransactions
    ))
  }

  pub fn core_fee_history(
    &self,
    block_count: NonZeroU64,
    newest_height: BlockHeight,
    reward_percentiles: &RewardPercentiles,
  ) -> Result<Arc<FeeHistoryRange>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::CoreFeeHistory {
        block_count,
        newest_height,
        reward_percentiles: reward_percentiles.clone(),
      },
      CoreFeeHistory
    ))
  }

  pub fn core_skipped_block_hashes(
    &self,
    epoch_height: BlockHeight,
  ) -> Result<Arc<[H256]>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::CoreSkippedBlockHashes { epoch_height },
      CoreSkippedBlockHashes
    ))
  }

  pub fn core_block(
    &self,
    selector: HistoryBlockId,
    full_transactions: bool,
  ) -> Result<Option<Arc<Block>>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::Block {
        space: Space::Native,
        selector,
        full_transactions,
      },
      CoreBlock
    ))
  }

  pub fn core_block_with_pivot(
    &self,
    hash: H256,
    pivot: H256,
    epoch_height: BlockHeight,
  ) -> Result<Arc<Block>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::CoreBlockWithPivot {
        hash,
        pivot,
        epoch_height,
      },
      CoreBlockWithPivot
    ))
  }

  pub fn core_transaction_by_hash(
    &self,
    hash: H256,
  ) -> Result<Option<Arc<CoreTransaction>>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::Transaction {
        space: Space::Native,
        hash,
      },
      CoreTransaction
    ))
  }

  pub fn core_receipt_by_hash(
    &self,
    hash: H256,
  ) -> Result<Option<Arc<CoreReceipt>>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::Receipt {
        space: Space::Native,
        hash,
      },
      CoreReceipt
    ))
  }

  pub fn core_logs(&self, epoch_height: BlockHeight) -> Result<Arc<[CoreLog]>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::Logs {
        space: Space::Native,
        epoch_height,
      },
      CoreLogs
    ))
  }

  pub fn espace_logs(
    &self,
    epoch_height: BlockHeight,
  ) -> Result<Arc<[EthereumLog]>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::Logs {
        space: Space::Ethereum,
        epoch_height,
      },
      EspaceLogs
    ))
  }

  /// Reads a historical eSpace block checked against its Core pivot.
  pub fn espace_block(
    &self,
    selector: HistoryBlockId,
    full_transactions: bool,
  ) -> Result<Option<Arc<EthereumBlock>>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::Block {
        space: Space::Ethereum,
        selector,
        full_transactions,
      },
      EspaceBlock
    ))
  }

  /// Reads one contiguous remote fee-history segment without its next-block price.
  pub fn espace_fee_history(
    &self,
    block_count: NonZeroU64,
    newest_height: BlockHeight,
    reward_percentiles: &RewardPercentiles,
  ) -> Result<Arc<FeeHistoryRange>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::EspaceFeeHistory {
        block_count,
        newest_height,
        reward_percentiles: reward_percentiles.clone(),
      },
      EspaceFeeHistory
    ))
  }

  /// Reads a mined transaction from the fixed prefix, excluding remote pending entries.
  pub fn espace_transaction_by_hash(
    &self,
    hash: H256,
  ) -> Result<Option<Arc<EthereumTransaction>>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::Transaction {
        space: Space::Ethereum,
        hash,
      },
      EspaceTransaction
    ))
  }

  /// Resolves the block's hash list before reading and checking one transaction.
  pub fn espace_transaction_by_block_and_index(
    &self,
    selector: HistoryBlockId,
    index: usize,
  ) -> Result<Option<Arc<EthereumTransaction>>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::EspaceTransactionByBlockAndIndex { selector, index },
      EspaceTransaction
    ))
  }

  /// Reads a historical receipt with its block membership checked.
  pub fn espace_receipt_by_hash(
    &self,
    hash: H256,
  ) -> Result<Option<Arc<EthereumReceipt>>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::Receipt {
        space: Space::Ethereum,
        hash,
      },
      EspaceReceipt
    ))
  }

  /// Reads all receipts checked against the selected block's transaction sequence.
  pub fn espace_block_receipts(
    &self,
    selector: HistoryBlockId,
  ) -> Result<Option<Arc<[EthereumReceipt]>>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::EspaceBlockReceipts { selector },
      EspaceBlockReceipts
    ))
  }

  pub fn epoch_by_hash(
    &self,
    hash: H256,
    require_pivot: bool,
  ) -> Result<Option<BlockHeight>, ForkReadError> {
    Ok(expect_history!(
      self,
      HistoryQuery::EpochByHash {
        hash,
        require_pivot,
      },
      EpochHeight
    ))
  }

  /// Reads a Core balance without reconstructing unrelated account metadata.
  pub fn core_balance_at(
    &self,
    address: Address,
    epoch_height: BlockHeight,
  ) -> Result<U256, ForkReadError> {
    if epoch_height == self.base.anchor.epoch_height {
      return self.balance(&address.with_native_space());
    }
    Ok(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::Balance(address),
      },
      CoreQuantity
    ))
  }

  pub fn core_nonce_at(
    &self,
    address: Address,
    epoch_height: BlockHeight,
  ) -> Result<U256, ForkReadError> {
    if epoch_height == self.base.anchor.epoch_height
      && let Some(cached) =
        self.cached_state_value(&StateKey::Account(address.with_native_space()))?
    {
      return Ok(cached.map_or(U256::zero(), |value| value.account().nonce));
    }
    Ok(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::Nonce(address),
      },
      CoreQuantity
    ))
  }

  pub fn core_code_at(
    &self,
    address: Address,
    epoch_height: BlockHeight,
  ) -> Result<Arc<Vec<u8>>, ForkReadError> {
    if epoch_height == self.base.anchor.epoch_height
      && let Some(cached) =
        self.cached_state_value(&StateKey::Account(address.with_native_space()))?
    {
      let Some(account) = cached else {
        return Ok(Arc::default());
      };
      let code_hash = account.account().code_hash;
      if code_hash == KECCAK_EMPTY {
        return Ok(Arc::default());
      }
      let key = StorageKey::new_code_key(&address, &code_hash).with_native_space();
      return Ok(
        self
          .state_value(key)?
          .map_or_else(Arc::default, |value| Arc::clone(value.code().code())),
      );
    }
    Ok(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::Code(address),
      },
      CoreCode
    ))
  }

  /// Preserves the Core RPC distinction between an absent slot and a stored word.
  pub fn core_storage_at(
    &self,
    address: Address,
    position: H256,
    epoch_height: BlockHeight,
  ) -> Result<Option<H256>, ForkReadError> {
    if epoch_height == self.base.anchor.epoch_height {
      let key = StorageKey::new_storage_key(&address, position.as_bytes()).with_native_space();
      return Ok(
        self
          .state_value(key)?
          .map(|value| H256::from_uint(&value.storage().value())),
      );
    }
    Ok(expect_history!(
      self,
      HistoryQuery::CoreState {
        epoch_height,
        query: CoreStateQuery::Storage { address, position },
      },
      CoreStorage
    ))
  }

  pub fn espace_balance_at(
    &self,
    address: Address,
    epoch_height: BlockHeight,
  ) -> Result<U256, ForkReadError> {
    if epoch_height == self.base.anchor.epoch_height {
      return self.balance(&address.with_evm_space());
    }
    Ok(expect_history!(
      self,
      HistoryQuery::EspaceState {
        epoch_height,
        query: EspaceStateQuery::Balance(address),
      },
      EspaceQuantity
    ))
  }

  pub fn espace_nonce_at(
    &self,
    address: Address,
    epoch_height: BlockHeight,
  ) -> Result<U256, ForkReadError> {
    if epoch_height == self.base.anchor.epoch_height
      && let Some(cached) = self.cached_state_value(&StateKey::Account(address.with_evm_space()))?
    {
      return Ok(cached.map_or(U256::zero(), |value| value.account().nonce));
    }
    Ok(expect_history!(
      self,
      HistoryQuery::EspaceState {
        epoch_height,
        query: EspaceStateQuery::Nonce(address),
      },
      EspaceQuantity
    ))
  }

  pub fn espace_code_at(
    &self,
    address: Address,
    epoch_height: BlockHeight,
  ) -> Result<Arc<Vec<u8>>, ForkReadError> {
    if epoch_height == self.base.anchor.epoch_height
      && let Some(cached) = self.cached_state_value(&StateKey::Account(address.with_evm_space()))?
    {
      let Some(account) = cached else {
        return Ok(Arc::default());
      };
      let code_hash = account.account().code_hash;
      if code_hash == KECCAK_EMPTY {
        return Ok(Arc::default());
      }
      let key = StorageKey::new_code_key(&address, &code_hash).with_evm_space();
      return Ok(
        self
          .state_value(key)?
          .map_or_else(Arc::default, |value| Arc::clone(value.code().code())),
      );
    }
    Ok(expect_history!(
      self,
      HistoryQuery::EspaceState {
        epoch_height,
        query: EspaceStateQuery::Code(address),
      },
      EspaceCode
    ))
  }

  pub fn espace_storage_at(
    &self,
    address: Address,
    position: H256,
    epoch_height: BlockHeight,
  ) -> Result<H256, ForkReadError> {
    if epoch_height == self.base.anchor.epoch_height {
      let key = StorageKey::new_storage_key(&address, position.as_bytes()).with_evm_space();
      return Ok(self.state_value(key)?.map_or_else(H256::zero, |value| {
        H256::from_uint(&value.storage().value())
      }));
    }
    Ok(expect_history!(
      self,
      HistoryQuery::EspaceState {
        epoch_height,
        query: EspaceStateQuery::Storage { address, position },
      },
      EspaceStorage
    ))
  }
}
