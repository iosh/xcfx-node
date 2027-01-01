//! Coordinates execution, state controls, transaction pool updates, and recovery.

mod epoch_positions;
mod fees;
mod logs;
mod mining;
mod pool;
mod query;
mod reorg;
mod signing;
mod simulation;
mod trace;
mod transactions;

use mining::PreparedBlock;

use crate::{
  block_producer::RuntimeBlock,
  chain::{BlockGraph, ChainHistory, ChainHistoryCheckpoint, EpochExecutionView, EpochRecord},
  execution::{
    DeferredStateValidity, EpochExecutionContext, TransactionExecutionDisposition,
    execute_ordered_epoch,
  },
  genesis::{GenesisError, GenesisHeaderInput, execute_genesis_with_pos},
  pos::GenesisPosDefinition,
  production_environment::{ProductionDefaults, ProductionEnvironment, ProductionTimeError},
  rewards::PendingRewardSettlement,
  signing::{ImpersonationState, SigningKeys},
  state::{CommittedStateVersion, StateError, StateResult, StateVersion},
  state_overlay::{StateControlBatch, StateControlPreparationError, StateOverlay},
  transaction_pool::{
    AccountKey, TransactionPool, TransactionPoolCheckpoint, TransactionPoolPolicy,
  },
};
use cfx_statedb::global_params::TOTAL_GLOBAL_PARAMS;
use cfx_types::{Address, AddressWithSpace, H256, U256};
use epoch_positions::{ConfirmationDepths, derive_epoch_positions};
pub(crate) use epoch_positions::{EpochPosition, EpochPositionSource, EpochPositions};
pub use fees::FeeQueryError;
use imbl::OrdMap;
pub use mining::{BlockPreparationError, RuntimeBlockProductionError};
pub use pool::{
  AccountPoolTransactions, CorePoolStatus, PoolAccountInfo, PoolContent, PoolQueryScope,
  PoolTransactionCounts, PoolTransactionInfo, PoolTransactionStatus, QueuedReason,
};
use primitives::block::BlockHeight;
pub use query::{
  ChainInfo, CheckpointInfo, CoreBlock, CoreBlockQueryError, CoreBlockRewards,
  CoreBlockRewardsError, CoreBlockSelector, CoreDebugTransactions, CoreEpochQueryError,
  CoreEpochReceipts, CoreReceipt, CoreStorageRootError, CoreTransaction, EpochSelector,
  EspaceBlock, EspaceBlockReceipts, EspaceBlockSelector, EspaceReceipt, EspaceTransaction,
  NodeLimits, StateQueryError, StateSelectionError, StateSelector, StateUnavailable,
};
pub(crate) use reorg::{BlockRegistration, BranchBlockRequest, HistoryBoundary};
pub use reorg::{
  BlockTransactionInput, ChainChange, ChainChangeReason, EpochHistoryChange, PoolDrop,
  PoolDropReason, ReorgError,
};
pub use simulation::RuntimeSimulationError;
use std::{
  collections::BTreeMap,
  num::NonZeroUsize,
  sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
  },
};
use thiserror::Error;
pub use trace::{
  CoreBlockTrace, CoreEpochTrace, GethBlockTraceEntry, GethTracer, RuntimeTraceError,
};
pub use transactions::RuntimeTransactionError;
use xcfx_execution::{
  chain_spec::ChainSpec, runtime_transaction::RuntimeTransaction,
  transaction_validation::TransactionValidationContext,
};
use xcfx_fork::{base::ExecutionCommitment, service::ForkClient};
use xcfx_state::{State, balance::BalanceChangeError};

static NEXT_RUNTIME_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct RuntimeInstanceId(u64);

fn allocate_runtime_instance_id() -> RuntimeInstanceId {
  let id = NEXT_RUNTIME_INSTANCE_ID
    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
      current.checked_add(1)
    })
    .expect("Runtime instance ID space exhausted");

  RuntimeInstanceId(id)
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CheckpointId {
  runtime_instance_id: RuntimeInstanceId,
  sequence: u64,
}

impl CheckpointId {
  /// Returns the sequence in the originating Runtime's namespace.
  pub const fn sequence(self) -> u64 {
    self.sequence
  }
}

pub(crate) struct TransactionPoolUpdates {
  pub(crate) transactions_dropped_during_preparation: Vec<RuntimeTransaction>,
}

/// Facts exposed after one Runtime transition has updated history, indexes, and the pool.
pub struct RuntimeCommitOutcome {
  pub(crate) change: ChainChange,
  pub(crate) transaction_pool_updates: TransactionPoolUpdates,
}

impl RuntimeCommitOutcome {
  /// Published history, visibility, and pool reconciliation changes.
  pub fn change(&self) -> &ChainChange {
    &self.change
  }

  /// Pool transactions dropped while preparing this block.
  pub fn dropped_during_preparation(&self) -> &[RuntimeTransaction] {
    &self
      .transaction_pool_updates
      .transactions_dropped_during_preparation
  }
}

fn open_state_version(version: &Arc<StateVersion>) -> StateResult<State<'static>> {
  State::from_database(version.open_database()).map_err(Into::into)
}

/// The state currently used by Runtime consumers.
#[derive(Clone)]
struct EffectiveState {
  state: Arc<StateVersion>,
}

