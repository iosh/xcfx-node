//! Prepares a complete alternative execution view before publishing it.

use std::{
  collections::{BTreeSet, HashMap, HashSet},
  iter::FusedIterator,
};

use cfx_types::Space;
use primitives::transaction::TransactionError;

use super::*;
use super::{mining::next_block_position, transactions::TransactionPreparation};
use crate::chain::{EpochRecord, GraphError, MinedBlockView, OrderedEpoch};
use crate::production_environment::{BlockTimestamp, ProductionTimeError};
use crate::transaction_pool::TransactionPoolInsertOutcome;
use crate::transaction_selector::{BlockTransactionSelection, TransactionSelectionLimits};
use xcfx_execution::{
  transaction_request::TransactionRequest, transaction_validation::TransactionValidationContext,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChainChangeReason {
  Advance,
  Reorg,
  Revert,
  Reset,
}

pub enum PoolDropReason {
  Invalid,
  ExecutionRejected,
  StaleNonce,
  ReplacedBy(H256),
}

pub struct PoolDrop {
  pub hash: H256,
  pub reason: PoolDropReason,
}

pub(crate) enum HistoryBoundary {
  CommonAncestor(Arc<EpochRecord>),
  NewOrigin(Arc<EpochRecord>),
}

/// Changed suffixes of two epoch histories.
///
/// Both suffixes are ordered by increasing epoch height. When applied to
/// visible prefixes, removal describes visibility loss, not necessarily
/// removal from the active chain. A replacement origin is not an added epoch.
pub struct EpochHistoryChange {
  boundary: HistoryBoundary,
  removed: Vec<Arc<EpochRecord>>,
  added: Vec<Arc<EpochRecord>>,
}

impl EpochHistoryChange {
  fn between(
    reason: ChainChangeReason,
    old: &[Arc<EpochRecord>],
    new: &[Arc<EpochRecord>],
  ) -> Self {
    let shared = old
      .iter()
      .zip(new)
      .take_while(|(left, right)| Arc::ptr_eq(left, right))
      .count();

    if shared == 0 {
      assert!(
        matches!(reason, ChainChangeReason::Reset),
        "non-reset epoch history changes must retain their shared initial view",
      );
      return Self {
        boundary: HistoryBoundary::NewOrigin(Arc::clone(&new[0])),
        removed: old.to_vec(),
        added: new[1..].to_vec(),
      };
    }

    Self {
      boundary: HistoryBoundary::CommonAncestor(Arc::clone(&old[shared - 1])),
      removed: old[shared..].to_vec(),
      added: new[shared..].to_vec(),
    }
  }

  // BeforeAppend is completed only after an append to the same history.
  // Its old endpoints therefore remain in the unchanged prefix. Visibility
  // need not advance along with the active history.
  fn after_append(previous_head: Arc<EpochRecord>, current: &[Arc<EpochRecord>]) -> Self {
    let previous_height = previous_head.epoch_height();
    let added_from = current.partition_point(|view| view.epoch_height() <= previous_height);

    Self {
      boundary: HistoryBoundary::CommonAncestor(previous_head),
      removed: Vec::new(),
      added: current[added_from..].to_vec(),
    }
  }

  pub(crate) fn boundary(&self) -> &HistoryBoundary {
    &self.boundary
  }

  /// The last shared epoch, or the new origin if a reset replaced the entire history.
  pub fn common_ancestor(&self) -> &Arc<EpochRecord> {
    match self.boundary() {
      HistoryBoundary::CommonAncestor(epoch) | HistoryBoundary::NewOrigin(epoch) => epoch,
    }
  }

  pub fn old_head(&self) -> &Arc<EpochRecord> {
    self
      .removed
      .last()
      .unwrap_or_else(|| self.common_ancestor())
  }

  pub fn new_head(&self) -> &Arc<EpochRecord> {
    self.added.last().unwrap_or_else(|| self.common_ancestor())
  }

  pub fn removed(&self) -> &[Arc<EpochRecord>] {
    &self.removed
  }

  pub fn added(&self) -> &[Arc<EpochRecord>] {
    &self.added
  }
}

/// Stable history and visibility changes from one published Runtime transition.
///
/// The visible history pins results that become queryable even when their epochs
/// belong to the unchanged active prefix. These are domain facts; consumers apply
/// their own reporting cursor and Space-specific notification rules.
pub struct ChainChange {
  reason: ChainChangeReason,
  history: EpochHistoryChange,
  visible_history: EpochHistoryChange,
  reinserted: Vec<H256>,
  dropped: Vec<PoolDrop>,
  accepted_blocks: Vec<MinedBlockView>,
}

/// Pins only the old endpoints needed across one in-place history append.
/// It does not retain or copy the unchanged history prefix.
pub(super) struct BeforeAppend {
  head: Arc<EpochRecord>,
  latest_state: Arc<EpochRecord>,
}

impl BeforeAppend {
  /// Called after the same Runtime has completed one successful ordinary commit.
  pub(super) fn finish(self, new: &RuntimeState, block_is_new: bool) -> ChainChange {
    ChainChange {
      reason: ChainChangeReason::Advance,
      history: EpochHistoryChange::after_append(self.head, new.history.epochs()),
      visible_history: EpochHistoryChange::after_append(
        self.latest_state,
        new.history.visible_epochs(),
      ),
      reinserted: Vec::new(),
      dropped: Vec::new(),
      accepted_blocks: if block_is_new {
        vec![new.history.head_record().local_pivot_block()]
      } else {
        Vec::new()
      },
    }
  }
}

impl ChainChange {
  pub(super) fn before_append(old: &RuntimeState) -> BeforeAppend {
    BeforeAppend {
      head: Arc::clone(old.history.head_record()),
      latest_state: Arc::clone(old.history.latest_state_epoch()),
    }
  }

  pub(super) fn between(reason: ChainChangeReason, old: &RuntimeState, new: &RuntimeState) -> Self {
    Self {
      reason,
      history: EpochHistoryChange::between(reason, old.history.epochs(), new.history.epochs()),
      visible_history: EpochHistoryChange::between(
        reason,
        old.history.visible_epochs(),
        new.history.visible_epochs(),
      ),
      reinserted: Vec::new(),
      dropped: Vec::new(),
      accepted_blocks: Vec::new(),
    }
  }

  #[cfg(test)]
  pub(super) fn reset_between(old: &[Arc<EpochRecord>], new: &[Arc<EpochRecord>]) -> Self {
    let history = EpochHistoryChange::between(ChainChangeReason::Reset, old, new);
    Self {
      reason: ChainChangeReason::Reset,
      visible_history: EpochHistoryChange::between(ChainChangeReason::Reset, old, new),
      history,
      reinserted: Vec::new(),
      dropped: Vec::new(),
      accepted_blocks: Vec::new(),
    }
  }

  pub fn reason(&self) -> ChainChangeReason {
    self.reason
  }

  pub fn history(&self) -> &EpochHistoryChange {
    &self.history
  }

  pub fn visible_history(&self) -> &EpochHistoryChange {
    &self.visible_history
  }

  pub fn reinserted(&self) -> &[H256] {
    &self.reinserted
  }

  pub fn dropped(&self) -> &[PoolDrop] {
    &self.dropped
  }

  /// Newly registered blocks, pinned to their published execution positions.
  pub fn accepted_blocks(&self) -> &[MinedBlockView] {
    &self.accepted_blocks
  }
}

/// An external transaction declaration for a locally constructed block.
/// System transactions cannot enter through this input.
pub enum BlockTransactionInput {
  Raw(Vec<u8>),
  Request(Box<TransactionRequest>),
}

pub(crate) struct BranchBlockRequest {
  pub(crate) parent: H256,
  pub(crate) referees: Vec<H256>,
  pub(crate) transactions: Vec<BlockTransactionInput>,
  pub(crate) timestamp: Option<u64>,
}

pub(crate) enum BlockRegistration {
  Existing(H256),
  Added(RuntimeBlock),
}

struct ExplicitBlockSpec {
  space: Space,
  inputs: Vec<BlockTransactionInput>,
  referees: Vec<H256>,
  execution_block_count: usize,
}

/// Owns topology and the execution prefix derived from it. All mutation stays
/// private until the Runtime publishes the complete branch.
struct PreparedBranch {
  graph: BlockGraph,
  history: ChainHistory,
  shared: usize,
  past: HashSet<H256>,
  rejected: BTreeSet<H256>,
  environment: ProductionEnvironment,
  accepted: Vec<H256>,
}

fn history_past(history: &ChainHistory) -> HashSet<H256> {
  let mut past = HashSet::from([history.epochs()[0].epoch_id()]);
  for view in history.epochs() {
    if let Some(artifacts) = view.artifacts() {
      past.extend(artifacts.all_blocks().map(RuntimeBlock::hash));
    }
  }
  past
}

impl PreparedBranch {
  fn at(runtime: &NodeRuntime, pivot: H256) -> Result<Self, ReorgError> {
    let path = runtime.runtime_state.graph.pivot_path(pivot)?;
    let current = &runtime.runtime_state.history;
    let shared = path
      .iter()
      .zip(current.epochs().iter().skip(1))
      .take_while(|(hash, view)| **hash == view.epoch_id())
      .count();
    let ancestor = &current.epochs()[shared];
    let boundary = runtime.runtime_state.epoch_positions.reorg_boundary();
    if ancestor.epoch_height() < boundary {
      return Err(ReorgError::BelowReorgBoundary { boundary });
    }
    let history = current.rebuild_through(ancestor);
    let mut branch = Self {
      graph: runtime.runtime_state.graph.clone(),
      past: history_past(&history),
      history,
      shared,
      rejected: BTreeSet::new(),
      environment: runtime.runtime_state.production_environment,
      accepted: Vec::new(),
    };
    for hash in path.into_iter().skip(shared) {
      branch.execute_pivot(runtime, hash, None)?;
    }
    Ok(branch)
  }

  fn execution_state<'a>(&'a self, runtime: &'a NodeRuntime) -> &'a Arc<StateVersion> {
    let head = self.history.execution_head();
    if Arc::ptr_eq(head, runtime.runtime_state.history.execution_head()) {
      runtime.runtime_state.effective_state.state()
    } else {
      &head.state().version
    }
  }

  fn execute_pivot(
    &mut self,
    runtime: &NodeRuntime,
    pivot: H256,
    deferred_commitment: Option<ExecutionCommitment>,
  ) -> Result<TransactionPoolUpdates, ReorgError> {
    let parent = Arc::clone(self.history.execution_head());
    let OrderedEpoch { blocks, skipped } = self.graph.ordered_epoch(pivot, &self.past);
    let start = parent
      .record()
      .pivot_block_number()
      .checked_add(1)
      .ok_or(ReorgError::BlockNumberExhausted)?;
    start
      .checked_add(blocks.len() as u64)
      .ok_or(ReorgError::BlockNumberExhausted)?;
    let applies_controls = Arc::ptr_eq(&parent, runtime.runtime_state.history.execution_head())
      && !runtime.runtime_state.state_overlay.is_empty();
    let pivot_header = blocks
      .last()
      .expect("an ordered epoch has a pivot")
      .header();
    let expected_commitment = match deferred_commitment {
      Some(commitment) => commitment,
      None => self
        .history
        .deferred_commitment_for_header_height(pivot_header.height())
        .map_err(RuntimeBlockProductionError::from)?,
    };
    let deferred_state_validity = DeferredStateValidity::from_header(
      pivot_header,
      parent.record().deferred_state_validity(),
      &expected_commitment,
    );
    let pending_reward = PendingRewardSettlement::prepare(
      &self.history,
      &self.graph,
      pivot_header.height(),
      runtime.chain_spec.machine().params().anticone_penalty_ratio,
    )
    .map_err(RuntimeBlockProductionError::from)?;
    let parent_block = parent.record().execution_parent();
    let (executed, _account_nonces) = execute_ordered_epoch(
      EpochExecutionContext {
        machine: runtime.chain_spec.machine(),
        parent_block: &parent_block,
        parent_state: parent.state(),
        execution_state: self.execution_state(runtime),
        parent_pos_context: parent.pos_context(),
        start_block_number: start,
      },
      blocks,
      deferred_state_validity,
      pending_reward,
    )
    .map_err(RuntimeBlockProductionError::from)?;
    for result in executed.transactions() {
      match result.disposition() {
        TransactionExecutionDisposition::SkippedDrop => {
          self.rejected.insert(result.transaction().hash());
        }
        TransactionExecutionDisposition::SkippedRepack
        | TransactionExecutionDisposition::Executed => {}
      }
    }
    let applied_state_controls = if applies_controls {
      runtime.runtime_state.state_overlay.clone()
    } else {
      StateOverlay::empty()
    };
    let pre_execution_state = applies_controls.then(|| Arc::clone(self.execution_state(runtime)));
    let next = Arc::new(EpochExecutionView::from_executed_epoch(
      runtime.chain_spec.machine(),
      executed,
      skipped,
      applied_state_controls,
      pre_execution_state,
    ));
    self.past.extend(
      next
        .record()
        .artifacts()
        .expect("a newly executed epoch has local artifacts")
        .all_blocks()
        .map(RuntimeBlock::hash),
    );
    self.history.append_executed_epoch(next);
    Ok(TransactionPoolUpdates {
      transactions_dropped_during_preparation: Vec::new(),
    })
  }

  fn prepare_block(
    &self,
    runtime: &NodeRuntime,
    pool: &TransactionPool,
    referees: Vec<H256>,
  ) -> Result<PreparedBlock, ReorgError> {
    let count = self
      .graph
      .execution_block_count(&referees, |hash| self.past.contains(hash))?;
    Ok(runtime.prepare_block(
      &self.history,
      self.execution_state(runtime),
      pool,
      &self.environment,
      referees,
      count,
    )?)
  }

  fn append_prepared(
    &mut self,
    runtime: &NodeRuntime,
    prepared: PreparedBlock,
  ) -> Result<TransactionPoolUpdates, ReorgError> {
    let (block, next_environment, transactions_to_drop, deferred_commitment) =
      prepared.into_parts();
    let hash = block.hash();
    // This Result is the boundary for untrusted referee references. No active
    // topology is changed if registration or execution fails.
    let inserted = self.graph.insert(block)?;
    let mut updates = self.execute_pivot(runtime, hash, Some(deferred_commitment))?;
    updates.transactions_dropped_during_preparation = transactions_to_drop;
    self.environment = next_environment;
    if inserted {
      self.accepted.push(hash);
    }
    Ok(updates)
  }
}

#[derive(Debug, Error)]
pub enum ReorgError {
  #[error(transparent)]
  Transaction(#[from] TransactionError),
  #[error(transparent)]
  Preparation(#[from] RuntimeTransactionError),
  #[error(transparent)]
  Graph(#[from] GraphError),
  #[error(transparent)]
  State(#[from] StateError),
  #[error(transparent)]
  Control(#[from] StateControlPreparationError),
  #[error(transparent)]
  Time(#[from] ProductionTimeError),
  #[error(transparent)]
  Production(#[from] RuntimeBlockProductionError),
  #[error("the selected epoch exceeds the Core block number range")]
  BlockNumberExhausted,
  #[error("the selected fork point is below the reorg boundary at epoch {boundary}")]
  BelowReorgBoundary { boundary: u64 },
  #[error(
    "the resulting latest_state epoch {resulting_latest_state} would fall below the reorg boundary at epoch {boundary}"
  )]
  LatestStateBelowReorgBoundary {
    resulting_latest_state: u64,
    boundary: u64,
  },
  #[error("rollback depth {depth} exceeds the {available} local epochs after the fixed origin")]
  InvalidDepth { depth: u64, available: u64 },
  #[error("block offset {offset} must be smaller than reorg depth {depth}")]
  InvalidBlockOffset { offset: u64, depth: u64 },
  #[error("transactions {first:?} and {second:?} use the same account nonce")]
  ConflictingTransactions { first: H256, second: H256 },
  #[error("transaction {0:?} cannot be packed in the specified block")]
  TransactionNotPacked(H256),
  #[error("transaction {0:?} was skipped while executing the specified block")]
  TransactionNotExecuted(H256),
}

struct PreparedChainChange {
  next: RuntimeState,
  change: ChainChange,
}

/// Holds the Runtime exclusively after all fallible preparation, so the owner
/// can check cancellation once more before the infallible publication step.
#[must_use = "dropping a prepared reorg discards its changes"]
pub(crate) struct ReorgCommit<'a> {
  runtime: &'a mut NodeRuntime,
  prepared: PreparedChainChange,
}

impl ReorgCommit<'_> {
  pub(crate) fn commit(self) -> ChainChange {
    self.runtime.publish_prepared_branch(self.prepared)
  }
}

/// Builds a replacement chain without publishing intermediate blocks. Dropping
/// the iterator discards its candidate; prepare_commit completes state and pool
/// preparation before handing publication back to the execution owner.
#[must_use = "a replacement chain must be prepared and committed to become visible"]
pub(crate) struct ReorgExecution<'a> {
  runtime: &'a mut NodeRuntime,
  branch: PreparedBranch,
  space: Space,
  transactions: BTreeMap<u64, Vec<BlockTransactionInput>>,
  depth: u64,
  next_offset: u64,
  failed: bool,
}

impl<'a> ReorgExecution<'a> {
  fn build_next(&mut self) -> Result<(), ReorgError> {
    let inputs = self
      .transactions
      .remove(&self.next_offset)
      .unwrap_or_default();
    let prepared = self.runtime.prepare_explicit_block(
      &self.branch.history,
      self.branch.execution_state(self.runtime),
      &self.branch.environment,
      ExplicitBlockSpec {
        space: self.space,
        inputs,
        referees: Vec::new(),
        execution_block_count: 1,
      },
    )?;
    self.branch.append_prepared(self.runtime, prepared)?;
    for result in self
      .branch
      .history
      .head_record()
      .artifacts()
      .expect("a newly executed epoch has local artifacts")
      .ordered_blocks()
      .iter()
      .flat_map(|block| block.transaction_receipts())
    {
      if result.receipt().tx_skipped() {
        return Err(ReorgError::TransactionNotExecuted(
          result.transaction().hash(),
        ));
      }
    }
    Ok(())
  }

  pub(crate) fn prepare_commit(self) -> Result<ReorgCommit<'a>, ReorgError> {
    assert!(
      !self.failed && self.next_offset == self.depth,
      "only a completely prepared replacement chain can be published"
    );
    let prepared = self.runtime.prepare_branch_change(self.branch)?;
    Ok(ReorgCommit {
      runtime: self.runtime,
      prepared,
    })
  }
}

impl Iterator for ReorgExecution<'_> {
  type Item = Result<(), ReorgError>;

  fn next(&mut self) -> Option<Self::Item> {
    if self.failed || self.next_offset == self.depth {
      return None;
    }
    let result = self.build_next();
    if result.is_ok() {
      self.next_offset += 1;
    } else {
      self.failed = true;
    }
    Some(result)
  }
}

impl FusedIterator for ReorgExecution<'_> {}

impl NodeRuntime {
  fn prepare_explicit_block(
    &self,
    history: &ChainHistory,
    execution_state: &Arc<StateVersion>,
    environment: &ProductionEnvironment,
    spec: ExplicitBlockSpec,
  ) -> Result<PreparedBlock, ReorgError> {
    let ExplicitBlockSpec {
      space,
      inputs,
      referees,
      execution_block_count,
    } = spec;
    let (epoch_height, block_number) = next_block_position(history, execution_block_count)
      .map_err(RuntimeBlockProductionError::from)?;
    let parent = history.head_record().execution_parent();
    let params = self.chain_spec.machine().params();
    let environment =
      environment.prepare_next_block(parent.timestamp, parent.gas_limit, epoch_height, params)?;
    let validation =
      TransactionValidationContext::new(self.chain_spec.machine(), block_number, epoch_height);
    let preparation = TransactionPreparation::at(self, history, execution_state);
    let mut nonces: HashMap<(AddressWithSpace, U256), H256> = HashMap::new();
    let mut transactions = Vec::new();
    for input in inputs {
      let transaction = match input {
        BlockTransactionInput::Raw(raw) => {
          let transaction = preparation.raw_transaction(&raw)?;
          if space == Space::Ethereum && transaction.space() != space {
            return Err(
              RuntimeTransactionError::InvalidInput(format!(
                "raw transaction uses {:?}; this endpoint requires {space:?}",
                transaction.space()
              ))
              .into(),
            );
          }
          transaction
        }
        BlockTransactionInput::Request(request) => {
          preparation.node_transaction(*request, |address, mut nonce| {
            // Recorded nonces have passed the protocol's bounded nonce validation.
            while nonces.contains_key(&(address, nonce)) {
              nonce += U256::one();
            }
            nonce
          })?
        }
      };
      validation.validate_for_packing(&transaction)?;
      let hash = transaction.hash();
      if history.contains_mined_transaction(&hash) {
        return Err(TransactionError::AlreadyImported.into());
      }
      if let Some(previous) = nonces.insert(
        (transaction.sender_with_space(), *transaction.nonce()),
        hash,
      ) {
        if previous == hash {
          return Err(TransactionError::AlreadyImported.into());
        }
        return Err(ReorgError::ConflictingTransactions {
          first: previous,
          second: hash,
        });
      }
      transactions.push(transaction);
    }
    let selection = BlockTransactionSelection::from_transactions(
      transactions,
      &parent,
      params,
      environment.block_gas_limit(),
      TransactionSelectionLimits::default(),
    )
    .map_err(ReorgError::TransactionNotPacked)?;
    Ok(
      PreparedBlock::from_selection(
        history,
        selection,
        &self.chain_spec,
        environment,
        referees,
        Vec::new(),
      )
      .map_err(RuntimeBlockProductionError::from)?,
    )
  }

  /// Registers a constructed branch block without changing the active pivot,
  /// transaction pool or time controls. Repeated headers are not new blocks.
  pub(crate) fn create_branch_block(
    &mut self,
    request: BranchBlockRequest,
    space: Space,
  ) -> Result<BlockRegistration, ReorgError> {
    let branch;
    let current = &self.runtime_state.history;
    let (history, execution_state) = if request.parent == current.head_record().epoch_id() {
      (current, self.runtime_state.effective_state.state())
    } else {
      branch = PreparedBranch::at(self, request.parent)?;
      (&branch.history, branch.execution_state(self))
    };
    let mut environment = self.runtime_state.production_environment;
    let parent_timestamp = history.head_record().execution_parent().timestamp;
    if let Some(timestamp) = request.timestamp {
      environment.set_next_block_timestamp(timestamp, parent_timestamp)?;
    } else {
      environment.validate_next_block_timestamp(parent_timestamp)?;
    }
    let count = self
      .runtime_state
      .graph
      .execution_block_count(&request.referees, |hash| history.contains_block(hash))?;
    let block = self
      .prepare_explicit_block(
        history,
        execution_state,
        &environment,
        ExplicitBlockSpec {
          space,
          inputs: request.transactions,
          referees: request.referees,
          execution_block_count: count,
        },
      )?
      .into_block();
    let hash = block.hash();
    if self.runtime_state.graph.insert(block)? {
      Ok(BlockRegistration::Added(
        self
          .runtime_state
          .graph
          .block(&hash)
          .expect("a newly registered block remains in its graph")
          .clone(),
      ))
    } else {
      Ok(BlockRegistration::Existing(hash))
    }
  }

  /// Explicit pivot selection is a developer control, not network fork choice.
  pub(crate) fn switch_pivot(&mut self, pivot: H256) -> Result<ChainChange, ReorgError> {
    if pivot == self.runtime_state.history.head_record().epoch_id() {
      return Ok(ChainChange::between(
        ChainChangeReason::Advance,
        &self.runtime_state,
        &self.runtime_state,
      ));
    }
    let mut branch = PreparedBranch::at(self, pivot)?;
    let timestamp = branch.history.head_record().execution_parent().timestamp;
    if branch.shared + 1 == self.runtime_state.history.epochs().len() {
      branch.environment = branch.environment.at_timestamp(timestamp);
    } else {
      branch
        .environment
        .validate_next_block_timestamp(timestamp)?;
    }
    self.publish_branch(branch)
  }

  fn rollback_target(&self, depth: u64) -> Result<H256, ReorgError> {
    let history = &self.runtime_state.history;
    let head = history.optimistic_height();
    let available = head - history.epochs()[0].epoch_height();
    if depth > available {
      return Err(ReorgError::InvalidDepth { depth, available });
    }
    Ok(
      history
        .epoch_at_height(head - depth)
        .expect("a bounded rollback target belongs to the retained history")
        .epoch_id(),
    )
  }

  pub(crate) fn rollback(&mut self, depth: u64) -> Result<ChainChange, ReorgError> {
    if depth == 0 {
      return Ok(ChainChange::between(
        ChainChangeReason::Advance,
        &self.runtime_state,
        &self.runtime_state,
      ));
    }
    let mut branch = PreparedBranch::at(self, self.rollback_target(depth)?)?;
    branch.environment = branch
      .environment
      .at_timestamp(branch.history.head_record().execution_parent().timestamp);
    self.publish_branch(branch)
  }

  /// None represents the empty depth-zero operation, after offset validation.
  pub(crate) fn begin_reorg(
    &mut self,
    depth: u64,
    inputs: Vec<(BlockTransactionInput, u64)>,
    space: Space,
  ) -> Result<Option<ReorgExecution<'_>>, ReorgError> {
    let mut transactions: BTreeMap<u64, Vec<BlockTransactionInput>> = BTreeMap::new();
    for (transaction, offset) in inputs {
      if offset >= depth {
        return Err(ReorgError::InvalidBlockOffset { offset, depth });
      }
      transactions.entry(offset).or_default().push(transaction);
    }
    if depth == 0 {
      return Ok(None);
    }
    let mut branch = PreparedBranch::at(self, self.rollback_target(depth)?)?;
    branch.environment = branch
      .environment
      .at_timestamp(branch.history.head_record().execution_parent().timestamp);
    Ok(Some(ReorgExecution {
      runtime: self,
      branch,
      space,
      transactions,
      depth,
      next_offset: 0,
      failed: false,
    }))
  }

  pub(crate) fn mine_with_referees(
    &mut self,
    referees: Vec<H256>,
  ) -> Result<RuntimeCommitOutcome, ReorgError> {
    if referees.is_empty() {
      return Ok(self.produce_and_commit_block(BlockTimestamp::Default)?);
    }
    let mut branch = PreparedBranch::at(self, self.runtime_state.history.head_record().epoch_id())?;
    let prepared = branch.prepare_block(self, &self.runtime_state.transaction_pool, referees)?;
    let transaction_pool_updates = branch.append_prepared(self, prepared)?;
    let change = self.publish_branch(branch)?;
    Ok(RuntimeCommitOutcome {
      change,
      transaction_pool_updates,
    })
  }

  fn publish_branch(&mut self, branch: PreparedBranch) -> Result<ChainChange, ReorgError> {
    let prepared = self.prepare_branch_change(branch)?;
    Ok(self.publish_prepared_branch(prepared))
  }

  fn prepare_branch_change(
    &self,
    branch: PreparedBranch,
  ) -> Result<PreparedChainChange, ReorgError> {
    let PreparedBranch {
      mut graph,
      history,
      shared,
      rejected,
      environment,
      accepted,
      ..
    } = branch;
    let boundary = self.runtime_state.epoch_positions.reorg_boundary();
    let resulting_latest_state = history.latest_state_height();
    if resulting_latest_state < boundary {
      return Err(ReorgError::LatestStateBelowReorgBoundary {
        resulting_latest_state,
        boundary,
      });
    }
    let current = &self.runtime_state.history;
    let new_head = Arc::clone(history.execution_head());
    let removed = &current.epochs()[shared + 1..];
    let reason = if removed.is_empty() {
      ChainChangeReason::Advance
    } else {
      ChainChangeReason::Reorg
    };
    let advanced = removed.is_empty() && shared + 1 < history.epochs().len();
    let state_overlay = if advanced {
      StateOverlay::empty()
    } else {
      self.runtime_state.state_overlay.clone()
    };
    let effective_state = EffectiveState::prepare(new_head.state(), &state_overlay)?;
    let epoch_positions = derive_epoch_positions(
      self.reset_state.origin_record(),
      Some(self.runtime_state.epoch_positions),
      history.latest_state_height(),
      self.confirmation_depths,
    );
    let (transaction_pool, reinserted, dropped) =
      self.reconcile_reorg_pool(&history, removed, &rejected, effective_state.state())?;
    graph.prune_replaced_history(&history_past(current), new_head.record().epoch_id());
    let mut next = RuntimeState {
      history,
      graph,
      epoch_positions,
      transaction_pool,
      production_environment: environment,
      state_overlay,
      effective_state,
    };
    next.retain_state_history(self.state_history_limit, self.confirmation_depths);
    let mut change = ChainChange::between(reason, &self.runtime_state, &next);
    change.reinserted = reinserted;
    change.dropped = dropped;
    change.accepted_blocks = accepted
      .into_iter()
      .map(|hash| {
        next
          .history
          .mined_block_by_hash(&hash)
          .expect("a newly produced branch block has a published execution position")
      })
      .collect();
    Ok(PreparedChainChange { next, change })
  }

  fn publish_prepared_branch(&mut self, prepared: PreparedChainChange) -> ChainChange {
    let PreparedChainChange { next, change } = prepared;
    self
      .checkpoints
      .retain(|_, checkpoint| next.history.contains_epoch(checkpoint.history.head()));
    self.runtime_state = next;
    change
  }

  fn reconcile_reorg_pool(
    &self,
    history: &ChainHistory,
    removed: &[Arc<EpochRecord>],
    rejected: &BTreeSet<H256>,
    effective: &Arc<StateVersion>,
  ) -> StateResult<(TransactionPool, Vec<H256>, Vec<PoolDrop>)> {
    let head = history.head_record();
    let validation = TransactionValidationContext::new(
      self.chain_spec.machine(),
      head.pivot_block_number(),
      head.epoch_height(),
    );
    let state = open_state_version(effective)?;
    let mut pool = self.runtime_state.transaction_pool.clone();
    let mut dropped = Vec::new();
    // Capture shared transaction handles before pruning this unpublished pool.
    let retained = pool
      .transactions()
      .map(|pooled| pooled.transaction().clone())
      .collect::<Vec<_>>();
    for transaction in retained {
      let hash = transaction.hash();
      if history.contains_mined_transaction(&hash) {
        pool.remove_by_hash(hash);
      } else if let Some(reason) = pool_drop_reason(&transaction, rejected, &validation, &state)? {
        pool.remove_by_hash(hash);
        dropped.push(PoolDrop { hash, reason });
      }
    }

    let mut reinserted = BTreeSet::new();
    let mut reconsidered = BTreeSet::new();
    for view in removed {
      let artifacts = view
        .artifacts()
        .expect("removed local epochs have execution artifacts");
      for block in artifacts.ordered_blocks() {
        for result in block.transaction_receipts() {
          let transaction = result.transaction();
          if result.receipt().tx_skipped() || transaction.is_system() {
            continue;
          }
          let hash = transaction.hash();
          if !reconsidered.insert(hash)
            || history.contains_mined_transaction(&hash)
            || pool.get_by_hash(hash).is_some()
          {
            continue;
          }
          if let Some(reason) = pool_drop_reason(transaction, rejected, &validation, &state)? {
            dropped.push(PoolDrop { hash, reason });
            continue;
          }
          match pool.reinsert_after_reorg(transaction.clone()) {
            Ok(TransactionPoolInsertOutcome::Inserted) => {
              reinserted.insert(hash);
            }
            Ok(TransactionPoolInsertOutcome::Replaced { previous }) => {
              let previous_hash = previous.hash();
              reinserted.remove(&previous_hash);
              dropped.push(PoolDrop {
                hash: previous_hash,
                reason: PoolDropReason::ReplacedBy(hash),
              });
              reinserted.insert(hash);
            }
            Err(_) => dropped.push(PoolDrop {
              hash,
              reason: PoolDropReason::Invalid,
            }),
          }
        }
      }
    }
    Ok((pool, reinserted.into_iter().collect(), dropped))
  }
}

fn pool_drop_reason(
  transaction: &RuntimeTransaction,
  rejected: &BTreeSet<H256>,
  validation: &TransactionValidationContext<'_>,
  state: &State<'_>,
) -> StateResult<Option<PoolDropReason>> {
  if rejected.contains(&transaction.hash()) {
    Ok(Some(PoolDropReason::ExecutionRejected))
  } else if validation.validate_for_pool_admission(transaction).is_err() {
    Ok(Some(PoolDropReason::Invalid))
  } else if *transaction.nonce() < state.nonce(&transaction.sender_with_space())? {
    Ok(Some(PoolDropReason::StaleNonce))
  } else {
    Ok(None)
  }
}
