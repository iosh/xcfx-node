//! Executes an ordered epoch against an isolated state candidate.

use std::{borrow::Cow, sync::Arc};
use xcfx_state::AccountNonce;

use primitives::{Block, BlockHeaderBuilder, BlockNumber, BlockReceipts};

use cfx_execute_helper::{exec_tracer::ExecTraceKey, observer::Observer as ParityObserver};
use cfx_executor::{
  epoch_execution::{before_block_execution, before_epoch_execution},
  executive::{Executed, ExecutionOutcome, ExecutiveContext, TransactOptions, TransactSettings},
  internal_contract::{block_hash_slot, epoch_hash_slot},
  machine::Machine,
  observer::ExecutiveObserver,
};
use xcfx_state::State;

use cfx_parameters::consensus::TRANSACTION_DEFAULT_EPOCH_BOUND;
use cfx_parity_trace_types::TransactionExecTraces;
use cfx_types::{H256, Space, SpaceMap, U256};
use cfx_vm_types::{Env, Spec};
use primitives::block::BlockHeight;
use rlp::Encodable;
use thiserror::Error;

use crate::{
  block_producer::{BlockParent, RuntimeBlock},
  chain::{EpochArtifacts, EpochBlock, EpochTransactionIndex},
  mpt::indexed_mpt_root,
  pos::{PosContext, PosEnvInput},
  rewards::{PendingRewardSettlement, RewardSettlementError, SettledEpochReward},
  state::{CommittedStateVersion, StateCandidate, StateError, StateResult, StateVersion},
};
use xcfx_execution::{
  runtime_transaction::RuntimeTransaction,
  trace::{CallTreeCollector, ExecutionTrace},
};
use xcfx_fork::base::ExecutionCommitment;

/// State-vote validity within the controlled, blame-zero local graph.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DeferredStateValidity {
  Valid,
  Invalid,
}

impl DeferredStateValidity {
  pub(crate) fn from_header(
    header: &primitives::BlockHeader,
    parent: Self,
    expected: &ExecutionCommitment,
  ) -> Self {
    // Fork headers use the existing zero placeholder where a real state root is absent.
    let matches = parent == Self::Valid
      && header.blame() == 0
      && *header.deferred_state_root() == expected.state_root.unwrap_or_default()
      && *header.deferred_receipts_root() == expected.receipts_root
      && *header.deferred_logs_bloom_hash() == expected.logs_bloom_hash;
    if matches { Self::Valid } else { Self::Invalid }
  }
}

