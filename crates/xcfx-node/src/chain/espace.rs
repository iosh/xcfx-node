//! Stable eSpace projections of local epoch artifacts.

mod phantom;

use std::sync::Arc;

use cfx_executor::machine::Machine;
use cfx_types::{AddressSpaceUtil, Bloom, H256, Space, U256};
use primitives::{
  BlockHeader, BlockNumber, LogEntry, Receipt, SignedTransaction, TransactionStatus,
  block::BlockHeight, transaction::eth_transaction::Eip155Transaction,
};

use xcfx_execution::runtime_transaction::RuntimeTransaction;

use super::{EpochArtifacts, EpochBlock, EpochRecord, EpochTransactionIndex};
use phantom::{PhantomTransaction, recover_phantom};

struct PhantomExecution {
  transaction: SignedTransaction,
  receipt: Receipt,
}

impl PhantomExecution {
  fn from_recovered(
    phantom: PhantomTransaction,
    chain_id: u32,
    accumulated_gas_used: U256,
  ) -> Self {
    let PhantomTransaction {
      sender,
      nonce,
      action,
      value,
      data,
      log_bloom,
      logs,
      outcome_status,
    } = phantom;
    let transaction = Eip155Transaction {
      nonce,
      action,
      value,
      data,
      chain_id: Some(chain_id),
      gas: U256::zero(),
      gas_price: U256::zero(),
    }
    .fake_sign_phantom(sender.with_space(Space::Ethereum));

    Self {
      transaction,
      receipt: Receipt {
        accumulated_gas_used,
        log_bloom,
        logs,
        outcome_status,
        ..Default::default()
      },
    }
  }
}

struct ProjectedTransaction {
  source: EpochTransactionIndex,
  first_log_index: usize,
  execution: ProjectedExecution,
}

enum ProjectedExecution {
  Original { accumulated_gas_used: U256 },
  Phantom(Box<PhantomExecution>),
}

impl ProjectedTransaction {
  fn transaction<'a>(&'a self, artifacts: &'a EpochArtifacts) -> EspaceTransactionRef<'a> {
    match &self.execution {
      ProjectedExecution::Original { .. } => {
        EspaceTransactionRef::Original(artifacts.transaction(self.source))
      }
      ProjectedExecution::Phantom(execution) => {
        EspaceTransactionRef::Phantom(&execution.transaction)
      }
    }
  }

  fn receipt<'a>(&'a self, artifacts: &'a EpochArtifacts) -> EspaceReceiptRef<'a> {
    match &self.execution {
      ProjectedExecution::Original {
        accumulated_gas_used,
      } => {
        let result = artifacts.transaction_receipt(self.source);
        EspaceReceiptRef {
          receipt: result.receipt(),
          accumulated_gas_used: *accumulated_gas_used,
          execution_error_message: result.execution_error_message(),
        }
      }
      ProjectedExecution::Phantom(execution) => EspaceReceiptRef {
        receipt: &execution.receipt,
        accumulated_gas_used: execution.receipt.accumulated_gas_used,
        // Cross-space events provide an outcome, but no VM error text.
        execution_error_message: None,
      },
    }
  }

  fn hash(&self, artifacts: &EpochArtifacts) -> H256 {
    self.transaction(artifacts).hash()
  }

  fn accumulated_gas_used(&self) -> U256 {
    match &self.execution {
      ProjectedExecution::Original {
        accumulated_gas_used,
      } => *accumulated_gas_used,
      ProjectedExecution::Phantom(execution) => execution.receipt.accumulated_gas_used,
    }
  }
}

/// Ordinary transactions borrow their epoch's artifacts; only phantom entries own
/// derived transactions and receipts. Genesis has an empty eSpace projection.
#[derive(Default)]
pub(super) struct EspaceProjection {
  transactions: Vec<ProjectedTransaction>,
  bloom: Bloom,
  total_gas_limit: U256,
}

impl EspaceProjection {
  /// Borrows transaction receipts whose block owner has established correspondence.
  pub(super) fn from_executed_epoch(
    machine: &Machine,
    start_block_number: BlockNumber,
    epoch_height: BlockHeight,
    blocks: &[EpochBlock],
  ) -> Self {
    Self::try_from_executed_epoch(machine, start_block_number, epoch_height, blocks)
      .expect("local execution must produce a valid eSpace projection")
  }

  pub(super) fn try_from_executed_epoch(
    machine: &Machine,
    start_block_number: BlockNumber,
    epoch_height: BlockHeight,
    blocks: &[EpochBlock],
  ) -> Result<Self, &'static str> {
    let params = machine.params();
    let chain_id = params
      .chain_id
      .read()
      .get_chain_id(epoch_height)
      .in_evm_space();
    let mut projection = Self::default();
    let mut accumulated_gas_used = U256::zero();
    let mut first_log_index = 0;