impl EffectiveState {
  fn from_committed(committed_state: &CommittedStateVersion) -> Self {
    Self {
      state: Arc::clone(&committed_state.version),
    }
  }

  fn prepare(
    committed_state: &CommittedStateVersion,
    overlay: &StateOverlay,
  ) -> Result<Self, StateControlPreparationError> {
    let state = overlay.prepare_effective_state(committed_state)?;

    Ok(Self { state })
  }

  fn state(&self) -> &Arc<StateVersion> {
    &self.state
  }
}

struct RuntimeState {
  history: ChainHistory,
  graph: BlockGraph,
  epoch_positions: EpochPositions,
  transaction_pool: TransactionPool,
  production_environment: ProductionEnvironment,
  state_overlay: StateOverlay,
  effective_state: EffectiveState,
}

impl RuntimeState {
  fn retain_state_history(&mut self, limit: Option<NonZeroUsize>, depths: ConfirmationDepths) {
    let Some(limit) = limit else { return };
    let recent_depth = (limit.get() - 1) as u64;
    // Start from latest_state after the deepest permitted rollback. Retain
    // its recent window and every following state that will become confirmed
    // as the chain advances; evicted versions cannot be reconstructed.
    let recovery_from = self
      .epoch_positions
      .reorg_boundary()
      .saturating_sub(recent_depth.max(depths.confirmed));
    let initial = self.history.epochs()[0].epoch_height();
    // Stable selectors and the reset origin can lie outside this window.
    let pinned = self.epoch_positions.pinned_heights(initial);
    self
      .history
      .retain_states_from(recovery_from.max(initial), &pinned);
  }
}

/// Chain and execution state shared by file export and a loaded reset point.
/// A fork client still refers to the live cache, which file export captures separately.
pub(crate) struct RuntimeSnapshot {
  pub(crate) epochs: Vec<Arc<EpochRecord>>,
  pub(crate) states: OrdMap<BlockHeight, Arc<EpochExecutionView>>,
  pub(crate) graph: BlockGraph,
  pub(crate) epoch_positions: EpochPositions,
  pub(crate) transaction_pool: TransactionPoolCheckpoint,
  pub(crate) production_environment: ProductionEnvironment,
  pub(crate) state_overlay: StateOverlay,
}

impl RuntimeSnapshot {
  fn build_runtime_state(
    &self,
    transaction_pool_policy: TransactionPoolPolicy,
    effective_state: Option<EffectiveState>,
  ) -> Result<RuntimeState, &'static str> {
    let history = ChainHistory::from_records(&self.epochs, self.states.clone())?;
    let effective_state = match effective_state {
      Some(state) => state,
      None => EffectiveState::prepare(history.execution_head().state(), &self.state_overlay)
        .map_err(|_| "state controls cannot be applied to the restored state")?,
    };
    Ok(RuntimeState {
      history,
      graph: self.graph.clone(),
      epoch_positions: self.epoch_positions,
      transaction_pool: TransactionPool::from_checkpoint(
        transaction_pool_policy,
        &self.transaction_pool,
      ),
      production_environment: self.production_environment,
      state_overlay: self.state_overlay.clone(),
      effective_state,
    })
  }
}

struct LoadedResetState {
  snapshot: RuntimeSnapshot,
  effective_state: EffectiveState,
}

enum ResetState {
  Initial(Arc<EpochExecutionView>),
  Loaded(Box<LoadedResetState>),
}

impl ResetState {
  fn origin_record(&self) -> &Arc<EpochRecord> {
    match self {
      Self::Initial(view) => view.record(),
      Self::Loaded(saved) => &saved.snapshot.epochs[0],
    }
  }

  fn build_runtime_state(
    &self,
    transaction_pool_policy: TransactionPoolPolicy,
    production_defaults: &ProductionDefaults,
    confirmation_depths: ConfirmationDepths,
  ) -> RuntimeState {
    let initial_view = match self {
      Self::Initial(view) => view,
      Self::Loaded(saved) => {
        return saved
          .snapshot
          .build_runtime_state(transaction_pool_policy, Some(saved.effective_state.clone()))
          .expect("a validated reset point must rebuild its own history");
      }
    };
    let reset_base_timestamp = initial_view.record().execution_parent().timestamp;
    let history = ChainHistory::from_initial(Arc::clone(initial_view));
    let effective_state = EffectiveState::from_committed(history.execution_head().state());

    RuntimeState {
      graph: BlockGraph::new(initial_view.record().execution_parent()),
      epoch_positions: derive_epoch_positions(
        initial_view.record(),
        None,
        history.latest_state_height(),
        confirmation_depths,
      ),
      history,
      transaction_pool: TransactionPool::new(transaction_pool_policy),
      production_environment: production_defaults.build_environment(reset_base_timestamp),
      state_overlay: StateOverlay::empty(),
      effective_state,
    }
  }
}

struct Checkpoint {
  history: ChainHistoryCheckpoint,
  graph: BlockGraph,
  epoch_positions: EpochPositions,
  transaction_pool: TransactionPoolCheckpoint,
  production_environment: ProductionEnvironment,
  state_overlay: StateOverlay,
  effective_state: EffectiveState,
}