#[derive(Debug, Error)]
pub(crate) enum EpochExecutionError {
  #[error(transparent)]
  State(#[from] StateError),
  #[error(transparent)]
  Reward(#[from] RewardSettlementError),
}

impl From<cfx_statedb::Error> for EpochExecutionError {
  fn from(error: cfx_statedb::Error) -> Self {
    Self::State(error.into())
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TransactionExecutionDisposition {
  Executed,
  SkippedDrop,
  SkippedRepack,
}

impl TransactionExecutionDisposition {
  fn from_outcome(outcome: &ExecutionOutcome) -> Self {
    match outcome {
      ExecutionOutcome::Finished(_) | ExecutionOutcome::ExecutionErrorBumpNonce(_, _) => {
        Self::Executed
      }
      ExecutionOutcome::NotExecutedDrop(_) => Self::SkippedDrop,
      ExecutionOutcome::NotExecutedToReconsiderPacking(_) => Self::SkippedRepack,
    }
  }
}

/// Coupled blocks and execution context from one successful epoch execution.
/// Only the executor constructs it.
pub(crate) struct ExecutedEpoch {
  start_block_number: BlockNumber,
  blocks: Vec<ExecutedBlock>,
  state: CommittedStateVersion,
  commitment: ExecutionCommitment,
  pos_context: PosContext,
  deferred_state_validity: DeferredStateValidity,
  settled_reward: Option<SettledEpochReward>,
}

/// Owned fields unpacked from a completed epoch execution.
pub(crate) struct ExecutedEpochParts {
  pub(crate) start_block_number: BlockNumber,
  pub(crate) blocks: Vec<ExecutedBlock>,
  pub(crate) state: CommittedStateVersion,
  pub(crate) commitment: ExecutionCommitment,
  pub(crate) pos_context: PosContext,
  pub(crate) deferred_state_validity: DeferredStateValidity,
  pub(crate) settled_reward: Option<SettledEpochReward>,
}

/// Block-local correspondence is established by the executor's transaction loop.
pub(crate) struct ExecutedBlock {
  block: RuntimeBlock,
  receipts: Arc<BlockReceipts>,
  dispositions: Vec<TransactionExecutionDisposition>,
}

/// Borrows the transaction and its disposition from the same execution.
pub(crate) struct ExecutedTransactionRef<'a> {
  block: &'a ExecutedBlock,
  index: usize,
}

impl ExecutedEpoch {
  pub(crate) fn pivot_block(&self) -> &RuntimeBlock {
    &self
      .blocks
      .last()
      .expect("a successful epoch execution retains its pivot block")
      .block
  }

  pub(crate) fn transactions(&self) -> impl Iterator<Item = ExecutedTransactionRef<'_>> {
    self.blocks.iter().flat_map(|block| {
      (0..block.block.transactions().len())
        .map(move |index| ExecutedTransactionRef { block, index })
    })
  }

  /// Transfers the execution context together with its paired block results.
  pub(crate) fn into_parts(self) -> ExecutedEpochParts {
    ExecutedEpochParts {
      start_block_number: self.start_block_number,
      blocks: self.blocks,
      state: self.state,
      commitment: self.commitment,
      pos_context: self.pos_context,
      deferred_state_validity: self.deferred_state_validity,
      settled_reward: self.settled_reward,
    }
  }
}

impl ExecutedBlock {
  /// Retains the paired block and receipts after transient dispositions have been consumed.
  pub(crate) fn into_parts(self) -> (RuntimeBlock, Arc<BlockReceipts>) {
    (self.block, self.receipts)
  }
}

impl<'a> ExecutedTransactionRef<'a> {
  pub(crate) fn transaction(&self) -> &'a RuntimeTransaction {
    &self.block.block.transactions()[self.index]
  }

  pub(crate) fn disposition(&self) -> TransactionExecutionDisposition {
    self.block.dispositions[self.index]
  }
}

pub(crate) fn compute_epoch_receipts_root(block_receipts: &[Arc<BlockReceipts>]) -> H256 {
  let block_receipt_roots = block_receipts
    .iter()
    .map(|block_receipts| {
      let encoded_receipts = block_receipts
        .receipts
        .iter()
        .map(Encodable::rlp_bytes)
        .collect::<Vec<_>>();

      indexed_mpt_root(encoded_receipts.iter().map(|encoded| encoded.as_ref()))
    })
    .collect::<Vec<_>>();

  indexed_mpt_root(block_receipt_roots.iter().map(|root| root.as_bytes()))
}

/// System-storage entries needed before executing on a local Genesis state.
/// Genesis cannot include its own hash in the state used to compute that hash.
/// Fork history belongs to the remote state and must not be initialized here.
pub(crate) fn genesis_hash_storage_entries(
  machine: &Machine,
  parent_block: &BlockParent,
  parent_state: &StateVersion,
) -> impl Iterator<Item = ([u8; 32], U256)> {
  let local_genesis = parent_block.height == 0 && matches!(parent_state, StateVersion::Mpt(_));
  let params = machine.params();
  let genesis_hash = U256::from_big_endian(parent_block.hash.as_bytes());

  [
    (local_genesis && params.transition_numbers.cip133b == 0)
      .then_some((block_hash_slot(0), genesis_hash)),
    (local_genesis && params.transition_heights.cip133e == 0)
      .then_some((epoch_hash_slot(0), genesis_hash)),
  ]
  .into_iter()
  .flatten()
}

fn execute_runtime_transaction_with_observer<O: ExecutiveObserver>(
  state: &mut State<'_>,
  env: &Env,
  machine: &Machine,
  spec: &Spec,
  transaction: &RuntimeTransaction,
  observer: O,
) -> StateResult<ExecutionOutcome> {
  transaction.with_signed_transaction(|executor_transaction| {
    ExecutiveContext::new(state, env, machine, spec)
      .transact(
        executor_transaction,
        TransactOptions {
          observer,
          settings: TransactSettings::all_checks(),
        },
      )
      .map_err(Into::into)
  })
}

fn execute_runtime_transaction(
  state: &mut State<'_>,
  env: &Env,
  machine: &Machine,
  spec: &Spec,
  transaction: &RuntimeTransaction,
) -> StateResult<ExecutionOutcome> {
  execute_runtime_transaction_with_observer(state, env, machine, spec, transaction, ())
}

/// Shared parent and state inputs for executing or replaying one local epoch.
pub(crate) struct EpochExecutionContext<'a> {
  pub(crate) machine: &'a Machine,
  pub(crate) parent_block: &'a BlockParent,
  pub(crate) parent_state: &'a CommittedStateVersion,
  pub(crate) execution_state: &'a Arc<StateVersion>,
  pub(crate) parent_pos_context: &'a PosContext,
  pub(crate) start_block_number: BlockNumber,
}

