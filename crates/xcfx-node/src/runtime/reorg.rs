//! Prepares a complete alternative execution view before publishing it.

use std::collections::{BTreeSet, HashSet};

use primitives::transaction::TransactionError;

use super::*;
use crate::chain::{EpochHistoryView, GraphError, OrderedEpoch};
use crate::production_environment::ProductionTimeError;
use crate::transaction_ingress::TransactionValidationContext;
use crate::transaction_pool::TransactionPoolInsertOutcome;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ChainChangeReason {
  Advance,
  Reorg,
  Revert,
  Reset,
}

pub(crate) enum PoolDropReason {
  Invalid(TransactionError),
  ExecutionRejected(String),
  StaleNonce,
  ReplacedBy(H256),
}

pub(crate) struct PoolDrop {
  pub(crate) hash: H256,
  pub(crate) reason: PoolDropReason,
}

/// Changed suffixes of two epoch histories sharing the same initial view.
///
/// Both suffixes are ordered by increasing epoch height. When applied to
/// visible prefixes, removal describes visibility loss, not necessarily
/// removal from the active chain.
pub(crate) struct EpochHistoryChange {
  common_ancestor: Arc<EpochView>,
  removed: Vec<Arc<EpochView>>,
  added: Vec<Arc<EpochView>>,
}

impl EpochHistoryChange {
  fn between(old: &[Arc<EpochView>], new: &[Arc<EpochView>]) -> Self {
    let shared = old
      .iter()
      .zip(new)
      .take_while(|(left, right)| Arc::ptr_eq(left, right))
      .count();

    assert!(
      shared > 0,
      "epoch history changes must retain their shared initial view",
    );

    Self {
      common_ancestor: Arc::clone(&old[shared - 1]),
      removed: old[shared..].to_vec(),
      added: new[shared..].to_vec(),
    }
  }

  // BeforeAppend is completed only after an append to the same history.
  // Its old endpoints therefore remain in the unchanged prefix. Visibility
  // need not advance along with the active history.
  fn after_append(previous_head: Arc<EpochView>, current: &[Arc<EpochView>]) -> Self {
    let previous_height = previous_head.epoch_height();
    let added_from = current.partition_point(|view| view.epoch_height() <= previous_height);

    Self {
      common_ancestor: previous_head,
      removed: Vec::new(),
      added: current[added_from..].to_vec(),
    }
  }

  pub(crate) fn common_ancestor(&self) -> &Arc<EpochView> {
    &self.common_ancestor
  }

  pub(crate) fn old_head(&self) -> &Arc<EpochView> {
    self.removed.last().unwrap_or(&self.common_ancestor)
  }

  pub(crate) fn new_head(&self) -> &Arc<EpochView> {
    self.added.last().unwrap_or(&self.common_ancestor)
  }

  pub(crate) fn removed(&self) -> &[Arc<EpochView>] {
    &self.removed
  }

  pub(crate) fn added(&self) -> &[Arc<EpochView>] {
    &self.added
  }
}

/// Stable history and visibility changes from one published Runtime transition.
///
/// The visible history pins results that become queryable even when their epochs
/// belong to the unchanged active prefix. These are domain facts; consumers apply
/// their own reporting cursor and Space-specific notification rules.
pub(crate) struct ChainChange {
  reason: ChainChangeReason,
  history: EpochHistoryChange,
  visible_history: EpochHistoryChange,
  old_header_committed: EpochHistoryView,
  new_header_committed: EpochHistoryView,
  old_epoch_positions: EpochPositions,
  new_epoch_positions: EpochPositions,
  reinserted: Vec<H256>,
  dropped: Vec<PoolDrop>,
}

/// Pins only the old endpoints needed across one in-place history append.
/// It does not retain or copy the unchanged history prefix.
pub(super) struct BeforeAppend {
  head: Arc<EpochView>,
  latest_state: Arc<EpochView>,
  header_committed: EpochHistoryView,
  epoch_positions: EpochPositions,
}

impl BeforeAppend {
  /// Called after the same Runtime has completed one successful ordinary commit.
  pub(super) fn finish(self, new: &RuntimeState) -> ChainChange {
    ChainChange {
      reason: ChainChangeReason::Advance,
      history: EpochHistoryChange::after_append(self.head, new.history.views()),
      visible_history: EpochHistoryChange::after_append(
        self.latest_state,
        new.history.latest_state_views(),
      ),
      old_header_committed: self.header_committed,
      new_header_committed: new.history.latest_header_committed_epoch(),
      old_epoch_positions: self.epoch_positions,
      new_epoch_positions: new.epoch_positions,
      reinserted: Vec::new(),
      dropped: Vec::new(),
    }
  }
}

