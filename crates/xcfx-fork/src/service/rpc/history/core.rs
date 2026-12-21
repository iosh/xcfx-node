//! Core history reads with block and transaction positions bound to a pivot.
//!
//! The parent module owns the surrounding fork-base checks. Each read here
//! resolves and validates the Core-specific position within that boundary.

use std::{collections::HashSet, sync::Arc};

use cfx_rpc_cfx_types::{
  Block, BlockTransactions, EpochNumber, Log, Receipt, RewardInfo, Transaction,
};
use cfx_types::{H256, Space, U256};
use primitives::{TransactionStatus, block::BlockHeight};
use tokio::task::JoinSet;

use crate::base::cip37_network;

use super::{
  super::unwrap_subtask_join,
  {ForkReadError, HistoryBlockId, RemoteReader},
};

// The Core RPC filter accepts at most 128 block hashes.
const MAX_CORE_LOG_BLOCK_HASHES: usize = 128;
const MAX_LOG_CHUNK_FANOUT: usize = 8;

impl RemoteReader {
  pub(super) async fn fetch_core_block_rewards(
    &self,
    epoch_height: BlockHeight,
  ) -> Result<Vec<RewardInfo>, ForkReadError> {
    let ((_, hashes), results) =
      tokio::try_join!(self.fetch_epoch_pivot_and_hashes(epoch_height), async {
        self
          .rpc
          .core()
          .cfx_get_block_reward_info(EpochNumber::Num(epoch_height.into()))
          .await
          .map_err(ForkReadError::from)
      },)?;
    let members: HashSet<_> = hashes.into_iter().collect();
    let expected_network = cip37_network(self.base.anchor.network.network_id);
    let mut seen = HashSet::new();
    for reward in &results {
      if !members.contains(&reward.block_hash) || !seen.insert(reward.block_hash) {
        return Err(ForkReadError::InvalidResponse(
          "historical reward block membership",
        ));
      }
      if reward.author.network != expected_network {
        return Err(ForkReadError::InvalidResponse(
          "historical reward author network",
        ));
      }
      if reward
        .base_reward
        .checked_add(reward.tx_fee)
        .is_none_or(|minimum| reward.total_reward < minimum)
      {
        return Err(ForkReadError::InvalidResponse("historical reward amounts"));
      }
    }
    Ok(results)
  }

  pub(super) async fn fetch_core_skipped_blocks(
    &self,
    epoch_height: BlockHeight,
  ) -> Result<Arc<[H256]>, ForkReadError> {
    let ((_, ordered), skipped) =
      tokio::try_join!(self.fetch_epoch_pivot_and_hashes(epoch_height), async {
        self
          .rpc
          .core()
          .cfx_get_skipped_blocks_by_epoch(EpochNumber::Num(epoch_height.into()))
          .await
          .map_err(ForkReadError::from)
      },)?;
    let mut known: HashSet<_> = ordered.into_iter().collect();
    if skipped.iter().any(|hash| !known.insert(*hash)) {
      return Err(ForkReadError::InvalidResponse("skipped epoch block set"));
    }
    Ok(skipped.into())
  }

  pub(super) async fn fetch_core_block(
    &self,
    selector: HistoryBlockId,
    full_transactions: bool,
  ) -> Result<Option<Block>, ForkReadError> {
    let Some(block) = self.fetch_core_history_block(selector).await? else {
      return Ok(None);
    };
    Ok(Some(project_block_transactions(block, full_transactions)?))
  }

