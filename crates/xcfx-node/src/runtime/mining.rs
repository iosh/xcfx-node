//! Block preparation and automatic mining until committed results are queryable.

use std::{iter::FusedIterator, sync::Arc};

use cfx_executor::spec::CommonParams;
use cfx_types::{H256, SpaceMap, U256};
use primitives::{BlockNumber, block::BlockHeight};
use thiserror::Error;

use crate::{
  block_producer::{RuntimeBlock, produce_block},
  chain::ChainHistory,
  execution::{EpochExecutionError, ExecutionCommitment},
  fork::ForkReadError,
  production_environment::{
    BlockTimestamp, PreparedProductionEnvironment, ProductionEnvironment, ProductionTimeError,
  },
  rewards::RewardSettlementError,
  runtime_transaction::RuntimeTransaction,
  state::state_version::StateVersion,
  transaction_ingress::TransactionValidationContext,
  transaction_pool::TransactionPool,
  transaction_selector::{
    BlockTransactionSelection, TransactionSelection, TransactionSelectionLimits,
    select_transactions,
  },
};

use super::{
  NodeRuntime, RuntimeCommitOutcome, open_state_version, pool::prepare_pool_transactions,
};

/// Failures while preparing candidate inputs, before block construction or execution.
#[derive(Debug, Error)]
pub(crate) enum BlockPreparationError {
  #[error(transparent)]
  State(#[from] cfx_statedb::Error),

  #[error(transparent)]
  Time(#[from] ProductionTimeError),

  #[error("local execution cannot advance {0} beyond the supported integer range")]
  PositionExhausted(&'static str),
}

#[derive(Debug, Error)]
pub(crate) enum RuntimeBlockProductionError {
  #[error(transparent)]
  Preparation(#[from] BlockPreparationError),

  #[error(transparent)]
  State(#[from] cfx_statedb::Error),

  #[error(transparent)]
  Fork(#[from] ForkReadError),

  #[error(transparent)]
  Reward(#[from] RewardSettlementError),
}

impl From<EpochExecutionError> for RuntimeBlockProductionError {
  fn from(error: EpochExecutionError) -> Self {
    match error {
      EpochExecutionError::State(error) => Self::State(error),
      EpochExecutionError::Reward(error) => Self::Reward(error),
    }
  }
}

pub(super) struct PreparedBlock {
  block: RuntimeBlock,
  next_environment: ProductionEnvironment,
  transactions_to_drop: Vec<RuntimeTransaction>,
  deferred_commitment: Option<ExecutionCommitment>,
}

impl PreparedBlock {
  pub(super) fn from_selection(
    history: &ChainHistory,
    selection: BlockTransactionSelection,
    params: &CommonParams,
    environment: PreparedProductionEnvironment,
    referees: Vec<H256>,
    nonce: U256,
    transactions_to_drop: Vec<RuntimeTransaction>,
  ) -> Result<Self, ForkReadError> {
    let deferred_commitment =
      history.deferred_commitment_for_header_height(selection.epoch_height())?;
    let next_environment = environment.next_environment();
    let block = produce_block(
      &history.head_record().execution_parent(),
      selection,
      params,
      environment,
      &deferred_commitment,
      referees,
      nonce,
    );
    Ok(Self {
      block,
      next_environment,
      transactions_to_drop,
      deferred_commitment: Some(deferred_commitment),
    })
  }

  pub(super) fn block(&self) -> &RuntimeBlock {
    &self.block
  }

  pub(super) fn from_existing(block: RuntimeBlock, environment: &ProductionEnvironment) -> Self {
    let next_environment = environment.at_timestamp(block.header().timestamp());
    Self {
      block,
      next_environment,
      transactions_to_drop: Vec::new(),
      deferred_commitment: None,
    }
  }

  pub(super) fn into_parts(
    self,
  ) -> (
    RuntimeBlock,
    ProductionEnvironment,
    Vec<RuntimeTransaction>,
    Option<ExecutionCommitment>,
  ) {
    (
      self.block,
      self.next_environment,
      self.transactions_to_drop,
      self.deferred_commitment,
    )
  }

  pub(super) fn into_block(self) -> RuntimeBlock {
    self.block
  }
}

struct BlockInputs {
  environment: PreparedProductionEnvironment,
  selection: TransactionSelection,
  transactions_to_drop: Vec<RuntimeTransaction>,
}

pub(super) fn next_block_position(
  history: &ChainHistory,
  execution_block_count: usize,
) -> Result<(BlockHeight, BlockNumber), BlockPreparationError> {
  let parent = history.head_record();
  let epoch_height = parent
    .epoch_height()
    .checked_add(1)
    .ok_or(BlockPreparationError::PositionExhausted("epoch height"))?;
  let block_number = parent
    .pivot_block_number()
    .checked_add(execution_block_count as u64)
    .filter(|number| *number < BlockNumber::MAX)
    .ok_or(BlockPreparationError::PositionExhausted(
      "Core block number",
    ))?;
  Ok((epoch_height, block_number))
}

/// One automatic mining run, yielding each committed block before producing another.
/// Dropping the iterator stops mining without undoing earlier commits.
#[must_use = "automatic mining only produces blocks when the iterator is advanced"]
pub(crate) struct AutoMining<'a> {
  runtime: &'a mut NodeRuntime,
  finished: bool,
}

impl NodeRuntime {
  /// Prices the default next block from the same preparation used by mining.
  /// The deletion plan, transactions, and prepared controls are discarded without execution.
  pub(super) fn next_block_base_price(&self) -> Result<SpaceMap<U256>, BlockPreparationError> {
    let inputs = self.prepare_block_inputs(
      &self.runtime_state.history,
      self.runtime_state.effective_state.state(),
      &self.runtime_state.transaction_pool,
      &self.runtime_state.production_environment,
      1,
    )?;
    Ok(*inputs.selection.into_block_selection().base_price())
  }

  /// Commits one block using candidate-local time input. On failure, active
  /// time controls and offsets are unchanged.
  pub(crate) fn produce_and_commit_block(
    &mut self,
    timestamp: BlockTimestamp,
  ) -> Result<RuntimeCommitOutcome, RuntimeBlockProductionError> {
    let environment = self
      .runtime_state
      .production_environment
      .for_block(timestamp, self.optimistic_head_timestamp())
      .map_err(BlockPreparationError::from)?;
    let prepared = self.prepare_block(
      &self.runtime_state.history,
      self.runtime_state.effective_state.state(),
      &self.runtime_state.transaction_pool,
      &environment,
      Vec::new(),
      U256::zero(),
      1,
    )?;
    self.execute_and_commit_prepared_block(prepared)
  }

  /// Mines selectable transactions and pending state controls until their results
  /// are available to standard queries. Unready transactions may remain in the pool.
  /// If execution only repacks selected transactions, the run ends once earlier
  /// committed writes are visible; the repacked transactions remain in the pool.
  ///
  /// Each iteration commits at most one block. The exclusive borrow prevents
  /// intervening writes or history changes; callers can publish each outcome and
  /// stop between blocks. Construction itself does not produce a block.
  ///
  /// # Errors
  /// The first preparation or execution error ends the iterator. Earlier commits
  /// remain published; the failed block leaves the active Runtime unchanged.
  pub(crate) fn auto_mine(&mut self) -> AutoMining<'_> {
    AutoMining {
      runtime: self,
      finished: false,
    }
  }

  pub(super) fn prepare_block(
    &self,
    history: &ChainHistory,
    execution_state: &Arc<StateVersion>,
    pool: &TransactionPool,
    environment: &ProductionEnvironment,
    referee_hashes: Vec<H256>,
    nonce: U256,
    execution_block_count: usize,
  ) -> Result<PreparedBlock, RuntimeBlockProductionError> {
    let inputs = self.prepare_block_inputs(
      history,
      execution_state,
      pool,
      environment,
      execution_block_count,
    )?;
    self.build_block(history, inputs, referee_hashes, nonce)
  }

  fn prepare_block_inputs(
    &self,
    history: &ChainHistory,
    execution_state: &Arc<StateVersion>,
    pool: &TransactionPool,
    environment: &ProductionEnvironment,
    execution_block_count: usize,
  ) -> Result<BlockInputs, BlockPreparationError> {
    let parent_block = history.head_record().execution_parent();
    let (epoch_height, block_number) = next_block_position(history, execution_block_count)?;

    let params = self.chain_spec.machine().params();
    let prepared_environment = environment.prepare_next_block(
      parent_block.timestamp,
      parent_block.gas_limit,
      epoch_height,
      params,
    )?;

    let state = open_state_version(execution_state)?;
    let spec = self.chain_spec.machine().spec(block_number, epoch_height);
    let validation = TransactionValidationContext::new(params, &spec, epoch_height);
    let (candidates, transactions_to_drop) = prepare_pool_transactions(&state, pool, &validation)?;

    let selection = select_transactions(
      candidates,
      &parent_block,
      params,
      prepared_environment.block_gas_limit(),
      TransactionSelectionLimits::default(),
    );

    Ok(BlockInputs {
      environment: prepared_environment,
      selection,
      transactions_to_drop,
    })
  }

  fn build_block(
    &self,
    history: &ChainHistory,
    inputs: BlockInputs,
    referee_hashes: Vec<H256>,
    nonce: U256,
  ) -> Result<PreparedBlock, RuntimeBlockProductionError> {
    let BlockInputs {
      environment,
      selection,
      transactions_to_drop,
    } = inputs;
    Ok(PreparedBlock::from_selection(
      history,
      selection.into_block_selection(),
      self.chain_spec.machine().params(),
      environment,
      referee_hashes,
      nonce,
      transactions_to_drop,
    )?)
  }
}

impl AutoMining<'_> {
  fn mine_next_block(
    &mut self,
  ) -> Result<Option<RuntimeCommitOutcome>, RuntimeBlockProductionError> {
    let has_state_controls = !self.runtime.runtime_state.state_overlay.is_empty();
    let has_pending_results = self.has_pending_results();
    let runtime = &mut *self.runtime;
    if !has_state_controls
      && !has_pending_results
      && runtime.runtime_state.transaction_pool.len() == 0
    {
      return Ok(None);
    }

    let inputs = runtime.prepare_block_inputs(
      &runtime.runtime_state.history,
      runtime.runtime_state.effective_state.state(),
      &runtime.runtime_state.transaction_pool,
      &runtime.runtime_state.production_environment,
      1,
    )?;
    let has_pool_work = !inputs.selection.is_empty() || !inputs.transactions_to_drop.is_empty();
    let waiting_for_espace = inputs.selection.is_waiting_for_espace();
    let needs_block =
      has_state_controls || has_pending_results || has_pool_work || waiting_for_espace;
    if !needs_block {
      return Ok(None);
    }

    let previous_pool_len = runtime.runtime_state.transaction_pool.len();
    let prepared = runtime.build_block(
      &runtime.runtime_state.history,
      inputs,
      Vec::new(),
      U256::zero(),
    )?;
    let outcome = runtime.execute_and_commit_prepared_block(prepared)?;

    // With exclusive access, a commit can only remove pool entries. Unchanged
    // size means the selected work made no pool progress. Earlier results must
    // still become queryable before this run ends.
    let pool_unchanged = runtime.runtime_state.transaction_pool.len() == previous_pool_len;
    let results_visible = !self.has_pending_results();
    self.finished = has_pool_work && pool_unchanged && results_visible;

    Ok(Some(outcome))
  }

  /// Committed transaction results and state controls still awaiting `latest_state`.
  /// Empty-block protocol hooks do not extend an automatic mining run.
  fn has_pending_results(&self) -> bool {
    let history = &self.runtime.runtime_state.history;
    let latest_state = history.latest_state_height();
    history
      .epochs()
      .iter()
      .rev()
      .take_while(|view| view.epoch_height() > latest_state)
      .any(|view| {
        let artifacts = view
          .artifacts()
          .expect("epochs beyond latest_state must have local execution artifacts");
        artifacts.has_state_controls() || artifacts.has_executed_transactions()
      })
  }
}

impl Iterator for AutoMining<'_> {
  type Item = Result<RuntimeCommitOutcome, RuntimeBlockProductionError>;

  fn next(&mut self) -> Option<Self::Item> {
    if self.finished {
      return None;
    }

    match self.mine_next_block() {
      Ok(Some(outcome)) => Some(Ok(outcome)),
      Ok(None) => {
        self.finished = true;
        None
      }
      Err(error) => {
        self.finished = true;
        Some(Err(error))
      }
    }
  }
}

impl FusedIterator for AutoMining<'_> {}