impl Checkpoint {
  fn capture(runtime_state: &RuntimeState) -> Self {
    Self {
      history: runtime_state.history.capture_checkpoint(),
      graph: runtime_state.graph.clone(),
      epoch_positions: runtime_state.epoch_positions,
      transaction_pool: runtime_state.transaction_pool.capture_checkpoint(),
      production_environment: runtime_state.production_environment,
      state_overlay: runtime_state.state_overlay.clone(),
      effective_state: runtime_state.effective_state.clone(),
    }
  }

  fn build_runtime_state(
    &self,
    current_runtime_state: &RuntimeState,
    transaction_pool_policy: TransactionPoolPolicy,
  ) -> RuntimeState {
    let history = current_runtime_state
      .history
      .restore_checkpoint(&self.history);

    RuntimeState {
      history,
      graph: self.graph.clone(),
      epoch_positions: self.epoch_positions,
      transaction_pool: TransactionPool::from_checkpoint(
        transaction_pool_policy,
        &self.transaction_pool,
      ),
      production_environment: self.production_environment,
      state_overlay: self.state_overlay.clone(),
      effective_state: self.effective_state.clone(),
    }
  }
}
/// Execution rules, signing keys, and local policies for Genesis and Fork startup.
pub(crate) struct RuntimeConfig {
  pub(crate) chain_spec: Arc<ChainSpec>,
  pub(crate) signing_keys: SigningKeys,
  pub(crate) production_defaults: ProductionDefaults,
  pub(crate) transaction_pool_policy: TransactionPoolPolicy,
  pub(crate) max_state_controls: usize,
  pub(crate) state_history_limit: Option<NonZeroUsize>,
  pub(crate) confirmed_depth: u64,
  pub(crate) finalized_depth: u64,
}

pub(crate) struct NodeRuntime {
  chain_spec: Arc<ChainSpec>,
  production_defaults: ProductionDefaults,
  signing_keys: SigningKeys,
  impersonation: ImpersonationState,
  transaction_pool_policy: TransactionPoolPolicy,
  max_state_controls: usize,
  state_history_limit: Option<NonZeroUsize>,
  confirmation_depths: ConfirmationDepths,
  reset_state: ResetState,
  runtime_state: RuntimeState,
  checkpoints: BTreeMap<u64, Checkpoint>,
  runtime_instance_id: RuntimeInstanceId,
  next_checkpoint_sequence: u64,
}

impl NodeRuntime {
  pub(crate) fn from_genesis(
    config: RuntimeConfig,
    allocations: BTreeMap<AddressWithSpace, U256>,
    header: GenesisHeaderInput,
    pos_definition: GenesisPosDefinition,
  ) -> Result<Self, GenesisError> {
    let genesis = execute_genesis_with_pos(
      Arc::clone(config.chain_spec.machine()),
      allocations,
      header,
      &pos_definition,
      &crate::pos::default_pos_state_config(),
    )?;

    Ok(Self::from_initial(
      config,
      Arc::new(EpochExecutionView::from_genesis(genesis)),
    ))
  }

  /// Requires a base compatible with the local execution settings and validated
  /// initial globals. Funding completes before the Runtime is created. The
  /// caller retains ownership of the remote read task, including on failure.
  pub(crate) fn from_fork(
    config: RuntimeConfig,
    client: ForkClient,
    globals: [U256; TOTAL_GLOBAL_PARAMS],
    allocations: BTreeMap<AddressWithSpace, U256>,
  ) -> Result<Self, BalanceChangeError> {
    let initial_view = EpochExecutionView::from_fork(client, globals, allocations)?;
    Ok(Self::from_initial(config, Arc::new(initial_view)))
  }

  fn from_initial(config: RuntimeConfig, initial_view: Arc<EpochExecutionView>) -> Self {
    let reset_state = ResetState::Initial(initial_view);
    let runtime_state = reset_state.build_runtime_state(
      config.transaction_pool_policy,
      &config.production_defaults,
      ConfirmationDepths {
        confirmed: config.confirmed_depth,
        finalized: config.finalized_depth,
      },
    );
    Self::new(config, reset_state, runtime_state)
  }