  pub(super) async fn fetch_core_block_with_pivot(
    &self,
    hash: H256,
    pivot: H256,
    epoch_height: BlockHeight,
  ) -> Result<Block, ForkReadError> {
    let (historical_pivot, metadata) =
      tokio::try_join!(self.fetch_historical_pivot(epoch_height), async {
        self
          .rpc
          .core()
          .cfx_get_block_by_hash(hash, false)
          .await
          .map_err(ForkReadError::from)
      },)?;
    if historical_pivot.hash != pivot {
      return Err(ForkReadError::PivotAssumption);
    }
    let Some(metadata) = metadata else {
      return Err(ForkReadError::PivotAssumption);
    };
    if metadata.hash != hash {
      return Err(ForkReadError::InvalidResponse("historical block hash"));
    }
    if metadata.epoch_number != Some(epoch_height.into()) {
      return Err(ForkReadError::PivotAssumption);
    }
    let block = self.fetch_block_at_pivot(epoch_height, pivot, hash).await?;
    project_block_transactions(block, true)
  }

  pub(super) async fn fetch_core_transaction(
    &self,
    hash: H256,
  ) -> Result<Option<Transaction>, ForkReadError> {
    let Some(transaction) = self.rpc.core().cfx_get_transaction_by_hash(hash).await? else {
      return Ok(None);
    };
    if transaction.hash != hash {
      return Err(ForkReadError::InvalidResponse("transaction hash"));
    }

    // The same hash can occur in multiple blocks, including skipped copies.
    // Preserve the RPC-selected position when reloading under a fixed pivot.
    let (block_hash, transaction_index) =
      match (transaction.block_hash, transaction.transaction_index) {
        (None, None) => return Ok(None),
        (Some(block_hash), Some(index)) => (block_hash, index),
        _ => {
          return Err(ForkReadError::InvalidResponse(
            "incomplete transaction position",
          ));
        }
      };
    let metadata = self
      .rpc
      .core()
      .cfx_get_block_by_hash(block_hash, false)
      .await?
      .ok_or(ForkReadError::InvalidResponse("transaction block"))?;
    if metadata.hash != block_hash {
      return Err(ForkReadError::InvalidResponse("transaction block hash"));
    }

    let Some(block) = self.fetch_core_block_from_metadata(metadata).await? else {
      return Ok(None);
    };
    let BlockTransactions::Full(transactions) = block.transactions else {
      return Err(ForkReadError::InvalidResponse("full block transactions"));
    };
    // Core RPC indexes include skipped Native transactions and exclude eSpace.
    let index = usize::try_from(transaction_index.as_u64())
      .map_err(|_| ForkReadError::InvalidResponse("transaction index"))?;
    let transaction = transactions
      .into_iter()
      .nth(index)
      .ok_or(ForkReadError::InvalidResponse("transaction index"))?;
    if transaction.hash != hash
      || transaction.block_hash != Some(block_hash)
      || transaction.transaction_index != Some(transaction_index)
    {
      return Err(ForkReadError::InvalidResponse(
        "transaction block membership",
      ));
    }
    Ok(Some(transaction))
  }

  pub(super) async fn fetch_core_receipt(
    &self,
    hash: H256,
  ) -> Result<Option<Receipt>, ForkReadError> {
    let Some(receipt) = self.rpc.core().cfx_get_transaction_receipt(hash).await? else {
      return Ok(None);
    };
    if receipt.transaction_hash != hash {
      return Err(ForkReadError::InvalidResponse("receipt transaction hash"));
    }
    let epoch = receipt
      .epoch_number
      .ok_or(ForkReadError::InvalidResponse("receipt epoch"))?;
    if epoch > self.base.anchor.epoch_height.into() {
      return Ok(None);
    }

    // Preserve both coordinates: a hash alone can identify a skipped duplicate.
    let block_hash = receipt.block_hash;
    let transaction_index = receipt.index;
    let epoch_height = epoch.as_u64();
    let pivot = self.fetch_historical_pivot(epoch_height).await?;
    let receipts = self
      .fetch_receipts_at_pivot(epoch_height, pivot.hash, false)
      .await?;

    // Epoch receipts are grouped by block, including empty groups. Locate the
    // original block before applying its Native transaction index.
    let (_, block_receipts) = receipts
      .block_hashes
      .into_iter()
      .zip(receipts.receipts)
      .find(|(hash, _)| *hash == block_hash)
      .ok_or(ForkReadError::InvalidResponse("receipt block membership"))?;
    let index = usize::try_from(transaction_index.as_u64())
      .map_err(|_| ForkReadError::InvalidResponse("receipt transaction index"))?;
    let receipt = block_receipts
      .into_iter()
      .nth(index)
      .ok_or(ForkReadError::InvalidResponse("receipt transaction index"))?;
    if receipt.transaction_hash != hash || receipt.index != transaction_index {
      return Err(ForkReadError::InvalidResponse(
        "receipt transaction identity",
      ));
    }
    // A transaction receipt must describe execution, not a skipped occurrence.
    if receipt.outcome_status == TransactionStatus::Skipped.in_space(Space::Native).into() {
      return Err(ForkReadError::InvalidResponse(
        "skipped transaction receipt",
      ));
    }
    Ok(Some(receipt))
  }