struct EpochExecutionParams {
  epoch_height: BlockHeight,
  epoch_timestamp: u64,
  pos_env: PosEnvInput,
  base_gas_price: SpaceMap<U256>,
  burnt_gas_price: SpaceMap<U256>,
}

impl EpochExecutionParams {
  fn prepare(
    ctx: &EpochExecutionContext<'_>,
    pivot: &RuntimeBlock,
    state: &mut State<'_>,
  ) -> StateResult<Self> {
    let pos_env = ctx
      .parent_pos_context
      .env_input(&ctx.parent_block.pos_reference)
      .expect("the parent PoS context must resolve its reference");

    for (slot, hash) in
      genesis_hash_storage_entries(ctx.machine, ctx.parent_block, &ctx.parent_state.version)
    {
      state.set_system_storage(slot.into(), hash)?;
    }

    before_epoch_execution(state, ctx.machine, protocol_block(pivot).as_ref())?;

    let base_gas_price = pivot.header().base_price().unwrap_or_default();
    let burnt_gas_price = base_gas_price.map_all(|price| state.burnt_gas_price(price));

    Ok(Self {
      epoch_height: pivot.header().height(),
      epoch_timestamp: pivot.header().timestamp(),
      pos_env,
      base_gas_price,
      burnt_gas_price,
    })
  }

  fn block_env(
    &self,
    machine: &Machine,
    block_number: BlockNumber,
    header: &primitives::BlockHeader,
    last_hash: H256,
  ) -> Env {
    Env {
      chain_id: machine.params().chain_id_map(self.epoch_height),
      number: block_number,
      author: *header.author(),
      timestamp: self.epoch_timestamp,
      difficulty: *header.difficulty(),
      gas_limit: *header.gas_limit(),
      last_hash,
      accumulated_gas_used: U256::zero(),
      epoch_height: self.epoch_height,
      pos_view: Some(self.pos_env.pos_view),
      finalized_epoch: Some(self.pos_env.finalized_epoch),
      transaction_epoch_bound: TRANSACTION_DEFAULT_EPOCH_BOUND,
      base_gas_price: self.base_gas_price,
      burnt_gas_price: self.burnt_gas_price,
      transaction_hash: H256::zero(),
    }
  }
}

fn apply_post_tx_updates(state: &mut State<'_>, spec: &Spec, outcome: &ExecutionOutcome) {
  state.update_state_post_tx_execution(!spec.cip645.fix_eip1153);
  if let Some(burnt_fee) = outcome
    .try_as_executed()
    .and_then(|executed| executed.burnt_fee)
  {
    state.burn_by_cip1559(burnt_fee);
  }
}