  pub(crate) fn from_loaded(
    config: RuntimeConfig,
    snapshot: RuntimeSnapshot,
  ) -> Result<Self, &'static str> {
    let runtime_state = snapshot.build_runtime_state(config.transaction_pool_policy, None)?;
    let reset_state = ResetState::Loaded(Box::new(LoadedResetState {
      effective_state: runtime_state.effective_state.clone(),
      snapshot,
    }));
    let runtime = Self::new(config, reset_state, runtime_state);
    runtime.validate_restored_pool()?;
    Ok(runtime)
  }

  fn validate_restored_pool(&self) -> Result<(), &'static str> {
    if self.runtime_state.transaction_pool.len() == 0 {
      return Ok(());
    }
    let history = &self.runtime_state.history;
    let head = history.head_record();
    let validation = TransactionValidationContext::new(
      self.chain_spec.machine(),
      head.pivot_block_number(),
      head.epoch_height(),
    );
    let state = self
      .open_effective_state_for_reading()
      .map_err(|_| "restored transaction pool state is unavailable")?;
    for pooled in self.runtime_state.transaction_pool.transactions() {
      let tx = pooled.transaction();
      let nonce = state
        .nonce(&tx.sender_with_space())
        .map_err(|_| "restored transaction pool nonce is unavailable")?;
      if history.contains_mined_transaction(&tx.hash()) || tx.nonce() < &nonce {
        return Err("restored pool contains a mined or stale transaction");
      }
      validation
        .validate_for_pool_admission(tx)
        .map_err(|_| "restored pool contains an invalid transaction")?;
    }
    Ok(())
  }

  pub(crate) fn capture_snapshot(&self) -> (Arc<ChainSpec>, RuntimeSnapshot) {
    let state = &self.runtime_state;
    (
      Arc::clone(&self.chain_spec),
      RuntimeSnapshot {
        epochs: state.history.epochs().to_vec(),
        states: state.history.states().clone(),
        graph: state.graph.clone(),
        epoch_positions: state.epoch_positions,
        transaction_pool: state.transaction_pool.capture_checkpoint(),
        production_environment: state.production_environment,
        state_overlay: state.state_overlay.clone(),
      },
    )
  }

  fn new(config: RuntimeConfig, reset_state: ResetState, runtime_state: RuntimeState) -> Self {
    let RuntimeConfig {
      chain_spec,
      signing_keys,
      production_defaults,
      transaction_pool_policy,
      max_state_controls,
      state_history_limit,
      confirmed_depth,
      finalized_depth,
    } = config;
    let confirmation_depths = ConfirmationDepths {
      confirmed: confirmed_depth,
      finalized: finalized_depth,
    };
    Self {
      chain_spec,
      production_defaults,
      signing_keys,
      impersonation: ImpersonationState::default(),
      transaction_pool_policy,
      max_state_controls,
      state_history_limit,
      confirmation_depths,
      reset_state,
      runtime_state,
      checkpoints: BTreeMap::new(),
      runtime_instance_id: allocate_runtime_instance_id(),
      next_checkpoint_sequence: 1,
    }
  }

  /// Creates a handle in this Runtime's namespace without checking availability.
  /// Availability is checked by `revert_to_checkpoint`.
  pub(crate) fn checkpoint_id(&self, sequence: u64) -> CheckpointId {
    CheckpointId {
      runtime_instance_id: self.runtime_instance_id,
      sequence,
    }
  }

  /// Captures the recoverable Runtime state and returns an instance-local handle.
  /// Creating a checkpoint does not evict earlier checkpoints.
  ///
  /// # Panics
  ///
  /// Panics if the checkpoint ID sequence is exhausted.
  pub(crate) fn create_checkpoint(&mut self) -> CheckpointId {
    let next_checkpoint_sequence = self
      .next_checkpoint_sequence
      .checked_add(1)
      .expect("checkpoint ID space exhausted");

    let checkpoint_id = self.checkpoint_id(self.next_checkpoint_sequence);
    let checkpoint = Checkpoint::capture(&self.runtime_state);

    let _ = self.checkpoints.insert(checkpoint_id.sequence, checkpoint);

    self.next_checkpoint_sequence = next_checkpoint_sequence;

    checkpoint_id
  }

  pub(crate) fn revert_to_checkpoint(
    &mut self,
    checkpoint_id: CheckpointId,
  ) -> Option<ChainChange> {
    let next_runtime_state = {
      let checkpoint = self.checkpoint(checkpoint_id)?;

      checkpoint.build_runtime_state(&self.runtime_state, self.transaction_pool_policy)
    };

    let change = ChainChange::between(
      ChainChangeReason::Revert,
      &self.runtime_state,
      &next_runtime_state,
    );

    // The target and every checkpoint created after it become unavailable.
    let _invalidated_checkpoints = self.checkpoints.split_off(&checkpoint_id.sequence);

    self.runtime_state = next_runtime_state;

    Some(change)
  }

  pub(crate) fn production_defaults(&self) -> &ProductionDefaults {
    &self.production_defaults
  }

  pub(crate) fn reset(&mut self) -> ChainChange {
    let next_runtime_state = self.reset_state.build_runtime_state(
      self.transaction_pool_policy,
      &self.production_defaults,
      self.confirmation_depths,
    );

    let change = ChainChange::between(
      ChainChangeReason::Reset,
      &self.runtime_state,
      &next_runtime_state,
    );

    self.runtime_state = next_runtime_state;
    self.checkpoints.clear();
    self.impersonation.clear();

    // Keep checkpoint IDs monotonic so cleared IDs are never reused.
    change
  }

  /// Replaces the baseline with a newly loaded fork view. On funding failure,
  /// the existing Runtime state remains untouched.
  pub(crate) fn reset_to_fork(
    &mut self,
    chain_spec: Arc<ChainSpec>,
    client: ForkClient,
    globals: [U256; TOTAL_GLOBAL_PARAMS],
    initial_balance: U256,
  ) -> Result<ChainChange, BalanceChangeError> {
    let allocations = self.signing_keys.allocations(initial_balance);

    let initial_view = Arc::new(EpochExecutionView::from_fork(client, globals, allocations)?);
    let next_reset_state = ResetState::Initial(initial_view);
    let next_runtime_state = next_reset_state.build_runtime_state(
      self.transaction_pool_policy,
      &self.production_defaults,
      self.confirmation_depths,
    );

    let change = ChainChange::between(
      ChainChangeReason::Reset,
      &self.runtime_state,
      &next_runtime_state,
    );

    self.chain_spec = chain_spec;
    self.reset_state = next_reset_state;
    self.runtime_state = next_runtime_state;
    self.checkpoints.clear();
    self.impersonation.clear();

    Ok(change)
  }

  /// Applies a validated control batch to the effective state and removes pool
  /// transactions made stale by nonce changes.
  ///
  /// Runtime state is updated only after state preparation and the pool
  /// reconciliation plan are complete.
  pub(crate) fn apply_state_control_batch(
    &mut self,
    batch: &StateControlBatch,
  ) -> Result<(), StateControlPreparationError> {
    if batch.is_empty() {
      return Ok(());
    }

    let retained = self.runtime_state.state_overlay.len();
    if retained
      .checked_add(batch.len())
      .is_none_or(|total| total > self.max_state_controls)
    {
      return Err(StateControlPreparationError::Capacity {
        retained,
        requested: batch.len(),
        limit: self.max_state_controls,
      });
    }

    let next_overlay = self.runtime_state.state_overlay.with_appended(batch);
    let next_effective_state = EffectiveState::prepare(
      self.runtime_state.history.execution_head().state(),
      &next_overlay,
    )?;
    let account_nonces = self.read_nonces_for_pool_reconciliation(batch, &next_effective_state)?;
    let reconciliation = self
      .runtime_state
      .transaction_pool
      .prepare_nonce_reconciliation(Vec::<H256>::new(), account_nonces);

    self.runtime_state.state_overlay = next_overlay;
    self.runtime_state.effective_state = next_effective_state;
    self
      .runtime_state
      .transaction_pool
      .apply_reconciliation(reconciliation);

    Ok(())
  }

  fn read_nonces_for_pool_reconciliation(
    &self,
    batch: &StateControlBatch,
    effective_state: &EffectiveState,
  ) -> Result<BTreeMap<AccountKey, U256>, StateControlPreparationError> {
    let nonce_targets = batch.nonce_targets();

    if nonce_targets.is_empty() {
      return Ok(BTreeMap::new());
    }

    let state = open_state_version(effective_state.state())?;
    let mut account_nonces = BTreeMap::new();

    for address in nonce_targets {
      account_nonces.insert((address.address, address.space), state.nonce(&address)?);
    }

    Ok(account_nonces)
  }

  pub(crate) fn set_author(&mut self, author: Address) -> Address {
    self.runtime_state.production_environment.set_author(author)
  }

  pub(crate) fn increase_time(&mut self, increment: u64) -> Result<i64, ProductionTimeError> {
    self
      .runtime_state
      .production_environment
      .increase_time(increment)
  }

  pub(crate) fn set_next_block_timestamp(
    &mut self,
    timestamp: u64,
  ) -> Result<(), ProductionTimeError> {
    let parent_timestamp = self.optimistic_head_timestamp();

    self
      .runtime_state
      .production_environment
      .set_next_block_timestamp(timestamp, parent_timestamp)
  }

  pub(crate) fn set_block_timestamp_interval(&mut self, interval: u64) {
    self
      .runtime_state
      .production_environment
      .set_block_timestamp_interval(interval);
  }

  pub(crate) fn remove_block_timestamp_interval(&mut self) -> bool {
    self
      .runtime_state
      .production_environment
      .remove_block_timestamp_interval()
  }

  fn optimistic_head_timestamp(&self) -> u64 {
    self
      .runtime_state
      .history
      .head_record()
      .execution_parent()
      .timestamp
  }

  pub(crate) fn has_checkpoint(&self, checkpoint_id: CheckpointId) -> bool {
    self.checkpoint(checkpoint_id).is_some()
  }

  fn checkpoint(&self, checkpoint_id: CheckpointId) -> Option<&Checkpoint> {
    if checkpoint_id.runtime_instance_id != self.runtime_instance_id {
      return None;
    }

    self.checkpoints.get(&checkpoint_id.sequence)
  }

  pub(crate) fn impersonate_account(&mut self, address: AddressWithSpace) -> bool {
    self.impersonation.authorize(address)
  }

  pub(crate) fn stop_impersonating_account(&mut self, address: AddressWithSpace) -> bool {
    self.impersonation.revoke(address)
  }

  pub(crate) fn set_auto_impersonation(&mut self, enabled: bool) {
    self.impersonation.set_auto_impersonation(enabled);
  }

  pub(crate) fn is_impersonated(&self, address: AddressWithSpace) -> bool {
    self.impersonation.is_authorized(address)
  }

  /// Opens the current effective version through Conflux's `State` interface
  /// for reading.
  fn open_effective_state_for_reading(&self) -> StateResult<State<'static>> {
    open_state_version(self.runtime_state.effective_state.state())
  }

  fn execute_and_commit_prepared_block(
    &mut self,
    prepared: PreparedBlock,
  ) -> Result<RuntimeCommitOutcome, RuntimeBlockProductionError> {
    let (runtime_block, next_environment, transactions_to_drop, deferred_commitment) =
      prepared.into_parts();
    let parent = Arc::clone(self.runtime_state.history.execution_head());
    let parent_block = parent.record().execution_parent();
    let start_block_number = parent.record().next_epoch_start_block_number();
    let execution_state = Arc::clone(self.runtime_state.effective_state.state());
    let deferred_state_validity = DeferredStateValidity::from_header(
      runtime_block.header(),
      parent.record().deferred_state_validity(),
      &deferred_commitment,
    );
    let pending_reward = PendingRewardSettlement::prepare(
      &self.runtime_state.history,
      &self.runtime_state.graph,
      runtime_block.header().height(),
      self.chain_spec.machine().params().anticone_penalty_ratio,
    )?;

    let (executed, account_nonces) = execute_ordered_epoch(
      EpochExecutionContext {
        machine: self.chain_spec.machine().as_ref(),
        parent_block: &parent_block,
        parent_state: parent.state(),
        execution_state: &execution_state,
        parent_pos_context: parent.pos_context(),
        start_block_number,
      },
      vec![runtime_block],
      deferred_state_validity,
      pending_reward,
    )?;

    let mut transaction_hashes_to_remove = transactions_to_drop
      .iter()
      .map(|transaction| transaction.hash())
      .collect::<Vec<_>>();

    for result in executed.transactions() {
      let transaction = result.transaction();
      match result.disposition() {
        TransactionExecutionDisposition::Executed
        | TransactionExecutionDisposition::SkippedDrop => {
          transaction_hashes_to_remove.push(transaction.hash());
        }
        TransactionExecutionDisposition::SkippedRepack => {}
      }
    }

    let pool_reconciliation = self
      .runtime_state
      .transaction_pool
      .prepare_nonce_reconciliation(
        transaction_hashes_to_remove,
        account_nonces
          .iter()
          .map(|update| ((update.address.address, update.address.space), update.nonce)),
      );

    let graph_block = executed.pivot_block().clone();
    let applied_state_controls = self.runtime_state.state_overlay.clone();
    let pre_execution_state =
      (!applied_state_controls.is_empty()).then(|| Arc::clone(&execution_state));
    let next_head = Arc::new(EpochExecutionView::from_executed_epoch(
      self.chain_spec.machine(),
      executed,
      Vec::new(),
      applied_state_controls,
      pre_execution_state,
    ));
    let before_append = ChainChange::before_append(&self.runtime_state);

    let block_is_new = self
      .runtime_state
      .graph
      .insert(graph_block)
      .expect("a locally produced block has known predecessors and a stable PoS reference");
    self
      .runtime_state
      .history
      .append_executed_epoch(Arc::clone(&next_head));
    self.runtime_state.epoch_positions = derive_epoch_positions(
      self.reset_state.origin_record(),
      Some(self.runtime_state.epoch_positions),
      self.runtime_state.history.latest_state_height(),
      self.confirmation_depths,
    );
    self
      .runtime_state
      .transaction_pool
      .apply_reconciliation(pool_reconciliation);

    self.runtime_state.production_environment = next_environment;

    self.runtime_state.state_overlay = StateOverlay::empty();
    self.runtime_state.effective_state = EffectiveState::from_committed(next_head.state());
    self
      .runtime_state
      .retain_state_history(self.state_history_limit, self.confirmation_depths);

    Ok(RuntimeCommitOutcome {
      change: before_append.finish(&self.runtime_state, block_is_new),
      transaction_pool_updates: TransactionPoolUpdates {
        transactions_dropped_during_preparation: transactions_to_drop,
      },
    })
  }
}