    for (block_index, epoch_block) in blocks.iter().enumerate() {
      let block = epoch_block.runtime_block();
      let block_number = start_block_number
        .checked_add(block_index as u64)
        .ok_or("Core block number overflow")?;
      let spec = machine.spec(block_number, epoch_height);
      projection.total_gas_limit = projection
        .total_gas_limit
        .checked_add(
          block
            .header()
            .espace_gas_limit(params.can_pack_evm_transaction(block.header().height())),
        )
        .ok_or("eSpace block gas limit overflow")?;

      // Upstream carries the last projected cumulative value between blocks.
      // A normal receipt's value includes both Spaces in its original block.
      let gas_used_offset = accumulated_gas_used;
      for result in epoch_block.transaction_receipts() {
        let transaction = result.transaction();
        let receipt = result.receipt();
        let source = EpochTransactionIndex {
          block_index,
          transaction_index: result.block_transaction_index(),
        };
        match transaction.space() {
          Space::Ethereum if !receipt.tx_skipped() => {
            accumulated_gas_used = gas_used_offset
              .checked_add(receipt.accumulated_gas_used)
              .ok_or("eSpace receipt gas overflow")?;
            projection.bloom.accrue_bloom(&receipt.log_bloom);
            projection.transactions.push(ProjectedTransaction {
              source,
              first_log_index,
              execution: ProjectedExecution::Original {
                accumulated_gas_used,
              },
            });
            first_log_index += receipt.logs.len();
          }
          Space::Native if receipt.tx_success() && spec.cip90 => {
            for phantom in recover_phantom(&receipt.logs, transaction.hash())? {
              let execution =
                PhantomExecution::from_recovered(phantom, chain_id, accumulated_gas_used);
              projection.bloom.accrue_bloom(&execution.receipt.log_bloom);
              let log_count = execution.receipt.logs.len();
              projection.transactions.push(ProjectedTransaction {
                source,
                first_log_index,
                execution: ProjectedExecution::Phantom(Box::new(execution)),
              });
              first_log_index += log_count;
            }
          }
          Space::Native | Space::Ethereum => {}
        }
      }
    }

    Ok(projection)
  }

  fn first_per_source(&self) -> impl Iterator<Item = &ProjectedTransaction> {
    self
      .transactions
      .chunk_by(|left, right| left.source == right.source)
      .map(|group| &group[0])
  }

  pub(super) fn transactions<'a>(
    &'a self,
    artifacts: &'a EpochArtifacts,
  ) -> impl Iterator<Item = EspaceTransactionRef<'a>> + 'a {
    self
      .transactions
      .iter()
      .map(move |transaction| transaction.transaction(artifacts))
  }
}

impl EpochArtifacts {
  /// Each contributing transaction appears once, in execution order.
  pub(crate) fn espace_projection_sources(
    &self,
  ) -> impl Iterator<Item = EpochTransactionIndex> + '_ {
    self.espace.first_per_source().map(|entry| entry.source)
  }
}

/// Pins one local epoch's eSpace block, independently of later history changes.
/// This view does not imply that the epoch is visible to a particular RPC query.
#[derive(Clone)]
pub struct EspaceBlockView {
  epoch: Arc<EpochRecord>,
}

impl EspaceBlockView {
  pub(super) fn new(epoch: Arc<EpochRecord>) -> Option<Self> {
    epoch.artifacts()?;
    Some(Self { epoch })
  }

  fn artifacts(&self) -> &EpochArtifacts {
    self.epoch.local_artifacts()
  }

  pub(crate) fn epoch_record(&self) -> &EpochRecord {
    &self.epoch
  }

  pub fn hash(&self) -> H256 {
    self.epoch.epoch_id()
  }

  /// An eSpace block number is its epoch height, not a Core block number.
  pub fn epoch_height(&self) -> BlockHeight {
    self.epoch.epoch_height()
  }

  pub fn pivot_header(&self) -> &BlockHeader {
    self.artifacts().pivot_runtime_block().header()
  }

  pub fn total_gas_limit(&self) -> U256 {
    self.artifacts().espace.total_gas_limit
  }

  pub fn gas_used(&self) -> U256 {
    self
      .artifacts()
      .espace
      .transactions
      .last()
      .map_or(U256::zero(), ProjectedTransaction::accumulated_gas_used)
  }

  pub fn logs_bloom(&self) -> &Bloom {
    &self.artifacts().espace.bloom
  }

  pub fn transaction_at(&self, transaction_index: usize) -> Option<EspaceTransactionView> {
    self
      .artifacts()
      .espace
      .transactions
      .get(transaction_index)?;
    Some(EspaceTransactionView {
      block: self.clone(),
      transaction_index,
    })
  }