/// Executes the graph's ordered blocks in one private state candidate.
///
/// The pivot is last. Its parent supplies the execution identity, while
/// `execution_state` may include local state controls on that parent.
/// Account updates are returned separately for pool reconciliation and commit reporting.
///
/// # Errors
///
/// Any database or protocol-transition error discards the whole epoch.
pub(crate) fn execute_ordered_epoch(
  ctx: EpochExecutionContext<'_>,
  ordered_blocks: Vec<RuntimeBlock>,
  deferred_state_validity: DeferredStateValidity,
  pending_reward: Option<PendingRewardSettlement>,
) -> Result<(ExecutedEpoch, Vec<AccountNonce>), EpochExecutionError> {
  let pivot = ordered_blocks
    .last()
    .expect("an ordered epoch contains its pivot");
  assert_eq!(
    ctx.parent_state.epoch_id, ctx.parent_block.hash,
    "the parent state must belong to the execution parent"
  );
  assert_eq!(
    *pivot.header().parent_hash(),
    ctx.parent_block.hash,
    "the pivot must extend the execution parent"
  );
  assert_eq!(
    pivot.header().height(),
    ctx.parent_block.height + 1,
    "the pivot must advance the epoch height"
  );

  let epoch_id = pivot.hash();
  let mut candidate = StateCandidate::for_next_epoch(
    Arc::clone(ctx.execution_state),
    ctx.parent_state.epoch_id,
    ctx.parent_block.height,
  );
  let mut state = candidate.open_state()?;
  let epoch_params = EpochExecutionParams::prepare(&ctx, pivot, &mut state)?;
  let mut executed_blocks = Vec::with_capacity(ordered_blocks.len());
  let mut last_hash = ctx.parent_block.hash;

  for (index, runtime_block) in ordered_blocks.into_iter().enumerate() {
    assert_eq!(
      *runtime_block.header().pos_reference(),
      Some(ctx.parent_block.pos_reference),
      "ordered execution requires a stable PoS reference",
    );
    let block_number = ctx
      .start_block_number
      .checked_add(index as u64)
      .expect("a prepared epoch must fit the Core block number range");
    let secondary_reward = before_block_execution(
      &mut state,
      ctx.machine,
      block_number,
      protocol_block(&runtime_block).as_ref(),
    )?;
    let mut env =
      epoch_params.block_env(ctx.machine, block_number, runtime_block.header(), last_hash);
    let spec = ctx.machine.spec(block_number, epoch_params.epoch_height);
    let mut receipts = Vec::with_capacity(runtime_block.transactions().len());
    let mut execution_errors = Vec::with_capacity(runtime_block.transactions().len());
    let mut dispositions = Vec::with_capacity(runtime_block.transactions().len());

    for transaction in runtime_block.transactions() {
      env.transaction_hash = transaction.hash();
      let outcome = execute_runtime_transaction(&mut state, &env, ctx.machine, &spec, transaction)?;
      apply_post_tx_updates(&mut state, &spec, &outcome);
      dispositions.push(TransactionExecutionDisposition::from_outcome(&outcome));
      execution_errors.push(outcome.error_message());
      receipts.push(outcome.make_receipt(&mut env.accumulated_gas_used, &spec));
    }

    let receipts = Arc::new(BlockReceipts {
      receipts,
      // The full node numbers each receipt collection one after its VM block.
      block_number: block_number
        .checked_add(1)
        .expect("the receipt number must fit"),
      secondary_reward,
      tx_execution_error_messages: execution_errors,
    });
    last_hash = runtime_block.hash();
    executed_blocks.push(ExecutedBlock {
      block: runtime_block,
      receipts,
      dispositions,
    });
  }

  let settled_reward = pending_reward
    .map(|pending| {
      let end_block_number = ctx
        .start_block_number
        .checked_add(executed_blocks.len() as u64 - 1)
        .expect("a prepared epoch has a representable final block number");
      let reward_spec = ctx
        .machine
        .spec(end_block_number, epoch_params.epoch_height);
      pending.settle(&mut state, &reward_spec)
    })
    .transpose()?;
  let account_nonces = state.apply_changes_to_storage(None)?;
  drop(state);
  let version = Arc::new(candidate.into_version());
  let block_receipts = executed_blocks
    .iter()
    .map(|block| Arc::clone(&block.receipts))
    .collect::<Vec<_>>();
  let commitment = ExecutionCommitment {
    state_root: version
      .root_with_aux_info()
      .map(|root| root.aux_info.state_root_hash),
    receipts_root: compute_epoch_receipts_root(&block_receipts),
    logs_bloom_hash: BlockHeaderBuilder::compute_block_logs_bloom_hash(&block_receipts),
  };
  Ok((
    ExecutedEpoch {
      start_block_number: ctx.start_block_number,
      blocks: executed_blocks,
      state: CommittedStateVersion { epoch_id, version },
      commitment,
      pos_context: ctx.parent_pos_context.clone(),
      deferred_state_validity,
      settled_reward,
    },
    account_nonces,
  ))
}

/// Shared protocol hooks consume the header/hash, not local transaction metadata.
fn protocol_block(block: &RuntimeBlock) -> Cow<'_, Block> {
  match block.standard_block() {
    Some(block) => Cow::Borrowed(block),
    None => Cow::Owned(Block::new(block.header().clone(), Vec::new())),
  }
}

/// Target transaction(s) to observe while replaying an executed epoch.
#[derive(Clone, Copy, Debug)]
pub(crate) enum ReplayTarget {
  Transaction(EpochTransactionIndex),
  CoreBlock(usize),
  EspaceOriginals,
  EspaceProjectionSources,
  AllTransactions,
}

/// Pairs an observer with the result it stores in `Executed`.
pub(crate) trait TransactionTrace {
  type Observer: ExecutiveObserver;

  fn observer() -> Self::Observer;
  fn take_from_executed(executed: &mut Executed) -> Self;
}

#[derive(Clone)]
pub(crate) struct ReplayedTransaction<'a, Trace> {
  pub(crate) position: EpochTransactionIndex,
  pub(crate) block: &'a EpochBlock,
  pub(crate) trace: Trace,
}