  pub(super) async fn fetch_core_logs(
    &self,
    epoch_height: BlockHeight,
  ) -> Result<Vec<Log>, ForkReadError> {
    let (_, hashes) = self.fetch_epoch_pivot_and_hashes(epoch_height).await?;
    let chunks: Vec<Vec<H256>> = hashes
      .chunks(MAX_CORE_LOG_BLOCK_HASHES)
      .map(<[H256]>::to_vec)
      .collect();

    if chunks.len() <= 1 {
      let Some(chunk) = chunks.into_iter().next() else {
        return Ok(Vec::new());
      };
      let raw = self.rpc.core().cfx_get_logs(chunk.clone()).await?;
      return validate_core_log_chunk(epoch_height, &chunk, raw);
    }

    let mut ordered_chunks: Vec<Option<Vec<Log>>> = vec![None; chunks.len()];
    let mut next_index = 0usize;
    let mut tasks = JoinSet::new();

    while next_index < chunks.len() || !tasks.is_empty() {
      while next_index < chunks.len() && tasks.len() < MAX_LOG_CHUNK_FANOUT {
        let index = next_index;
        next_index += 1;
        let chunk = chunks[index].clone();
        let rpc = self.rpc.clone();
        let permits = Arc::clone(&self.subtask_permits);
        tasks.spawn(async move {
          let _permit = permits
            .acquire_owned()
            .await
            .expect("fork subtask semaphore is never closed");
          let raw = rpc
            .core()
            .cfx_get_logs(chunk.clone())
            .await
            .map_err(ForkReadError::from)?;
          let validated = validate_core_log_chunk(epoch_height, &chunk, raw)?;
          Ok::<(usize, Vec<Log>), ForkReadError>((index, validated))
        });
      }
      let joined = tasks
        .join_next()
        .await
        .expect("nonempty log chunk task set must yield");
      let (index, chunk_logs) = unwrap_subtask_join(joined)?;
      ordered_chunks[index] = Some(chunk_logs);
    }

    let mut logs = Vec::new();
    for chunk_logs in ordered_chunks.into_iter().flatten() {
      logs.extend(chunk_logs);
    }
    Ok(logs)
  }