#[cfg(test)]
mod tests {
  use cfx_types::{Address, AddressSpaceUtil, U256};
  use cfxkey::{KeyPair, Secret};
  use primitives::Action;
  use xcfx_execution::{
    chain_spec::{ChainIds, ChainSpec},
    transaction_request::{RequestSpace, TransactionRequest},
  };

  use super::*;
  use crate::{
    production_environment::BlockTimestamp,
    state_overlay::{StateControl, StateControlBatch},
  };

  fn test_runtime() -> (NodeRuntime, Address, Address) {
    let secret = Secret::from_slice(&[0x11; 32]).expect("valid secret");
    let key = KeyPair::from_secret(secret).expect("valid key pair");
    let sender = key.evm_address();
    let recipient = Address::from_low_u64_be(0xBEEF);

    let mut signing_keys = SigningKeys::default();
    signing_keys.add(key).expect("register test key");

    let initial_balance = U256::from(10_000_000_000_000_000_000u128);
    let allocations = BTreeMap::from([(sender.with_evm_space(), initial_balance)]);
    let chain_spec = Arc::new(ChainSpec::new(ChainIds::default()));
    let params = chain_spec.machine().params();
    let header = GenesisHeaderInput {
      timestamp: 1_700_000_000,
      author: Address::zero(),
      difficulty: U256::zero(),
      custom: params.custom_prefix(0).expect("genesis custom prefix"),
      base_price: Some(params.init_base_price()),
    };
    let config = RuntimeConfig {
      chain_spec,
      signing_keys,
      production_defaults: ProductionDefaults::default(),
      transaction_pool_policy: TransactionPoolPolicy::new(1024),
      max_state_controls: 64,
      state_history_limit: None,
      confirmed_depth: 10,
      finalized_depth: 20,
    };
    let runtime =
      NodeRuntime::from_genesis(config, allocations, header, GenesisPosDefinition::default())
        .expect("genesis runtime");
    (runtime, sender, recipient)
  }