impl<'a, Trace> ReplayedTransaction<'a, Trace> {
  pub(crate) fn transaction(&self) -> &'a RuntimeTransaction {
    &self.block.runtime_block().transactions()[self.position.transaction_index]
  }

  pub(crate) fn core_transaction_index(&self) -> usize {
    self
      .block
      .core_transaction_index(self.position.transaction_index)
      .expect("a replayed Native transaction must have a Core block position")
  }
}

impl TransactionTrace for TransactionExecTraces {
  type Observer = ParityObserver;

  fn observer() -> Self::Observer {
    ParityObserver::with_tracing()
  }

  fn take_from_executed(executed: &mut Executed) -> Self {
    executed
      .ext_result
      .remove::<ExecTraceKey>()
      .unwrap_or_default()
      .into()
  }
}

pub(crate) struct GethTransactionTrace {
  /// Total transaction gas used (including intrinsic gas) for Geth `callTracer`.
  pub(crate) tx_gas_used: U256,
  pub(crate) call_tree: ExecutionTrace,
}

impl TransactionTrace for GethTransactionTrace {
  type Observer = CallTreeCollector;

  fn observer() -> Self::Observer {
    CallTreeCollector::new()
  }

  fn take_from_executed(executed: &mut Executed) -> Self {
    Self {
      tx_gas_used: executed.gas_used,
      call_tree: ExecutionTrace::take_from_executed(executed),
    }
  }
}

/// Both Spaces must run in the original order even when only one is observed.
pub(crate) fn replay_epoch_traces<'a, Trace: TransactionTrace>(
  ctx: EpochExecutionContext<'_>,
  artifacts: &'a EpochArtifacts,
  target: ReplayTarget,
) -> StateResult<Vec<ReplayedTransaction<'a, Trace>>> {
  let ordered_blocks = artifacts.ordered_blocks();
  let mut projection_sources = artifacts.espace_projection_sources().peekable();
  let pivot = ordered_blocks
    .last()
    .expect("an executed epoch contains its pivot")
    .runtime_block();

  let mut candidate = StateCandidate::for_next_epoch(
    Arc::clone(ctx.execution_state),
    ctx.parent_state.epoch_id,
    ctx.parent_block.height,
  );
  let mut state = candidate.open_state()?;
  let epoch_params = EpochExecutionParams::prepare(&ctx, pivot, &mut state)?;
  let mut last_hash = ctx.parent_block.hash;
  let mut results = Vec::new();

  for (block_index, epoch_block) in ordered_blocks.iter().enumerate() {
    let runtime_block = epoch_block.runtime_block();
    let block_number = ctx
      .start_block_number
      .checked_add(block_index as u64)
      .expect("a prepared epoch must fit the Core block number range");

    before_block_execution(
      &mut state,
      ctx.machine,
      block_number,
      protocol_block(runtime_block).as_ref(),
    )?;

    let mut env =
      epoch_params.block_env(ctx.machine, block_number, runtime_block.header(), last_hash);
    let spec = ctx.machine.spec(block_number, epoch_params.epoch_height);

    for (tx_index, transaction) in runtime_block.transactions().iter().enumerate() {
      env.transaction_hash = transaction.hash();

      let position = EpochTransactionIndex {
        block_index,
        transaction_index: tx_index,
      };
      let should_trace = match target {
        ReplayTarget::Transaction(requested) => requested == position,
        ReplayTarget::CoreBlock(index) => {
          block_index == index && transaction.space() == Space::Native
        }
        ReplayTarget::EspaceOriginals => transaction.space() == Space::Ethereum,
        ReplayTarget::EspaceProjectionSources => projection_sources.next_if_eq(&position).is_some(),
        ReplayTarget::AllTransactions => true,
      };
      let outcome = if should_trace {
        execute_runtime_transaction_with_observer(
          &mut state,
          &env,
          ctx.machine,
          &spec,
          transaction,
          Trace::observer(),
        )?
      } else {
        execute_runtime_transaction(&mut state, &env, ctx.machine, &spec, transaction)?
      };

      apply_post_tx_updates(&mut state, &spec, &outcome);
      env.accumulated_gas_used += outcome.gas_used();

      if should_trace {
        if let ExecutionOutcome::Finished(mut executed)
        | ExecutionOutcome::ExecutionErrorBumpNonce(_, mut executed) = outcome
        {
          results.push(ReplayedTransaction {
            position,
            block: epoch_block,
            trace: Trace::take_from_executed(&mut executed),
          });
        }

        if matches!(target, ReplayTarget::Transaction(_)) {
          return Ok(results);
        }
      }
    }

    if matches!(target, ReplayTarget::CoreBlock(index) if block_index == index) {
      return Ok(results);
    }

    last_hash = runtime_block.hash();
  }

  Ok(results)
}
