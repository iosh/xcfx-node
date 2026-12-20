use std::sync::Arc;

use cfx_types::{H256, Space};
use thiserror::Error;

use crate::{
  node::{MiningCause, NodeEvent, RequestError},
  runtime::{
    BlockRegistration, BlockTransactionInput, BranchBlockRequest, ChainChange, ReorgError,
  },
};

use super::NodeCall;

#[derive(Debug, Error)]
pub(crate) enum ReorgExecutionError {
  #[error(transparent)]
  Reorg(#[from] ReorgError),
  #[error(transparent)]
  Request(#[from] RequestError),
}

impl NodeCall<'_, '_> {
  /// Emits only published changes. A no-op does not wake chain consumers.
  fn publish_chain_change(&mut self, change: ChainChange) -> Arc<ChainChange> {
    if change.history().removed().is_empty() && change.history().added().is_empty() {
      return Arc::new(change);
    }
    let inserted = change
      .reinserted()
      .iter()
      .map(|hash| {
        self
          .worker
          .node
          .runtime()
          .pool_transaction_by_hash(*hash)
          .expect("a reinserted transaction remains in the published pool")
          .clone()
      })
      .collect();
    self.worker.history_changed(self.id, change, inserted)
  }

  pub(crate) fn create_branch_block(
    &mut self,
    parent: H256,
    referees: Vec<H256>,
    transactions: Vec<BlockTransactionInput>,
    timestamp: Option<u64>,
    space: Space,
  ) -> Result<H256, ReorgError> {
    let registration = self.worker.node.runtime_mut().create_branch_block(
      BranchBlockRequest {
        parent,
        referees,
        transactions,
        timestamp,
      },
      space,
    )?;
    match registration {
      BlockRegistration::Existing(hash) => Ok(hash),
      BlockRegistration::Added(block) => {
        let hash = block.hash();
        let _ = self.worker.events.send(NodeEvent::BlockAccepted {
          call: self.id,
          block,
        });
        Ok(hash)
      }
    }
  }

  pub(crate) fn switch_pivot(&mut self, pivot: H256) -> Result<Arc<ChainChange>, ReorgError> {
    let change = self.worker.node.runtime_mut().switch_pivot(pivot)?;
    Ok(self.publish_chain_change(change))
  }

  pub(crate) fn rollback(&mut self, depth: u64) -> Result<(), ReorgError> {
    let change = self.worker.node.runtime_mut().rollback(depth)?;
    self.publish_chain_change(change);
    Ok(())
  }

  pub(crate) fn reorg(
    &mut self,
    depth: u64,
    transactions: Vec<(BlockTransactionInput, u64)>,
    space: Space,
  ) -> Result<(), ReorgExecutionError> {
    let change = {
      let Some(mut execution) =
        self
          .worker
          .node
          .runtime_mut()
          .begin_reorg(depth, transactions, space)?
      else {
        return Ok(());
      };
      loop {
        self
          .worker
          .lifecycle
          .begin(&[self.message_cancel, self.call_cancel])?;
        match execution.next() {
          Some(result) => result?,
          None => break,
        }
      }
      let prepared = execution.prepare_commit()?;
      self
        .worker
        .lifecycle
        .begin(&[self.message_cancel, self.call_cancel])?;
      prepared.commit()
    };
    self.publish_chain_change(change);
    Ok(())
  }

  pub(crate) fn mine_with_referees(&mut self, referees: Vec<H256>) -> Result<H256, ReorgError> {
    let outcome = self
      .worker
      .node
      .runtime_mut()
      .mine_with_referees(referees)?;
    let hash = outcome.change.history().new_head().epoch_id();
    self.worker.committed(MiningCause::Manual(self.id), outcome);
    Ok(hash)
  }
}
