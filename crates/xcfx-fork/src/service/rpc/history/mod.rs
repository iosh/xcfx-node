//! Typed history reads constrained to the fork's fixed remote prefix.
//!
//! This module owns prefix checks, request dispatch, and shared result wrapping.
//! Space-specific modules resolve positions, read fields, and validate responses.

mod core;
mod debug;
mod espace;
mod fees;
mod state;

use std::{num::NonZeroU64, sync::Arc};

use cfx_rpc_cfx_types::{Block, Log, Receipt, RewardInfo, Transaction};
use cfx_rpc_eth_types::{
  Log as EthereumLog, Receipt as EthereumReceipt, Transaction as EthereumTransaction,
};
use cfx_types::{Address, H256, Space, U256};
use primitives::{BlockNumber, block::BlockHeight};

use xcfx_rpc_client::EthereumBlock;

use crate::{
  base::REWARD_EPOCH_DELAY,
  fee_history::{FeeHistoryRange, RewardPercentiles},
  native_state,
  service::ForkReadError,
};

use super::RemoteReader;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum HistoryBlockId {
  /// The pivot block of an epoch.
  Epoch(BlockHeight),
  /// A Core execution-order number, or an eSpace epoch number.
  Number(BlockNumber),
  Hash(H256),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum CoreStateQuery {
  Balance(Address),
  Nonce(Address),
  Code(Address),
  Storage { address: Address, position: H256 },
  Admin(Address),
  SponsorInfo(Address),
  StakingBalance(Address),
  DepositList(Address),
  VoteList(Address),
  StorageCollateral(Address),
  Account(Address),
  InterestRate,
  AccumulateInterestRate,
  PosEconomics,
  SupplyInfo,
  CollateralInfo,
  FeeBurnt,
  VoteParams,
  CheckBalance(native_state::BalanceCheckRequest),
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) enum EspaceStateQuery {
  Balance(Address),
  Nonce(Address),
  Code(Address),
  Storage { address: Address, position: H256 },
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) enum HistoryQuery {
  CoreBlockRewards {
    epoch_height: BlockHeight,
  },
  CoreBlockWithPivot {
    hash: H256,
    pivot: H256,
    epoch_height: BlockHeight,
  },
  CoreDebugEpoch {
    epoch_height: BlockHeight,
  },
  CoreDebugBlock {
    hash: H256,
  },
  CoreFeeHistory {
    block_count: NonZeroU64,
    newest_height: BlockHeight,
    reward_percentiles: RewardPercentiles,
  },
  CoreSkippedBlockHashes {
    epoch_height: BlockHeight,
  },
  CoreState {
    epoch_height: BlockHeight,
    query: CoreStateQuery,
  },
  EspaceFeeHistory {
    block_count: NonZeroU64,
    newest_height: BlockHeight,
    reward_percentiles: RewardPercentiles,
  },
  EpochByHash {
    hash: H256,
    require_pivot: bool,
  },
  EspaceState {
    epoch_height: BlockHeight,
    query: EspaceStateQuery,
  },
  EspaceBlockReceipts {
    selector: HistoryBlockId,
  },
  EspaceTransactionByBlockAndIndex {
    selector: HistoryBlockId,
    index: usize,
  },
  Block {
    space: Space,
    selector: HistoryBlockId,
    full_transactions: bool,
  },
  Transaction {
    space: Space,
    hash: H256,
  },
  Receipt {
    space: Space,
    hash: H256,
  },
  Logs {
    space: Space,
    epoch_height: BlockHeight,
  },
}

/// Results shared by callers waiting for the same history request.
#[derive(Clone)]
pub(crate) enum HistoryResult {
  CoreBlockRewards(Arc<[RewardInfo]>),
  CoreBlockWithPivot(Arc<Block>),
  CoreDebugTransactions(Option<Arc<[cfx_rpc_eth_types::WrapTransaction]>>),
  CoreFeeHistory(Arc<FeeHistoryRange>),
  CoreAdmin(Option<Address>),
  CoreSponsorInfo(Arc<native_state::SponsorInfo>),
  CoreDepositList(Arc<Vec<primitives::DepositInfo>>),
  CoreVoteList(Arc<Vec<primitives::VoteStakeInfo>>),
  CoreAccount(Arc<native_state::AccountInfo>),
  CorePosEconomics(Arc<native_state::PosEconomics>),
  CoreSupplyInfo(Arc<native_state::TokenSupplyInfo>),
  CoreCollateralInfo(Arc<native_state::StorageCollateralInfo>),
  CoreVoteParams(Arc<native_state::VoteParams>),
  CoreBalanceCheck(native_state::BalanceCheckResult),
  CoreSkippedBlockHashes(Arc<[H256]>),
  CoreQuantity(U256),
  CoreCode(Arc<Vec<u8>>),
  CoreStorage(Option<H256>),
  EspaceFeeHistory(Arc<FeeHistoryRange>),
  EpochHeight(Option<BlockHeight>),
  EspaceQuantity(U256),
  EspaceCode(Arc<Vec<u8>>),
  EspaceStorage(H256),
  EspaceBlockReceipts(Option<Arc<[EthereumReceipt]>>),
  CoreBlock(Option<Arc<Block>>),
  EspaceBlock(Option<Arc<EthereumBlock>>),
  CoreTransaction(Option<Arc<Transaction>>),
  EspaceTransaction(Option<Arc<EthereumTransaction>>),
  CoreReceipt(Option<Arc<Receipt>>),
  EspaceReceipt(Option<Arc<EthereumReceipt>>),
  CoreLogs(Arc<[Log]>),
  EspaceLogs(Arc<[EthereumLog]>),
}

impl RemoteReader {
  pub(in crate::service) async fn history(
    &self,
    query: HistoryQuery,
  ) -> Result<HistoryResult, ForkReadError> {
    let base_epoch = self.base.anchor.epoch_height;
    let base_block_number = self.base.anchor.pivot_block_number;

    // Numeric requests outside the prefix do not depend on remote availability.
    // Hash requests need a remote lookup before their position can be checked.
    match query {
      HistoryQuery::CoreBlockRewards { epoch_height }
        if epoch_height
          .checked_add(REWARD_EPOCH_DELAY)
          .is_none_or(|paying| paying > base_epoch) =>
      {
        return Err(ForkReadError::Unsupported(
          "historical reward settlement outside the fixed prefix",
        ));
      }
      HistoryQuery::CoreBlockWithPivot { epoch_height, .. } if epoch_height > base_epoch => {
        return Err(ForkReadError::Unsupported("block outside the fixed prefix"));
      }
      HistoryQuery::CoreDebugEpoch { epoch_height } if epoch_height > base_epoch => {
        return Err(ForkReadError::Unsupported(
          "debug epoch outside the fixed prefix",
        ));
      }
      HistoryQuery::CoreSkippedBlockHashes { epoch_height } if epoch_height > base_epoch => {
        return Err(ForkReadError::Unsupported(
          "skipped blocks outside the fixed prefix",
        ));
      }
      HistoryQuery::CoreFeeHistory { newest_height, .. }
      | HistoryQuery::EspaceFeeHistory { newest_height, .. }
        if newest_height > base_epoch =>
      {
        return Err(ForkReadError::Unsupported(
          "fee history outside the fixed prefix",
        ));
      }
      HistoryQuery::CoreState { epoch_height, .. }
      | HistoryQuery::EspaceState { epoch_height, .. }
        if epoch_height > base_epoch =>
      {
        return Err(ForkReadError::Unsupported(
          "historical state outside the fixed prefix",
        ));
      }
      HistoryQuery::EspaceBlockReceipts {
        selector: HistoryBlockId::Epoch(height) | HistoryBlockId::Number(height),
      } if height > base_epoch => {
        return Ok(HistoryResult::EspaceBlockReceipts(None));
      }
      HistoryQuery::EspaceTransactionByBlockAndIndex {
        selector: HistoryBlockId::Epoch(height) | HistoryBlockId::Number(height),
        ..
      } if height > base_epoch => {
        return Ok(HistoryResult::EspaceTransaction(None));
      }
      HistoryQuery::Block {
        space, selector, ..
      } => {
        let outside = match (space, selector) {
          (Space::Native, HistoryBlockId::Number(number)) => number > base_block_number,
          (_, HistoryBlockId::Epoch(height) | HistoryBlockId::Number(height)) => {
            height > base_epoch
          }
          (_, HistoryBlockId::Hash(_)) => false,
        };
        if outside {
          return Ok(match space {
            Space::Native => HistoryResult::CoreBlock(None),
            Space::Ethereum => HistoryResult::EspaceBlock(None),
          });
        }
      }
      HistoryQuery::Logs {
        space,
        epoch_height,
      } if epoch_height > base_epoch => {
        return Ok(match space {
          Space::Native => HistoryResult::CoreLogs(Arc::from([])),
          Space::Ethereum => HistoryResult::EspaceLogs(Arc::from([])),
        });
      }
      _ => {}
    }

    self.validate_base_if_unfinalized().await?;
    let result = self.fetch_history(query).await?;
    // Recheck every successful remote read on unfinalized anchors, including misses and exclusions.
    self.validate_base_if_unfinalized().await?;
    Ok(result)
  }

  async fn fetch_history_epoch(
    &self,
    hash: H256,
    require_pivot: bool,
  ) -> Result<Option<BlockHeight>, ForkReadError> {
    let Some(metadata) = self.rpc.core().cfx_get_block_by_hash(hash, false).await? else {
      return Ok(None);
    };
    if metadata.hash != hash {
      return Err(ForkReadError::InvalidResponse("state block hash"));
    }
    let Some(epoch) = metadata.epoch_number else {
      return Ok(None);
    };
    if epoch > self.base.anchor.epoch_height.into() {
      return Ok(None);
    }
    let height = epoch.as_u64();
    let pivot = self.fetch_historical_pivot(height).await?;
    if require_pivot && pivot.hash != hash {
      return Ok(None);
    }
    if pivot.hash != hash {
      self.fetch_block_at_pivot(height, pivot.hash, hash).await?;
    }
    Ok(Some(height))
  }

  async fn fetch_history(&self, query: HistoryQuery) -> Result<HistoryResult, ForkReadError> {
    Ok(match query {
      HistoryQuery::CoreBlockRewards { epoch_height } => {
        HistoryResult::CoreBlockRewards(self.fetch_core_block_rewards(epoch_height).await?.into())
      }
      HistoryQuery::CoreBlockWithPivot {
        hash,
        pivot,
        epoch_height,
      } => HistoryResult::CoreBlockWithPivot(Arc::new(
        self
          .fetch_core_block_with_pivot(hash, pivot, epoch_height)
          .await?,
      )),
      HistoryQuery::CoreDebugEpoch { epoch_height } => HistoryResult::CoreDebugTransactions(Some(
        self.fetch_core_debug_epoch(epoch_height).await?.into(),
      )),
      HistoryQuery::CoreDebugBlock { hash } => HistoryResult::CoreDebugTransactions(
        self.fetch_core_debug_block(hash).await?.map(Arc::from),
      ),
      HistoryQuery::CoreFeeHistory {
        block_count,
        newest_height,
        reward_percentiles,
      } => HistoryResult::CoreFeeHistory(Arc::new(
        self
          .fetch_core_fee_history(block_count, newest_height, &reward_percentiles)
          .await?,
      )),
      HistoryQuery::CoreSkippedBlockHashes { epoch_height } => {
        HistoryResult::CoreSkippedBlockHashes(self.fetch_core_skipped_blocks(epoch_height).await?)
      }
      HistoryQuery::CoreState {
        epoch_height,
        query,
      } => self.fetch_core_state(epoch_height, query).await?,
      HistoryQuery::EspaceFeeHistory {
        block_count,
        newest_height,
        reward_percentiles,
      } => HistoryResult::EspaceFeeHistory(Arc::new(
        self
          .fetch_espace_fee_history(block_count, newest_height, &reward_percentiles)
          .await?,
      )),
      HistoryQuery::EpochByHash {
        hash,
        require_pivot,
      } => HistoryResult::EpochHeight(self.fetch_history_epoch(hash, require_pivot).await?),
      HistoryQuery::EspaceState {
        epoch_height,
        query,
      } => self.fetch_espace_state(epoch_height, query).await?,
      HistoryQuery::EspaceBlockReceipts { selector } => HistoryResult::EspaceBlockReceipts(
        self
          .fetch_espace_block_receipts(selector)
          .await?
          .map(Arc::from),
      ),
      HistoryQuery::EspaceTransactionByBlockAndIndex { selector, index } => {
        HistoryResult::EspaceTransaction(
          self
            .fetch_espace_transaction_by_block_and_index(selector, index)
            .await?
            .map(Arc::new),
        )
      }
      HistoryQuery::Block {
        space: Space::Native,
        selector,
        full_transactions,
      } => {
        let block = self.fetch_core_block(selector, full_transactions).await?;
        HistoryResult::CoreBlock(block.map(Arc::new))
      }
      HistoryQuery::Block {
        space: Space::Ethereum,
        selector,
        full_transactions,
      } => {
        let block = self.fetch_espace_block(selector, full_transactions).await?;
        HistoryResult::EspaceBlock(block.map(Arc::new))
      }
      HistoryQuery::Transaction {
        space: Space::Native,
        hash,
      } => {
        let transaction = self.fetch_core_transaction(hash).await?;
        HistoryResult::CoreTransaction(transaction.map(Arc::new))
      }
      HistoryQuery::Transaction {
        space: Space::Ethereum,
        hash,
      } => {
        let transaction = self.fetch_espace_transaction(hash).await?;
        HistoryResult::EspaceTransaction(transaction.map(Arc::new))
      }
      HistoryQuery::Receipt {
        space: Space::Native,
        hash,
      } => {
        let receipt = self.fetch_core_receipt(hash).await?;
        HistoryResult::CoreReceipt(receipt.map(Arc::new))
      }
      HistoryQuery::Receipt {
        space: Space::Ethereum,
        hash,
      } => {
        let receipt = self.fetch_espace_receipt(hash).await?;
        HistoryResult::EspaceReceipt(receipt.map(Arc::new))
      }
      HistoryQuery::Logs {
        space: Space::Native,
        epoch_height,
      } => {
        let logs = self.fetch_core_logs(epoch_height).await?;
        HistoryResult::CoreLogs(logs.into())
      }
      HistoryQuery::Logs {
        space: Space::Ethereum,
        epoch_height,
      } => {
        let logs = self.fetch_espace_logs(epoch_height).await?;
        HistoryResult::EspaceLogs(logs.into())
      }
    })
  }
}