  fn espace_transfer(from: Address, to: Address, value: U256) -> TransactionRequest {
    TransactionRequest {
      from: Some(from),
      nonce: None,
      gas: Some(U256::from(21_000u64)),
      action: Action::Call(to),
      value,
      data: Vec::new(),
      chain_id: None,
      gas_price: None,
      max_fee_per_gas: None,
      max_priority_fee_per_gas: None,
      access_list: None,
      space: RequestSpace::Ethereum {
        authorization_list: None,
      },
    }
  }

  #[test]
  fn submit_and_auto_mine_executes_espace_transfer() {
    let (mut runtime, sender, recipient) = test_runtime();
    let amount = U256::from(1_000_000u64);

    runtime
      .submit_transaction_request(espace_transfer(sender, recipient, amount))
      .expect("admit transfer");
    assert_eq!(runtime.chain_info().pool_transactions(), 1);

    let mut mined = 0usize;
    for step in runtime.auto_mine() {
      step.expect("auto-mine block");
      mined += 1;
    }

    assert!(mined > 0);
    assert_eq!(runtime.chain_info().pool_transactions(), 0);
    assert_eq!(
      runtime
        .espace_balance_at(recipient, StateSelector::Epoch(EpochSelector::LatestState))
        .expect("recipient balance"),
      amount,
    );
    assert_eq!(
      runtime
        .espace_nonce_at(sender, StateSelector::Epoch(EpochSelector::LatestState))
        .expect("sender nonce"),
      U256::from(1u64),
    );
  }