  async fn fetch_core_history_block(
    &self,
    selector: HistoryBlockId,
  ) -> Result<Option<Block>, ForkReadError> {
    match selector {
      HistoryBlockId::Epoch(epoch_height) => {
        let pivot = self.fetch_historical_pivot(epoch_height).await?;
        let block = self
          .fetch_block_at_pivot(epoch_height, pivot.hash, pivot.hash)
          .await?;
        if block.block_number != Some(pivot.block_number.into()) {
          return Err(ForkReadError::InvalidResponse(
            "historical pivot block number",
          ));
        }
        Ok(Some(block))
      }
      HistoryBlockId::Number(number) => {
        let Some(metadata) = self
          .rpc
          .core()
          .cfx_get_block_by_block_number(number.into(), false)
          .await?
        else {
          return Ok(None);
        };
        if metadata.block_number != Some(number.into()) {
          return Err(ForkReadError::InvalidResponse("historical block number"));
        }
        if metadata.epoch_number.is_none() {
          return Err(ForkReadError::InvalidResponse("numbered block epoch"));
        }
        let block = self.fetch_core_block_from_metadata(metadata).await?;
        if block
          .as_ref()
          .is_some_and(|block| block.block_number != Some(number.into()))
        {
          return Err(ForkReadError::InvalidResponse(
            "historical block number changed",
          ));
        }
        Ok(block)
      }
      HistoryBlockId::Hash(hash) => {
        let Some(metadata) = self.rpc.core().cfx_get_block_by_hash(hash, false).await? else {
          return Ok(None);
        };
        if metadata.hash != hash {
          return Err(ForkReadError::InvalidResponse("historical block hash"));
        }
        self.fetch_core_block_from_metadata(metadata).await
      }
    }
  }

  async fn fetch_core_block_from_metadata(
    &self,
    metadata: Block,
  ) -> Result<Option<Block>, ForkReadError> {
    let Some(epoch) = metadata.epoch_number else {
      return Ok(None);
    };
    if epoch > self.base.anchor.epoch_height.into() {
      return Ok(None);
    }

    // Metadata only locates the epoch. Reload with its pivot assumption so
    // execution-dependent fields belong to the selected historical ordering.
    let epoch_height = epoch.as_u64();
    let pivot = self.fetch_historical_pivot(epoch_height).await?;
    let block = self
      .fetch_block_at_pivot(epoch_height, pivot.hash, metadata.hash)
      .await?;
    // A skipped block can belong to an epoch without an execution-order number.
    if block
      .block_number
      .is_some_and(|number| number > self.base.anchor.pivot_block_number.into())
    {
      return Err(ForkReadError::InvalidResponse(
        "historical block number exceeds fork base",
      ));
    }
    Ok(Some(block))
  }
}

fn validate_core_log_chunk(
  epoch_height: BlockHeight,
  chunk: &[H256],
  raw: Vec<Log>,
) -> Result<Vec<Log>, ForkReadError> {
  let mut previous: Option<(usize, U256)> = None;
  let mut logs = Vec::with_capacity(raw.len());
  for log in raw {
    if log.epoch_number != Some(epoch_height.into()) {
      return Err(ForkReadError::InvalidResponse("Core log position"));
    }
    let block_index = log
      .block_hash
      .and_then(|hash| chunk.iter().position(|expected| *expected == hash))
      .ok_or(ForkReadError::InvalidResponse("Core log position"))?;
    let log_index = log
      .log_index
      .ok_or(ForkReadError::InvalidResponse("Core log index"))?;
    // This request has no address or topic predicate. Every nonempty block
    // starts at zero, and its logs must be consecutive and in execution order.
    let expected_index = match previous {
      Some((block, index)) if block == block_index => index.checked_add(U256::one()),
      Some((block, _)) if block > block_index => None,
      _ => Some(U256::zero()),
    };
    if expected_index != Some(log_index) {
      return Err(ForkReadError::InvalidResponse("Core log order"));
    }
    previous = Some((block_index, log_index));
    logs.push(log);
  }
  Ok(logs)
}

fn project_block_transactions(mut block: Block, full: bool) -> Result<Block, ForkReadError> {
  // Pivot-assumption reads return full transactions. Validate the response
  // before projecting it to hashes for metadata-only callers.
  let BlockTransactions::Full(transactions) = &block.transactions else {
    return Err(ForkReadError::InvalidResponse("full block transactions"));
  };
  if !full {
    block.transactions = BlockTransactions::Hashes(
      transactions
        .iter()
        .map(|transaction| transaction.hash)
        .collect(),
    );
  }
  Ok(block)
}
