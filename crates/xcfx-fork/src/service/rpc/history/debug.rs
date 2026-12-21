//! Raw-block debug transactions are checked inside the fixed Core history prefix.

use std::{collections::HashSet, sync::Arc};

use cfx_rpc_cfx_types::{BlockTransactions, EpochNumber};
use cfx_rpc_eth_types::WrapTransaction;
use cfx_types::{H256, Space, U256};
use primitives::TransactionWithSignature;
use tokio::task::JoinSet;
use xcfx_rpc_client::ConfluxRpcClient;

use super::{
  super::unwrap_subtask_join,
  {ForkReadError, RemoteReader},
};

const MAX_DEBUG_BLOCK_FANOUT: usize = 8;

impl RemoteReader {
  pub(super) async fn fetch_core_debug_epoch(
    &self,
    height: u64,
  ) -> Result<Vec<WrapTransaction>, ForkReadError> {
    let (pivot, hashes) = self.fetch_epoch_pivot_and_hashes(height).await?;

    if hashes.len() <= 1 {
      let Some(hash) = hashes.into_iter().next() else {
        return Ok(Vec::new());
      };
      return fetch_debug_transactions_at_pivot(&self.rpc, hash, height, pivot.hash).await;
    }

    let mut ordered: Vec<Option<Vec<WrapTransaction>>> = vec![None; hashes.len()];
    let mut next_index = 0usize;
    let mut tasks = JoinSet::new();

    while next_index < hashes.len() || !tasks.is_empty() {
      while next_index < hashes.len() && tasks.len() < MAX_DEBUG_BLOCK_FANOUT {
        let index = next_index;
        next_index += 1;
        let hash = hashes[index];
        let rpc = self.rpc.clone();
        let pivot_hash = pivot.hash;
        let permits = Arc::clone(&self.subtask_permits);
        tasks.spawn(async move {
          let _permit = permits
            .acquire_owned()
            .await
            .expect("fork subtask semaphore is never closed");
          let txs = fetch_debug_transactions_at_pivot(&rpc, hash, height, pivot_hash).await?;
          Ok::<(usize, Vec<WrapTransaction>), ForkReadError>((index, txs))
        });
      }
      let joined = tasks
        .join_next()
        .await
        .expect("nonempty debug-epoch task set must yield");
      let (index, txs) = unwrap_subtask_join(joined)?;
      ordered[index] = Some(txs);
    }

    let mut transactions = Vec::new();
    for block_txs in ordered.into_iter().flatten() {
      transactions.extend(block_txs);
    }
    Ok(transactions)
  }

  pub(super) async fn fetch_core_debug_block(
    &self,
    hash: H256,
  ) -> Result<Option<Vec<WrapTransaction>>, ForkReadError> {
    let Some(block) = self.rpc.core().cfx_get_block_by_hash(hash, false).await? else {
      return Ok(None);
    };

    if block.hash != hash {
      return Err(ForkReadError::InvalidResponse("debug block hash"));
    }

    let Some(epoch) = block.epoch_number else {
      return Ok(None);
    };

    if epoch > U256::from(self.base.anchor.epoch_height) {
      return Ok(None);
    }

    let height = epoch.as_u64();
    let (pivot, hashes) = self.fetch_epoch_pivot_and_hashes(height).await?;

    if !hashes.contains(&hash) {
      let skipped = self
        .rpc
        .core()
        .cfx_get_skipped_blocks_by_epoch(EpochNumber::Num(height.into()))
        .await?;
      let mut known: HashSet<_> = hashes.into_iter().collect();
      if skipped
        .iter()
        .any(|skipped_hash| !known.insert(*skipped_hash))
      {
        return Err(ForkReadError::InvalidResponse("skipped epoch block set"));
      }
      return if skipped.contains(&hash) {
        Ok(Some(Vec::new()))
      } else {
        Ok(None)
      };
    }

    Ok(Some(
      fetch_debug_transactions_at_pivot(&self.rpc, hash, height, pivot.hash).await?,
    ))
  }
}

async fn fetch_debug_transactions_at_pivot(
  rpc: &ConfluxRpcClient,
  hash: H256,
  height: u64,
  pivot: H256,
) -> Result<Vec<WrapTransaction>, ForkReadError> {
  let (block, transactions) = tokio::try_join!(
    async {
      let block = rpc
        .core()
        .cfx_get_block_by_hash_with_pivot_assumption(hash, pivot, height.into())
        .await
        .map_err(ForkReadError::from)?;
      if block.hash != hash || block.epoch_number != Some(height.into()) {
        return Err(ForkReadError::InvalidResponse("block execution identity"));
      }
      Ok(block)
    },
    async {
      rpc
        .core()
        .debug_get_transactions_by_block(hash)
        .await
        .map_err(ForkReadError::from)
    },
  )?;

  let BlockTransactions::Full(native) = block.transactions else {
    return Err(ForkReadError::InvalidResponse(
      "debug block Native transactions",
    ));
  };

  let mut native = native.iter();
  let mut espace_index = U256::zero();

  for transaction in &transactions {
    match transaction {
      WrapTransaction::NativeTransaction(transaction) => {
        if native.next() != Some(transaction) {
          return Err(ForkReadError::InvalidResponse(
            "debug Native transaction membership",
          ));
        }
      }

      WrapTransaction::EthTransaction(transaction) => {
        if transaction.block_hash != Some(pivot)
          || transaction.block_number != Some(height.into())
          || transaction.transaction_index != Some(espace_index)
        {
          return Err(ForkReadError::InvalidResponse(
            "debug eSpace transaction position",
          ));
        }

        if let Some(raw) = &transaction.raw {
          let decoded = TransactionWithSignature::from_raw(&raw.0)
            .map_err(|_| ForkReadError::InvalidResponse("debug eSpace transaction encoding"))?;

          if decoded.hash() != transaction.hash || decoded.space() != Space::Ethereum {
            return Err(ForkReadError::InvalidResponse(
              "debug eSpace transaction identity",
            ));
          }
        }

        espace_index += U256::one();
      }
    }
  }

  if native.next().is_some() {
    return Err(ForkReadError::InvalidResponse(
      "incomplete debug Native transactions",
    ));
  }

  Ok(transactions)
}