  #[test]
  fn espace_traces_use_the_executed_occurrence_of_a_repeated_transaction() {
    use crate::query::GethTracer;
    use cfx_types::Space;

    let (mut runtime, sender, recipient) = test_runtime();
    for _ in 0..4 {
      runtime
        .produce_and_commit_block(BlockTimestamp::Default)
        .expect("advance to the parent of the first eSpace epoch");
    }
    let parent = runtime.chain_info().best_hash();
    let transfers = [0u64, 1, 2].map(|nonce| {
      let mut request = espace_transfer(sender, recipient, U256::one());
      request.nonce = Some(nonce.into());
      runtime
        .sign_transaction_request(request)
        .expect("sign transfer")
    });
    let hashes = transfers.each_ref().map(keccak_hash::keccak);
    let mut register = |nonces: &[usize], referees| {
      let request = BranchBlockRequest {
        parent,
        referees,
        transactions: nonces
          .iter()
          .map(|&nonce| BlockTransactionInput::Raw(transfers[nonce].clone()))
          .collect(),
        timestamp: None,
      };
      let registration = runtime
        .create_branch_block(request, Space::Ethereum)
        .expect("register block");
      match registration {
        BlockRegistration::Added(block) => block.hash(),
        BlockRegistration::Existing(hash) => hash,
      }
    };
    let side = register(&[0, 2], vec![]);
    let pivot = register(&[1, 2, 0], vec![side]);
    runtime.switch_pivot(pivot).expect("execute both blocks");
    for step in runtime.auto_mine() {
      step.expect("advance until the epoch is visible");
    }

    for index in [0, 2] {
      let traces = runtime
        .espace_trace_transaction(hashes[index])
        .expect("trace transfer")
        .expect("nonce 0 executes in the side block and nonce 2 in the pivot");
      assert_eq!(traces.len(), 1);
      assert_eq!(traces[0].transaction_hash, hashes[index]);
      assert_eq!(traces[0].transaction_position, index);
    }

    let side_selector = EspaceBlockSelector::Hash(side);
    let block = runtime
      .espace_debug_trace_block(side_selector, GethTracer::Noop)
      .expect("a side block identifies the entire epoch for Geth tracing");
    let traced_hashes: Vec<_> = block.iter().map(|entry| entry.tx_hash).collect();
    assert_eq!(traced_hashes, hashes);
    assert!(
      runtime
        .espace_trace_block(side_selector)
        .expect("Parity block lookup")
        .is_none()
    );
  }

  #[test]
  fn checkpoint_revert_restores_chain_overlay_and_pool() {
    let (mut runtime, sender, recipient) = test_runtime();
    let checkpoint = runtime.create_checkpoint();
    let initial_height = runtime.chain_info().epoch_height();

    let batch = StateControlBatch::new(vec![StateControl::SetBalance {
      address: recipient.with_evm_space(),
      balance: U256::from(42u64),
    }])
    .expect("valid state control");
    runtime
      .apply_state_control_batch(&batch)
      .expect("apply overlay");
    runtime
      .produce_and_commit_block(BlockTimestamp::Exact(1_700_000_010))
      .expect("mine block");
    runtime
      .submit_transaction_request(espace_transfer(sender, recipient, U256::from(1u64)))
      .expect("admit pending tx");
    assert_eq!(runtime.chain_info().epoch_height(), initial_height + 1);
    assert_eq!(runtime.chain_info().pool_transactions(), 1);

    assert!(runtime.revert_to_checkpoint(checkpoint).is_some());
    assert_eq!(runtime.chain_info().epoch_height(), initial_height);
    assert_eq!(runtime.chain_info().pool_transactions(), 0);
    assert_eq!(
      runtime
        .espace_balance_at(recipient, StateSelector::Epoch(EpochSelector::LatestState))
        .expect("balance after revert"),
      U256::zero(),
    );
    // Consumed checkpoints cannot be reverted a second time.
    assert!(runtime.revert_to_checkpoint(checkpoint).is_none());
  }