impl ChainChange {
  pub(super) fn before_append(old: &RuntimeState) -> BeforeAppend {
    BeforeAppend {
      head: Arc::clone(old.history.optimistic_head()),
      latest_state: Arc::clone(old.history.latest_state_epoch()),
      header_committed: old.history.latest_header_committed_epoch(),
      epoch_positions: old.epoch_positions,
    }
  }

  pub(super) fn between(reason: ChainChangeReason, old: &RuntimeState, new: &RuntimeState) -> Self {
    Self {
      reason,
      history: EpochHistoryChange::between(old.history.views(), new.history.views()),
      visible_history: EpochHistoryChange::between(
        old.history.latest_state_views(),
        new.history.latest_state_views(),
      ),
      old_header_committed: old.history.latest_header_committed_epoch(),
      new_header_committed: new.history.latest_header_committed_epoch(),
      old_epoch_positions: old.epoch_positions,
      new_epoch_positions: new.epoch_positions,
      reinserted: Vec::new(),
      dropped: Vec::new(),
    }
  }

  pub(crate) fn reason(&self) -> ChainChangeReason {
    self.reason
  }

  pub(crate) fn history(&self) -> &EpochHistoryChange {
    &self.history
  }

  pub(crate) fn visible_history(&self) -> &EpochHistoryChange {
    &self.visible_history
  }

  pub(crate) fn old_header_committed(&self) -> &EpochHistoryView {
    &self.old_header_committed
  }

  pub(crate) fn new_header_committed(&self) -> &EpochHistoryView {
    &self.new_header_committed
  }

  pub(crate) fn old_epoch_positions(&self) -> EpochPositions {
    self.old_epoch_positions
  }

  pub(crate) fn new_epoch_positions(&self) -> EpochPositions {
    self.new_epoch_positions
  }

  pub(crate) fn reinserted(&self) -> &[H256] {
    &self.reinserted
  }

  pub(crate) fn dropped(&self) -> &[PoolDrop] {
    &self.dropped
  }
}

struct PreparedHistory {
  history: ChainHistory,
  shared: usize,
  rejected: BTreeMap<H256, String>,
}

