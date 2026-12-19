use std::sync::Arc;

use cfx_addr::Network;
use cfx_rpc_cfx_types::address::{UnexpectedRpcAddressNetwork, check_rpc_address_network};
use cfx_types::{H256, Space};
use thiserror::Error;

use crate::{
  node::{MiningCause, NodeEvent, RequestError},
  runtime::{
    BlockRegistration, BlockTransactionInput, BranchBlockRequest, ChainChange, ReorgError,
  },
};
use xcfx_execution::transaction_request::TransactionRequest;
use xcfx_fork::base::network;

use super::{NodeCall, core::NativeTransactionRequest};

/// Keeps Core address networks until the operation reaches the instance owner.
pub(crate) enum TransactionInput {
  Raw(Vec<u8>),
  Native(NativeTransactionRequest),
  Ethereum(TransactionRequest),
}

#[derive(Debug, Error)]
pub(crate) enum ChainControlError {
  #[error("{0}")]
  Network(UnexpectedRpcAddressNetwork),
  #[error("{error}")]
  Operation {
    #[source]
    error: Box<ReorgError>,
    network: Network,
  },
  #[error(transparent)]
  Request(#[from] RequestError),
}

impl ChainControlError {
  fn operation(error: ReorgError, network: Network) -> Self {
    Self::Operation {
      error: Box::new(error),
      network,
    }
  }
}

impl TransactionInput {
  fn into_runtime(
    self,
    network: &Network,
  ) -> Result<BlockTransactionInput, UnexpectedRpcAddressNetwork> {
    match self {
      Self::Raw(raw) => Ok(BlockTransactionInput::Raw(raw)),
      Self::Native(input) => {
        let (request, supplied_network) = input.into_parts();
        check_rpc_address_network(supplied_network, network)?;
        Ok(BlockTransactionInput::Request(Box::new(request)))
      }
      Self::Ethereum(request) => Ok(BlockTransactionInput::Request(Box::new(request))),
    }
  }
}

impl NodeCall<'_, '_> {
  /// Emits only published changes. A no-op does not wake chain consumers.
  fn publish_chain_change(self, change: ChainChange) -> Arc<ChainChange> {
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
    self,
    parent: H256,
    referees: Vec<H256>,
    transactions: Vec<TransactionInput>,
    timestamp: Option<u64>,
    space: Space,
  ) -> Result<H256, ChainControlError> {
    let network = network(self.worker.node.runtime().network_id());
    let transactions = transactions
      .into_iter()
      .map(|input| input.into_runtime(&network))
      .collect::<Result<_, _>>()
      .map_err(ChainControlError::Network)?;
    let registration = self
      .worker
      .node
      .runtime_mut()
      .create_branch_block(
        BranchBlockRequest {
          parent,
          referees,
          transactions,
          timestamp,
        },
        space,
      )
      .map_err(|error| ChainControlError::operation(error, network))?;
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

  pub(crate) fn switch_pivot(self, pivot: H256) -> Result<Arc<ChainChange>, ChainControlError> {
    let network = network(self.worker.node.runtime().network_id());
    let change = self
      .worker
      .node
      .runtime_mut()
      .switch_pivot(pivot)
      .map_err(|error| ChainControlError::operation(error, network))?;
    Ok(self.publish_chain_change(change))
  }

  pub(crate) fn rollback(self, depth: u64) -> Result<Arc<ChainChange>, ChainControlError> {
    let network = network(self.worker.node.runtime().network_id());
    let change = self
      .worker
      .node
      .runtime_mut()
      .rollback(depth)
      .map_err(|error| ChainControlError::operation(error, network))?;
    Ok(self.publish_chain_change(change))
  }

  pub(crate) fn reorg(
    self,
    depth: u64,
    transactions: Vec<(TransactionInput, u64)>,
    space: Space,
  ) -> Result<(), ChainControlError> {
    let network = network(self.worker.node.runtime().network_id());
    let transactions = transactions
      .into_iter()
      .map(|(input, offset)| {
        input
          .into_runtime(&network)
          .map(|transaction| (transaction, offset))
      })
      .collect::<Result<_, _>>()
      .map_err(ChainControlError::Network)?;
    let operation_error = |error| ChainControlError::operation(error, network);
    let change = {
      let Some(mut execution) = self
        .worker
        .node
        .runtime_mut()
        .begin_reorg(depth, transactions, space)
        .map_err(operation_error)?
      else {
        return Ok(());
      };
      loop {
        self
          .worker
          .lifecycle
          .begin(&[self.message_cancel, self.call_cancel])?;
        match execution.next() {
          Some(result) => result.map_err(operation_error)?,
          None => break,
        }
      }
      let prepared = execution.prepare_commit().map_err(operation_error)?;
      self
        .worker
        .lifecycle
        .begin(&[self.message_cancel, self.call_cancel])?;
      prepared.commit()
    };
    self.publish_chain_change(change);
    Ok(())
  }

  pub(crate) fn mine_with_referees(self, referees: Vec<H256>) -> Result<H256, ChainControlError> {
    let network = network(self.worker.node.runtime().network_id());
    let outcome = self
      .worker
      .node
      .runtime_mut()
      .mine_with_referees(referees)
      .map_err(|error| ChainControlError::operation(error, network))?;
    let hash = outcome.change.history().new_head().epoch_id();
    self.worker.committed(MiningCause::Manual(self.id), outcome);
    Ok(hash)
  }
}