  #[test]
  fn rollback_rewinds_history_and_rejects_invalid_depth() {
    let (mut runtime, sender, recipient) = test_runtime();
    let amount = U256::from(500u64);

    runtime
      .submit_transaction_request(espace_transfer(sender, recipient, amount))
      .expect("admit transfer");
    for step in runtime.auto_mine() {
      step.expect("auto-mine");
    }
    let height_after_transfer = runtime.chain_info().epoch_height();
    assert_eq!(
      runtime
        .espace_balance_at(recipient, StateSelector::Epoch(EpochSelector::LatestState))
        .expect("balance before rollback"),
      amount,
    );

    runtime
      .rollback(height_after_transfer)
      .expect("rollback to genesis");
    assert_eq!(runtime.chain_info().epoch_height(), 0);
    assert_eq!(
      runtime
        .espace_balance_at(recipient, StateSelector::Epoch(EpochSelector::LatestState))
        .expect("balance after rollback"),
      U256::zero(),
    );
    assert!(matches!(
      runtime.rollback(1),
      Err(ReorgError::InvalidDepth {
        depth: 1,
        available: 0
      })
    ));
  }

  #[test]
  fn epoch_cursors_retract_only_their_own_reports_across_resets() {
    use crate::logs::EpochCursor;

    let (mut runtime, ..) = test_runtime();
    for step in 1..=10 {
      runtime
        .produce_and_commit_block(BlockTimestamp::Exact(1_700_000_000 + step))
        .expect("mine block");
    }
    let epochs = runtime.runtime_state.history.epochs();
    let retained = &epochs[..=5];
    let reset = ChainChange::reset_between(epochs, retained);
    let unchanged = ChainChange::reset_between(retained, retained);
    let next_reset = ChainChange::reset_between(retained, &epochs[..=4]);
    let mut unpolled = EpochCursor::new(1);
    for change in [&reset, &unchanged] {
      assert!(unpolled.retract(change).is_empty());
      assert_eq!(unpolled.next_epoch(), Some(2));
    }

    let retract = |cursor: &mut EpochCursor, change: &ChainChange| {
      cursor
        .retract(change)
        .iter()
        .map(|epoch| epoch.epoch_height())
        .collect::<Vec<_>>()
    };
    for (installed_at, first, second) in [
      (4, vec![10, 9, 8, 7, 6], vec![5]),
      (9, vec![10], vec![]),
      (10, vec![], vec![]),
    ] {
      let mut cursor = EpochCursor::new(installed_at);
      for height in installed_at + 1..=10 {
        assert!(cursor.report(height));
      }
      assert_eq!(retract(&mut cursor, &reset), first);
      assert_eq!(cursor.next_epoch(), Some(6));
      assert!(cursor.retract(&unchanged).is_empty());
      assert_eq!(retract(&mut cursor, &next_reset), second);
      assert_eq!(cursor.next_epoch(), Some(5));
    }
  }

  #[test]
  fn epoch_cursor_retracts_on_rollback_and_resets_across_baselines() {
    use crate::logs::EpochCursor;

    let (mut runtime, ..) = test_runtime();
    for step in 1..=5u64 {
      runtime
        .produce_and_commit_block(BlockTimestamp::Exact(1_700_000_000 + step))
        .expect("mine block");
    }
    let epochs = runtime.runtime_state.history.epochs().to_vec();

    // 1. Ordinary rollback retracts only reported epochs and preserves earlier history.
    let mut reported = EpochCursor::new(0);
    assert!(reported.report(1));
    assert!(reported.report(2));
    assert!(reported.report(3));
    assert!(!reported.report(3));

    let rollback = runtime.rollback(3).expect("rollback to epoch 2");
    let retracted: Vec<_> = reported
      .retract(&rollback)
      .into_iter()
      .map(|view| view.epoch_height())
      .collect();
    assert_eq!(retracted, vec![3]);
    assert_eq!(reported.next_epoch(), Some(3));

    // 2. Resetting onto a higher baseline retracts previously reported epochs,
    // jumps last_epoch to the new baseline (even when last_epoch < removed[0]),
    // and clears first_reported so a subsequent reset does not misreport history.
    let higher_reset = ChainChange::reset_between(&epochs[0..=2], &epochs[5..=5]);
    let retracted: Vec<_> = reported
      .retract(&higher_reset)
      .into_iter()
      .map(|view| view.epoch_height())
      .collect();
    assert_eq!(retracted, vec![2, 1]);
    assert_eq!(reported.next_epoch(), Some(6));
    assert!(reported.retract(&higher_reset).is_empty());

    // 3. A newly installed log cursor starts at latest_state - 1 (< removed[0]);
    // resetting onto a lower baseline must still align it to the new baseline.
    let lower_reset = ChainChange::reset_between(&epochs[3..=5], &epochs[0..=0]);
    let mut installed_before_head = EpochCursor::new(2);
    assert!(installed_before_head.retract(&lower_reset).is_empty());
    assert_eq!(installed_before_head.next_epoch(), Some(1));
  }
}