#[derive(Debug, Error)]
pub(crate) enum ReorgError {
  #[error(transparent)]
  Transaction(#[from] TransactionError),
  #[error(transparent)]
  Graph(#[from] GraphError),
  #[error(transparent)]
  State(#[from] cfx_statedb::Error),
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
}

impl NodeRuntime {
  /// Builds a detached local block using the same selection and Header rules as mining.
  pub(crate) fn create_branch_block(
    &mut self,
    parent: H256,
    referees: Vec<H256>,
    transactions: Vec<RuntimeTransaction>,
    timestamp: Option<u64>,
    nonce: U256,
  ) -> Result<H256, ReorgError> {
    let PreparedHistory { history, .. } =
      self.prepare_history(&self.runtime_state.graph, parent)?;
    let head = history.optimistic_head();
    let execution_state = if parent == self.optimistic_head().state().epoch_id {
      Arc::clone(self.runtime_state.effective_state.state())
    } else {
      Arc::clone(&head.state().version)
    };
    let mut environment = self.runtime_state.production_environment;
    if let Some(timestamp) = timestamp {
      environment.set_next_block_timestamp(timestamp, head.execution_parent().timestamp)?;
    } else {
      environment.validate_next_block_timestamp(head.execution_parent().timestamp)?;
    }
    let mut pool = TransactionPool::new(self.transaction_pool_policy);
    let spec = self
      .chain_spec
      .machine()
      .spec(head.pivot_block_number(), head.epoch_height());
    let validation = TransactionValidationContext::new(
      self.chain_spec.machine().params(),
      &spec,
      head.epoch_height(),
    );
    for transaction in transactions {
      validation.validate_runtime_for_pool_admission(&transaction)?;
      pool.insert(transaction)?;
    }
    let mut past = HashSet::from([self.reset_state.initial_view.state().epoch_id]);
    for view in history.views() {
      if let Some(artifacts) = view.artifacts() {
        past.extend(artifacts.all_blocks().map(RuntimeBlock::hash));
      }
    }
    let count = self
      .runtime_state
      .graph
      .execution_block_count(&referees, &past)?;
    let prepared = self.prepare_block(
      &history,
      &execution_state,
      &pool,
      &environment,
      referees,
      nonce,
      count,
    )?;
    let block = prepared.into_block();
    let hash = block.hash();
    self.register_block(block)?;
    Ok(hash)
  }

  /// Registers topology without executing it or changing the active pivot.
  pub(crate) fn register_block(&mut self, block: RuntimeBlock) -> Result<bool, GraphError> {
    self.runtime_state.graph.insert(block)
  }

  /// Releases detached topology. Checkpoints and outstanding views keep their own pins.
  pub(crate) fn prune_detached_blocks(&mut self) -> usize {
    let graph = &mut self.runtime_state.graph;
    let before = graph.len();
    graph.retain_ancestors([self
      .runtime_state
      .history
      .optimistic_head()
      .state()
      .epoch_id]);
    before - graph.len()
  }

  pub(crate) fn retained_block_count(&self) -> usize {
    self.runtime_state.graph.len()
  }

  /// Explicit pivot selection is a developer control, not a network fork-choice rule.
  pub(crate) fn switch_pivot(&mut self, pivot: H256) -> Result<ChainChange, ReorgError> {
    if pivot
      == self
        .runtime_state
        .history
        .optimistic_head()
        .state()
        .epoch_id
    {
      return Ok(ChainChange::between(
        ChainChangeReason::Advance,
        &self.runtime_state,
        &self.runtime_state,
      ));
    }
    self.publish_pivot(self.runtime_state.graph.clone(), pivot)
  }

  fn prepare_history(
    &self,
    graph: &BlockGraph,
    pivot: H256,
  ) -> Result<PreparedHistory, ReorgError> {
    let path = graph.pivot_path(pivot)?;
    let current = &self.runtime_state.history;
    let shared = path
      .iter()
      .zip(current.views().iter().skip(1))
      .take_while(|(hash, view)| **hash == view.state().epoch_id)
      .count();
    let ancestor = &current.views()[shared];
    let boundary = self.runtime_state.epoch_positions.reorg_boundary();
    if ancestor.epoch_height() < boundary {
      return Err(ReorgError::BelowReorgBoundary { boundary });
    }
    let mut history = current.rebuild_through(ancestor);
    let mut rejected = BTreeMap::new();
    let mut past = HashSet::from([self.reset_state.initial_view.state().epoch_id]);
    for view in history.views() {
      if let Some(artifacts) = view.artifacts() {
        past.extend(artifacts.all_blocks().map(RuntimeBlock::hash));
      }
    }

    for (offset, hash) in path.iter().skip(shared).enumerate() {
      let parent = Arc::clone(history.optimistic_head());
      let OrderedEpoch { blocks, skipped } = graph.ordered_epoch(*hash, &past);
      let start = parent
        .pivot_block_number()
        .checked_add(1)
        .ok_or(ReorgError::BlockNumberExhausted)?;
      start
        .checked_add(blocks.len() as u64)
        .ok_or(ReorgError::BlockNumberExhausted)?;
      let extends_current_head = offset == 0 && shared + 1 == current.views().len();
      let execution_state = if extends_current_head {
        self.runtime_state.effective_state.state()
      } else {
        &parent.state().version
      };
      let (executed, _) = execute_ordered_epoch(
        self.chain_spec.machine(),
        &parent.execution_parent(),
        parent.state(),
        execution_state,
        parent.pos_context(),
        start,
        blocks,
      )?;
      for result in executed.transactions() {
        if result.disposition() == TransactionExecutionDisposition::SkippedDrop {
          rejected.insert(
            result.transaction().hash(),
            result
              .execution_error_message()
              .unwrap_or_default()
              .to_owned(),
          );
        }
      }
      let next = Arc::new(EpochView::from_executed_epoch(
        self.chain_spec.machine(),
        executed,
        skipped,
        extends_current_head && !self.runtime_state.state_overlay.is_empty(),
      ));
      let artifacts = next
        .artifacts()
        .expect("a newly executed epoch must have local artifacts");
      past.extend(artifacts.all_blocks().map(RuntimeBlock::hash));
      history.append_executed_epoch(next);
    }
    Ok(PreparedHistory {
      history,
      shared,
      rejected,
    })
  }

  fn publish_pivot(&mut self, graph: BlockGraph, pivot: H256) -> Result<ChainChange, ReorgError> {
    let PreparedHistory {
      history,
      shared,
      rejected,
    } = self.prepare_history(&graph, pivot)?;
    let current = &self.runtime_state.history;
    let new_head = Arc::clone(history.optimistic_head());
    let removed = &current.views()[shared + 1..];
    let reason = if removed.is_empty() {
      ChainChangeReason::Advance
    } else {
      ChainChangeReason::Reorg
    };
    let advanced = removed.is_empty() && shared + 1 < history.views().len();
    let state_overlay = if advanced {
      StateOverlay::empty()
    } else {
      self.runtime_state.state_overlay.clone()
    };
    let effective_state = EffectiveState::prepare(new_head.state(), &state_overlay)?;
    let mut production_environment = self.runtime_state.production_environment;
    if advanced {
      production_environment =
        production_environment.at_timestamp(new_head.execution_parent().timestamp);
    } else {
      production_environment
        .validate_next_block_timestamp(new_head.execution_parent().timestamp)?;
    }
    let epoch_positions = derive_epoch_positions(
      &self.reset_state.initial_view,
      Some(self.runtime_state.epoch_positions),
      history.latest_state_height(),
      self.confirmation_depths,
    );

    let (transaction_pool, reinserted, dropped) =
      self.reconcile_reorg_pool(&history, removed, &rejected, effective_state.state())?;

    let next = RuntimeState {
      history,
      graph,
      epoch_positions,
      transaction_pool,
      production_environment,
      state_overlay,
      effective_state,
    };
    let mut change = ChainChange::between(reason, &self.runtime_state, &next);
    change.reinserted = reinserted;
    change.dropped = dropped;
    self
      .checkpoints
      .retain(|_, checkpoint| next.history.contains_view(&checkpoint.history_head));
    self.runtime_state = next;
    Ok(change)
  }

  fn reconcile_reorg_pool(
    &self,
    history: &ChainHistory,
    removed: &[Arc<EpochView>],
    rejected: &BTreeMap<H256, String>,
    effective: &Arc<StateVersion>,
  ) -> StateResult<(TransactionPool, Vec<H256>, Vec<PoolDrop>)> {
    let head = history.optimistic_head();
    let spec = self
      .chain_spec
      .machine()
      .spec(head.pivot_block_number(), head.epoch_height());
    let validation = TransactionValidationContext::new(
      self.chain_spec.machine().params(),
      &spec,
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
      } else if let Some(error) = rejected.get(&hash) {
        pool.remove_by_hash(hash);
        dropped.push(PoolDrop {
          hash,
          reason: PoolDropReason::ExecutionRejected(error.clone()),
        });
      } else if let Err(error) = validation.validate_runtime_for_pool_admission(&transaction) {
        pool.remove_by_hash(hash);
        dropped.push(PoolDrop {
          hash,
          reason: PoolDropReason::Invalid(error),
        });
      } else if *transaction.nonce() < state.nonce(&transaction.sender_with_space())? {
        pool.remove_by_hash(hash);
        dropped.push(PoolDrop {
          hash,
          reason: PoolDropReason::StaleNonce,
        });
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
          if result.receipt().tx_skipped() || matches!(transaction, RuntimeTransaction::System(_)) {
            continue;
          }
          let hash = transaction.hash();
          if !reconsidered.insert(hash)
            || history.contains_mined_transaction(&hash)
            || pool.get_by_hash(hash).is_some()
          {
            continue;
          }
          if let Some(error) = rejected.get(&hash) {
            dropped.push(PoolDrop {
              hash,
              reason: PoolDropReason::ExecutionRejected(error.clone()),
            });
            continue;
          }
          if let Err(error) = validation.validate_runtime_for_pool_admission(transaction) {
            dropped.push(PoolDrop {
              hash,
              reason: PoolDropReason::Invalid(error),
            });
            continue;
          }
          if *transaction.nonce() < state.nonce(&transaction.sender_with_space())? {
            dropped.push(PoolDrop {
              hash,
              reason: PoolDropReason::StaleNonce,
            });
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
            Err(error) => dropped.push(PoolDrop {
              hash,
              reason: PoolDropReason::Invalid(error),
            }),
          }
        }
      }
    }
    Ok((pool, reinserted.into_iter().collect(), dropped))
  }
}