  pub fn transactions(&self) -> impl ExactSizeIterator<Item = EspaceTransactionView> + '_ {
    (0..self.artifacts().espace.transactions.len()).map(move |transaction_index| {
      EspaceTransactionView {
        block: self.clone(),
        transaction_index,
      }
    })
  }

  pub(crate) fn phantom_sources(&self) -> impl Iterator<Item = EpochTransactionIndex> + '_ {
    self
      .artifacts()
      .espace
      .first_per_source()
      .filter_map(|entry| {
        matches!(entry.execution, ProjectedExecution::Phantom(_)).then_some(entry.source)
      })
  }

  /// All entries produced by one execution are contiguous in the eSpace block.
  pub(crate) fn transactions_for_source(
    &self,
    source: EpochTransactionIndex,
  ) -> impl ExactSizeIterator<Item = EspaceTransactionView> + '_ {
    let transactions = &self.artifacts().espace.transactions;
    let start = transactions.partition_point(|entry| entry.source < source);
    let end = transactions.partition_point(|entry| entry.source <= source);
    self.transactions().skip(start).take(end - start)
  }
}

/// Phantom signatures encode query identity and never establish pool admission.
#[derive(Clone, Copy)]
pub enum EspaceTransactionRef<'a> {
  Original(&'a RuntimeTransaction),
  Phantom(&'a SignedTransaction),
}

impl EspaceTransactionRef<'_> {
  pub fn hash(&self) -> H256 {
    match self {
      Self::Original(transaction) => transaction.hash(),
      Self::Phantom(transaction) => transaction.hash(),
    }
  }

  pub fn sender(&self) -> cfx_types::Address {
    match self {
      Self::Original(transaction) => transaction.sender(),
      Self::Phantom(transaction) => transaction.sender,
    }
  }

  pub fn transaction(&self) -> &primitives::Transaction {
    match self {
      Self::Original(transaction) => transaction.transaction(),
      Self::Phantom(transaction) => &transaction.unsigned,
    }
  }
}

/// Borrows eSpace receipt fields while keeping cumulative gas in projected order.
/// The raw receipt stays private so its block-local cumulative value cannot leak.
#[derive(Clone, Copy)]
pub struct EspaceReceiptRef<'a> {
  receipt: &'a Receipt,
  accumulated_gas_used: U256,
  execution_error_message: Option<&'a str>,
}

impl<'a> EspaceReceiptRef<'a> {
  pub fn accumulated_gas_used(&self) -> U256 {
    self.accumulated_gas_used
  }

  pub fn gas_fee(&self) -> U256 {
    self.receipt.gas_fee
  }

  pub fn burnt_gas_fee(&self) -> Option<U256> {
    self.receipt.burnt_gas_fee
  }

  pub fn outcome_status(&self) -> TransactionStatus {
    self.receipt.outcome_status
  }

  pub fn logs(&self) -> &'a [LogEntry] {
    &self.receipt.logs
  }

  pub fn logs_bloom(&self) -> &'a Bloom {
    &self.receipt.log_bloom
  }

  pub fn execution_error_message(&self) -> Option<&'a str> {
    self.execution_error_message
  }
}

#[derive(Clone)]
pub struct EspaceTransactionView {
  block: EspaceBlockView,
  transaction_index: usize,
}

impl EspaceTransactionView {
  fn projected(&self) -> &ProjectedTransaction {
    &self.block.artifacts().espace.transactions[self.transaction_index]
  }

  pub fn block(&self) -> &EspaceBlockView {
    &self.block
  }

  /// Position in the entire epoch's eSpace sequence, including phantom entries.
  pub fn transaction_index(&self) -> usize {
    self.transaction_index
  }

  /// Position of the original eSpace transaction or the Core transaction behind a phantom.
  pub(crate) fn source_position(&self) -> EpochTransactionIndex {
    self.projected().source
  }

  pub fn hash(&self) -> H256 {
    self.projected().hash(self.block.artifacts())
  }

  pub fn transaction(&self) -> EspaceTransactionRef<'_> {
    self.projected().transaction(self.block.artifacts())
  }

  pub fn receipt(&self) -> EspaceReceiptRef<'_> {
    self.projected().receipt(self.block.artifacts())
  }

  /// Gas attributed to this entry by adjacent projected cumulative values.
  pub fn gas_used(&self) -> U256 {
    let previous_gas = self
      .transaction_index
      .checked_sub(1)
      .map_or(U256::zero(), |index| {
        self.block.artifacts().espace.transactions[index].accumulated_gas_used()
      });
    self.projected().accumulated_gas_used() - previous_gas
  }

  /// The first log's index in the entire epoch's eSpace sequence.
  pub fn first_log_index(&self) -> usize {
    self.projected().first_log_index
  }
}
