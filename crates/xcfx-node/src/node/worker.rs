//! Owns the Runtime and executes complete messages without interleaving.

mod core;
mod dev;
mod reorg;
pub use dev::StateControlError;
pub use reorg::ReorgExecutionError;

use std::{
  panic::{AssertUnwindSafe, catch_unwind},
  path::PathBuf,
  sync::Arc,
  time::Duration,
};

use alloy_dyn_abi::TypedData;
use alloy_rpc_types_trace::geth::GethTrace;
use cfx_addr::Network;
use cfx_parity_trace_types::LocalizedTrace as CoreLocalizedTrace;
use cfx_rpc_eth_types::trace::LocalizedTrace as EspaceLocalizedTrace;
use cfx_types::{Address, AddressWithSpace, H128, H256, Space, U256};
use primitives::log_entry::LocalizedLogEntry;
use tokio::{
  runtime::Handle,
  sync::{OwnedMutexGuard, mpsc, oneshot, watch},
  task::JoinHandle,
};

use crate::{
  StateDumpError,
  config::{MiningMode, NodeConfig},
  logs::{FilterChanges, LogFilterInput, LogQueryError, PendingTransactionFilter},
  production_environment::{BlockTimestamp, ProductionTimeError},
  runtime::{
    AccountPoolTransactions, ChainChange, CheckpointId, CoreBlockTrace, CoreEpochQueryError,
    CoreEpochTrace, EpochSelector, EspaceBlock, EspaceBlockReceipts, EspaceBlockSelector,
    EspaceReceipt, EspaceTransaction, FeeQueryError, GethBlockTraceEntry, GethTracer, NodeRuntime,
    PoolContent, PoolQueryScope, PoolTransactionCounts, RuntimeCommitOutcome,
    RuntimeSimulationError, RuntimeTraceError, RuntimeTransactionError, StateQueryError,
    StateSelector,
  },
  signing::MessageSigningError,
  state::StateResult,
};
use xcfx_execution::{
  runtime_transaction::RuntimeTransaction,
  simulation::{AccessListResult, SimulationOverrides, TransactionEstimate},
  trace::parity::EspaceTraceCallResults,
  transaction_request::TransactionRequest,
};
use xcfx_fork::{
  base::cip37_network,
  fee_history::{FeeHistory, RewardPercentiles},
  service::ForkReadError,
};

use super::{
  Node, NodeError, NodeEvent, NodeInfo, NodeMetadata, NodeStartError, Observation,
  ObservationRequest, ResetError, ResetForkRequest,
  filter::Filters,
  lifecycle::{Lifecycle, NodeStatus},
  mining::{
    InvalidMiningInterval, MineRequest, MiningCause, MiningError, MiningOutcome, MiningScheduler,
    Tick, TimerSchedule,
  },
  request::{CallId, Cancellation, Message, MessageId, RequestError, Work},
};

pub(super) struct WorkerChannels {
  pub(super) requests: mpsc::Receiver<Work>,
  pub(super) events: mpsc::UnboundedSender<NodeEvent>,
  pub(super) schedule: watch::Sender<Option<TimerSchedule>>,
  pub(super) started: oneshot::Sender<Result<(), NodeStartError>>,
}

pub(super) fn run(
  io: Handle,
  config: NodeConfig,
  channels: WorkerChannels,
  lifecycle: Arc<Lifecycle>,
  state_writer: Arc<super::service::StateWriter>,
) -> Result<(), NodeError> {
  let WorkerChannels {
    mut requests,
    events,
    schedule,
    started,
  } = channels;
  let mode = config.mining;
  let filter_idle_timeout = config.filter_idle_timeout;
  let startup = catch_unwind(AssertUnwindSafe(|| {
    Node::start(io.clone(), config, &events)
  }));
  let mut node = match startup {
    Ok(Ok(node)) => node,
    Ok(Err(error)) => {
      lifecycle.stop();
      let _ = started.send(Err(error));
      return Ok(());
    }
    Err(_) => {
      lifecycle.fail(NodeError::ExecutionPanicked);
      let _ = started.send(Err(NodeError::ExecutionPanicked.into()));
      return Err(NodeError::ExecutionPanicked);
    }
  };
  // Keep the node and queued replies outside the unwind boundary. A failed
  // command loop must not discard the resources needed for orderly shutdown.
  let mut did_start = false;
  let result = catch_unwind(AssertUnwindSafe(|| {
    // Retain the original sender until stop is recorded. Dropping a panicked
    // worker must not make the timer report an unrelated scheduler failure.
    let scheduler = match MiningScheduler::new(mode, schedule.clone()) {
      Ok(scheduler) => scheduler,
      Err(error) => {
        lifecycle.stop();
        let _ = started.send(Err(error.into()));
        return;
      }
    };
    let mut worker = Worker {
      node: &mut node,
      scheduler,
      requests: &mut requests,
      events: &events,
      lifecycle: &lifecycle,
      io: &io,
      filters: Filters::new(filter_idle_timeout),
    };
    if worker.lifecycle.mark_ready() {
      did_start = true;
      let _ = worker.events.send(NodeEvent::Ready {
        network: cip37_network(worker.node.runtime().network_id()),
      });
      worker.scheduler.publish_schedule();
      let _ = started.send(Ok(()));
      worker.run();
    } else {
      let _ = started.send(Err(worker.lifecycle.unavailable().into()));
    }
  }));
  if result.is_err() {
    lifecycle.fail(NodeError::ExecutionPanicked);
  }
  lifecycle.stop();
  if catch_unwind(AssertUnwindSafe(|| {
    reject_queued(&mut requests, &lifecycle)
  }))
  .is_err()
  {
    lifecycle.fail(NodeError::ExecutionPanicked);
  }
  let save = catch_unwind(AssertUnwindSafe(|| {
    if !did_start || lifecycle.status() != NodeStatus::Stopping {
      return Ok(());
    }
    let Some(path) = state_writer.path.clone() else {
      return Ok(());
    };
    io.block_on(async {
      let guard = Arc::clone(&state_writer.gate).lock_owned().await;
      node
        .spawn_state_save(path, guard, state_writer.preserve_historical_states)
        .await
        .map_err(StateDumpError::WriterStopped)?
    })
    .map(|_| ())
    .map_err(|error| NodeError::StateSave(Arc::new(error)))
  }))
  .unwrap_or(Err(NodeError::CleanupPanicked));
  let cleanup =
    catch_unwind(AssertUnwindSafe(|| node.close())).unwrap_or(Err(NodeError::CleanupPanicked));
  let result = save.and(cleanup);
  if let Err(error) = &result {
    lifecycle.fail(error.clone());
  }
  result
}

fn reject_queued(requests: &mut mpsc::Receiver<Work>, lifecycle: &Lifecycle) {
  requests.close();
  // Stop and admission share a lock, so no outstanding permit may publish
  // after stop. Do not await those permits: a suspended producer may retain one.
  while let Ok(work) = requests.try_recv() {
    if let Work::Message(message) = work {
      message.reject(lifecycle.unavailable().into());
    }
  }
}

pub(super) struct Worker<'a> {
  node: &'a mut Node,
  scheduler: MiningScheduler,
  requests: &'a mut mpsc::Receiver<Work>,
  events: &'a mpsc::UnboundedSender<NodeEvent>,
  lifecycle: &'a Lifecycle,
  io: &'a Handle,
  filters: Filters,
}

impl Worker<'_> {
  fn run(&mut self) {
    loop {
      let work = self.io.block_on(async {
        loop {
          let expiry = self.filters.next_expiration();
          tokio::select! {
            biased;
            _ = self.lifecycle.stopped() => break None,
            _ = async {
              match expiry {
                Some(expiry) => tokio::time::sleep_until(expiry.into()).await,
                None => std::future::pending::<()>().await,
              }
            } => self.filters.evict(),
            work = self.requests.recv() => break work,
          }
        }
      });
      // All synchronous Runtime calls run after leaving the async context.
      match work {
        Some(Work::Message(message)) => message.execute(self),
        Some(Work::Tick(tick)) => self.execute_tick(tick),
        None => return,
      }
    }
  }

  pub(super) fn execute_message<T>(&mut self, message: Message<T>) {
    let Message {
      id,
      calls,
      cancellation,
      reply,
    } = message;
    let count = calls.len();
    // Completed values and the only reply sender survive an unexpected unwind
    // of the batch loop or automatic mining, independently of each task's boundary.
    let mut results = Vec::with_capacity(count);
    let mut auto_mine = false;
    let execution = catch_unwind(AssertUnwindSafe(|| {
      for call in calls {
        let call_id = CallId {
          message: id,
          index: call.index,
        };
        let result = self.execute_call(&cancellation, &call.cancellation, |worker| {
          let mut node_call = NodeCall {
            worker,
            id: call_id,
            message_cancel: &cancellation,
            call_cancel: &call.cancellation,
            auto_mine: &mut auto_mine,
          };
          (call.task)(&mut node_call)
        });
        results.push(result);
      }
    }));
    if execution.is_err() {
      self.lifecycle.fail(NodeError::ExecutionPanicked);
      results.resize_with(count, || Err(NodeError::ExecutionPanicked.into()));
    }
    if auto_mine && self.scheduler.mode() == MiningMode::Auto {
      let mining = catch_unwind(AssertUnwindSafe(|| self.auto_mine(id, &cancellation)));
      if mining.is_err() {
        self.lifecycle.fail(NodeError::ExecutionPanicked);
        self.mining_failed(
          MiningCause::Automatic(id),
          RequestError::Node(NodeError::ExecutionPanicked).into(),
        );
      }
    }
    let _ = reply.send(Ok(results));
  }

  /// The batch retains response ownership while the task consumes its node access.
  fn execute_call<T>(
    &mut self,
    message_cancel: &Cancellation,
    call_cancel: &Cancellation,
    operation: impl FnOnce(&mut Self) -> T,
  ) -> Result<T, RequestError> {
    self.lifecycle.begin(&[message_cancel, call_cancel])?;
    self.check_health()?;
    let result = catch_unwind(AssertUnwindSafe(|| operation(self)));
    match result {
      Ok(result) => {
        // Preserve completed command results even if an independent IO task
        // failed during the operation. Subsequent operations see that failure.
        if self.lifecycle.status() != NodeStatus::Failed {
          let _ = self.check_health();
        }
        Ok(result)
      }
      Err(_) => {
        self.lifecycle.fail(NodeError::ExecutionPanicked);
        Err(RequestError::Node(NodeError::ExecutionPanicked))
      }
    }
  }

  fn check_health(&self) -> Result<(), RequestError> {
    self.node.check_read_service().map_err(|error| {
      self.lifecycle.fail(error.clone());
      error.into()
    })
  }

  fn mine(
    &mut self,
    request: MineRequest,
    id: CallId,
    message_cancel: &Cancellation,
    call_cancel: &Cancellation,
  ) -> MiningOutcome {
    let mut hashes = Vec::new();
    for index in 0..request.blocks {
      if let Err(error) = self.lifecycle.begin(&[message_cancel, call_cancel]) {
        return MiningOutcome::Interrupted {
          hashes,
          reason: error.into(),
        };
      }
      match self.mine_block(request.timing.for_block(index)) {
        Ok(outcome) => {
          hashes.push(outcome.change.history().new_head().epoch_id());
          self.committed(MiningCause::Manual(id), outcome);
        }
        Err(reason) => return MiningOutcome::Interrupted { hashes, reason },
      }
    }
    MiningOutcome::Complete
  }

  fn mine_block(&mut self, timestamp: BlockTimestamp) -> Result<RuntimeCommitOutcome, MiningError> {
    self.check_health()?;
    let result = catch_unwind(AssertUnwindSafe(|| {
      self
        .node
        .runtime_mut()
        .produce_and_commit_block(timestamp)
        .map_err(MiningError::from)
    }));
    match result {
      Ok(result) => {
        if self.lifecycle.status() != NodeStatus::Failed {
          let _ = self.check_health();
        }
        result
      }
      Err(_) => {
        self.lifecycle.fail(NodeError::ExecutionPanicked);
        Err(RequestError::Node(NodeError::ExecutionPanicked).into())
      }
    }
  }

  fn auto_mine(&mut self, id: MessageId, cancellation: &Cancellation) {
    if self.lifecycle.begin(&[cancellation]).is_err() {
      return;
    }
    let cause = MiningCause::Automatic(id);
    if let Err(error) = self.check_health() {
      self.mining_failed(cause, error.into());
      return;
    }
    let Node {
      runtime, read_task, ..
    } = &mut *self.node;
    // Borrow the read-service health separately, keeping the iterator's exclusive
    // Runtime borrow for the entire run. No other command may extend its work set.
    let mut mining = runtime.auto_mine();
    loop {
      if self.lifecycle.begin(&[cancellation]).is_err() {
        break;
      }
      if read_task.as_ref().is_some_and(|task| task.is_finished()) {
        let error = NodeError::ForkServiceStopped(None);
        self.lifecycle.fail(error.clone());
        let _ = self.events.send(NodeEvent::MiningFailed {
          cause,
          error: Arc::new(RequestError::Node(error).into()),
        });
        break;
      }
      match catch_unwind(AssertUnwindSafe(|| mining.next())) {
        Ok(Some(Ok(outcome))) => {
          self.filters.chain_changed(&outcome.change);
          let _ = self.events.send(NodeEvent::Committed {
            cause,
            outcome: Arc::new(outcome),
          });
        }
        Ok(Some(Err(error))) => {
          let _ = self.events.send(NodeEvent::MiningFailed {
            cause,
            error: Arc::new(error.into()),
          });
          break;
        }
        Ok(None) => break,
        Err(_) => {
          self.lifecycle.fail(NodeError::ExecutionPanicked);
          let error = RequestError::Node(NodeError::ExecutionPanicked).into();
          let _ = self.events.send(NodeEvent::MiningFailed {
            cause,
            error: Arc::new(error),
          });
          break;
        }
      }
    }
    if self.lifecycle.status() != NodeStatus::Failed {
      let _ = self.check_health();
    }
  }

  fn execute_tick(&mut self, tick: Tick) {
    if !self.scheduler.accepts(&tick) || self.lifecycle.begin(&[]).is_err() {
      return;
    }
    let cause = MiningCause::Interval;
    match self.mine_block(BlockTimestamp::Default) {
      Ok(outcome) => self.committed(cause, outcome),
      Err(error) => self.mining_failed(cause, error),
    }
    if self.lifecycle.status() == NodeStatus::Ready
      && let Err(error) = self.scheduler.rearm()
    {
      self.mining_failed(cause, error.into());
    }
  }

  fn committed(&mut self, cause: MiningCause, outcome: RuntimeCommitOutcome) {
    self.filters.chain_changed(&outcome.change);
    let _ = self.events.send(NodeEvent::Committed {
      cause,
      outcome: Arc::new(outcome),
    });
  }

  fn transaction_inserted(&mut self, call: CallId, transaction: RuntimeTransaction) {
    self.filters.transaction_inserted(&transaction);
    let _ = self
      .events
      .send(NodeEvent::TransactionInserted { call, transaction });
  }

  fn history_changed(
    &mut self,
    call: CallId,
    change: ChainChange,
    inserted: Vec<RuntimeTransaction>,
  ) -> Arc<ChainChange> {
    self.filters.chain_changed(&change);
    let change = Arc::new(change);
    let _ = self.events.send(NodeEvent::HistoryChanged {
      call,
      network: cip37_network(self.node.runtime().network_id()),
      change: Arc::clone(&change),
    });
    for transaction in inserted {
      self.transaction_inserted(call, transaction);
    }
    change
  }

  fn mining_failed(&self, cause: MiningCause, error: MiningError) {
    let _ = self.events.send(NodeEvent::MiningFailed {
      cause,
      error: Arc::new(error),
    });
  }
}

/// Scoped access to the node execution thread after cancellation and health
/// checks have passed. Read methods take `&self`, mutating methods take
/// `&mut self`, and no `Runtime` borrow escapes the closure.
pub struct NodeCall<'call, 'worker> {
  worker: &'call mut Worker<'worker>,
  id: CallId,
  message_cancel: &'call Cancellation,
  call_cancel: &'call Cancellation,
  auto_mine: &'call mut bool,
}

impl NodeCall<'_, '_> {
  fn runtime(&self) -> &NodeRuntime {
    self.worker.node.runtime()
  }

  fn runtime_mut(&mut self) -> &mut NodeRuntime {
    self.worker.node.runtime_mut()
  }

  pub(super) fn spawn_state_save(
    &mut self,
    path: PathBuf,
    guard: OwnedMutexGuard<()>,
    preserve: bool,
  ) -> JoinHandle<Result<PathBuf, StateDumpError>> {
    self.worker.node.spawn_state_save(path, guard, preserve)
  }

  /// Active Conflux network ID of this node at the current operation boundary.
  pub fn network_id(&self) -> u64 {
    self.runtime().network_id()
  }

  /// Active CIP-37 address network of this node at the current operation boundary.
  pub fn network(&self) -> Network {
    cip37_network(self.network_id())
  }

  pub fn info(&self) -> NodeInfo {
    self.worker.node.info(self.worker.scheduler.mode())
  }

  pub fn metadata(&self) -> NodeMetadata {
    self.worker.node.metadata()
  }

  pub fn accounts(&self, space: Space) -> Vec<Address> {
    self.runtime().accounts(space).collect()
  }

  pub fn sign_message(
    &self,
    address: AddressWithSpace,
    message: &[u8],
  ) -> Result<cfxkey::Signature, MessageSigningError> {
    self.runtime().sign_message(address, message)
  }

  pub fn sign_typed_data(
    &self,
    address: Address,
    data: &TypedData,
  ) -> Result<cfxkey::Signature, MessageSigningError> {
    self.runtime().sign_typed_data(address, data)
  }

  /// Orders one connection observation change against this thread's facts.
  /// The IO consumer applies it before processing any subsequent fact.
  pub fn observation_boundary(&self, request: ObservationRequest) {
    let runtime = self.runtime();
    let result = match request {
      ObservationRequest::Chain => Ok(Observation::Chain {
        network: cip37_network(runtime.network_id()),
        mined_epoch: runtime.epoch_height(EpochSelector::LatestMined),
        visible_epoch: runtime.epoch_height(EpochSelector::LatestState),
      }),
      ObservationRequest::Logs(input) => {
        runtime
          .prepare_log_filter(input)
          .map(|filter| Observation::Logs {
            network: cip37_network(runtime.network_id()),
            filter: (*filter).clone(),
            visible_epoch: runtime.epoch_height(EpochSelector::LatestState),
          })
      }
    };
    let _ = self.worker.events.send(NodeEvent::Observation {
      call: self.id,
      result,
    });
  }

  pub fn logs(&self, input: LogFilterInput) -> Result<Vec<LocalizedLogEntry>, LogQueryError> {
    self.runtime().query_logs(input)
  }

  pub fn new_log_filter(&mut self, input: LogFilterInput) -> Result<H128, LogQueryError> {
    self
      .worker
      .filters
      .new_logs(self.worker.node.runtime(), input)
  }

  pub fn new_block_filter(&mut self, space: Space) -> H128 {
    self
      .worker
      .filters
      .new_blocks(self.worker.node.runtime(), space)
  }

  pub fn new_pending_transaction_filter(&mut self, kind: PendingTransactionFilter) -> H128 {
    self.worker.filters.new_pending(kind)
  }

  pub fn filter_changes(&mut self, space: Space, id: H128) -> Result<FilterChanges, LogQueryError> {
    self
      .worker
      .filters
      .changes(self.worker.node.runtime(), space, id)
  }

  pub fn filter_logs(
    &mut self,
    space: Space,
    id: H128,
  ) -> Result<Vec<LocalizedLogEntry>, LogQueryError> {
    self
      .worker
      .filters
      .logs(self.worker.node.runtime(), space, id)
  }

  pub fn uninstall_filter(&mut self, space: Space, id: H128) -> bool {
    self.worker.filters.uninstall(space, id)
  }

  pub fn create_checkpoint(&mut self) -> CheckpointId {
    self.runtime_mut().create_checkpoint()
  }

  pub fn revert_to_checkpoint_sequence(&mut self, sequence: u64) -> bool {
    let id = self.runtime().checkpoint_id(sequence);
    self.revert_to_checkpoint(id)
  }

  pub fn revert_to_checkpoint(&mut self, id: CheckpointId) -> bool {
    if !self.runtime().has_checkpoint(id) {
      return false;
    }
    let old = self
      .runtime()
      .pool_transactions()
      .map(|tx| tx.hash())
      .collect::<std::collections::HashSet<_>>();
    let change = self
      .runtime_mut()
      .revert_to_checkpoint(id)
      .expect("verified checkpoint remains available on the execution thread");
    let inserted = self
      .runtime()
      .pool_transactions()
      .filter(|tx| !old.contains(&tx.hash()))
      .cloned()
      .collect();
    self.worker.history_changed(self.id, change, inserted);
    true
  }

  pub fn reset(&mut self) {
    let change = self.worker.node.reset();
    self.worker.history_changed(self.id, change, Vec::new());
  }

  pub fn reset_to_fork(&mut self, request: ResetForkRequest) -> Result<(), ResetError> {
    let change = self.worker.node.reset_to_fork(request)?;
    self.worker.history_changed(self.id, change, Vec::new());
    Ok(())
  }

  pub fn increase_time(&mut self, increment: u64) -> Result<i64, ProductionTimeError> {
    self.runtime_mut().increase_time(increment)
  }

  pub fn set_next_block_timestamp(&mut self, timestamp: u64) -> Result<(), ProductionTimeError> {
    self.runtime_mut().set_next_block_timestamp(timestamp)
  }

  pub fn set_block_timestamp_interval(&mut self, interval: u64) {
    self.runtime_mut().set_block_timestamp_interval(interval);
  }

  pub fn remove_block_timestamp_interval(&mut self) -> bool {
    self.runtime_mut().remove_block_timestamp_interval()
  }

  pub fn espace_chain_id(&self) -> u32 {
    self.runtime().espace_chain_id()
  }

  pub fn espace_gas_price(&self) -> U256 {
    self.runtime().espace_gas_price()
  }

  pub fn espace_fee_history(
    &self,
    block_count: u64,
    newest_block: EspaceBlockSelector,
    reward_percentiles: RewardPercentiles,
  ) -> Result<FeeHistory, FeeQueryError> {
    self
      .runtime()
      .espace_fee_history(block_count, newest_block, &reward_percentiles)
  }

  pub fn espace_max_priority_fee_per_gas(&self) -> Result<U256, FeeQueryError> {
    self.runtime().espace_max_priority_fee_per_gas()
  }

  pub fn best_block_hash(&self) -> H256 {
    self.runtime().best_block_hash()
  }

  pub fn epoch_height(&self, epoch: EpochSelector) -> u64 {
    self.runtime().epoch_height(epoch)
  }

  pub fn core_epoch_number(&self, epoch: EpochSelector) -> Option<u64> {
    self.runtime().core_epoch_number(epoch)
  }

  pub fn core_blocks_by_epoch(
    &self,
    epoch: EpochSelector,
  ) -> Result<Arc<[H256]>, CoreEpochQueryError> {
    self.runtime().core_blocks_by_epoch(epoch)
  }

  pub fn core_skipped_blocks_by_epoch(
    &self,
    epoch: EpochSelector,
  ) -> Result<Arc<[H256]>, CoreEpochQueryError> {
    self.runtime().core_skipped_blocks_by_epoch(epoch)
  }

  pub fn espace_balance_at(
    &self,
    address: Address,
    selector: StateSelector,
  ) -> Result<U256, StateQueryError> {
    self.runtime().espace_balance_at(address, selector)
  }

  pub fn espace_nonce_at(
    &self,
    address: Address,
    selector: StateSelector,
  ) -> Result<U256, StateQueryError> {
    self.runtime().espace_nonce_at(address, selector)
  }

  pub fn espace_pending_nonce(&self, address: Address) -> StateResult<U256> {
    self.runtime().espace_pending_nonce(address)
  }

  pub fn espace_code_at(
    &self,
    address: Address,
    selector: StateSelector,
  ) -> Result<Arc<Vec<u8>>, StateQueryError> {
    self.runtime().espace_code_at(address, selector)
  }

  pub fn espace_storage_at(
    &self,
    address: Address,
    position: H256,
    selector: StateSelector,
  ) -> Result<H256, StateQueryError> {
    self
      .runtime()
      .espace_storage_at(address, position, selector)
  }

  pub fn espace_block(
    &self,
    selector: EspaceBlockSelector,
    full_transactions: bool,
  ) -> Result<Option<EspaceBlock>, ForkReadError> {
    self.runtime().espace_block(selector, full_transactions)
  }

  pub fn espace_transaction_by_hash(
    &self,
    hash: H256,
  ) -> Result<Option<EspaceTransaction>, ForkReadError> {
    self.runtime().espace_transaction_by_hash(hash)
  }

  pub fn espace_transaction_by_sender_and_nonce(
    &self,
    address: Address,
    nonce: U256,
  ) -> Option<EspaceTransaction> {
    self
      .runtime()
      .espace_transaction_by_sender_and_nonce(address, nonce)
  }

  pub fn espace_transaction_by_block_and_index(
    &self,
    selector: EspaceBlockSelector,
    index: usize,
  ) -> Result<Option<EspaceTransaction>, ForkReadError> {
    self
      .runtime()
      .espace_transaction_by_block_and_index(selector, index)
  }

  pub fn espace_block_receipts(
    &self,
    selector: EspaceBlockSelector,
  ) -> Result<Option<EspaceBlockReceipts>, ForkReadError> {
    self.runtime().espace_block_receipts(selector)
  }

  pub fn pool_transaction_counts(&self, space: Space) -> StateResult<PoolTransactionCounts> {
    self.runtime().pool_transaction_counts(space)
  }

  pub fn pool_content(&self, scope: PoolQueryScope) -> StateResult<PoolContent> {
    self.runtime().pool_content(scope)
  }

  /// Captures owned pool results before automatic mining or another message can run.
  pub fn pool_account_transactions(
    &self,
    address: AddressWithSpace,
    start_nonce: Option<U256>,
    limit: usize,
  ) -> StateResult<AccountPoolTransactions> {
    self
      .runtime()
      .pool_account_transactions(address, start_nonce, limit)
  }

  /// Completes pool, local, and fixed-prefix receipt lookup before returning.
  /// The captured result is independent of later mining or history changes.
  ///
  /// # Errors
  /// Propagates remote read failures; an unavailable local receipt never triggers IO.
  pub fn espace_transaction_receipt_by_hash(
    &self,
    hash: H256,
  ) -> Result<Option<EspaceReceipt>, ForkReadError> {
    self.runtime().espace_transaction_receipt_by_hash(hash)
  }

  pub fn submit_raw_transaction(
    &mut self,
    raw: &[u8],
    space: Space,
  ) -> Result<H256, RuntimeTransactionError> {
    let hash = self.runtime_mut().submit_raw_transaction(raw, space)?;
    Ok(self.transaction_admitted(hash))
  }

  pub fn submit_transaction_request(
    &mut self,
    request: TransactionRequest,
  ) -> Result<H256, RuntimeTransactionError> {
    let hash = self.runtime_mut().submit_transaction_request(request)?;
    Ok(self.transaction_admitted(hash))
  }

  fn transaction_admitted(&mut self, hash: H256) -> H256 {
    let transaction = self
      .runtime()
      .pool_transaction_by_hash(hash)
      .expect("successful admission retains the accepted transaction")
      .clone();
    *self.auto_mine = true;
    self.worker.transaction_inserted(self.id, transaction);
    hash
  }

  pub fn sign_transaction_request(
    &self,
    request: TransactionRequest,
  ) -> Result<Vec<u8>, RuntimeTransactionError> {
    self.runtime().sign_transaction_request(request)
  }

  pub fn espace_call(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
    overrides: SimulationOverrides,
  ) -> Result<Vec<u8>, RuntimeSimulationError> {
    self.runtime().espace_call(request, selector, overrides)
  }

  pub fn espace_estimate_gas(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
    overrides: SimulationOverrides,
  ) -> Result<TransactionEstimate, RuntimeSimulationError> {
    self
      .runtime()
      .espace_estimate_gas(request, selector, overrides)
  }

  pub fn espace_create_access_list(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
    overrides: SimulationOverrides,
  ) -> Result<AccessListResult, RuntimeSimulationError> {
    self
      .runtime()
      .espace_create_access_list(request, selector, overrides)
  }

  /// Traces an isolated eSpace call. Executing tracers require gas to fit in `u64`.
  pub fn espace_debug_trace_call(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
    overrides: SimulationOverrides,
    tracer: GethTracer,
  ) -> Result<GethTrace, RuntimeSimulationError> {
    self
      .runtime()
      .espace_debug_trace_call(request, selector, overrides, tracer)
  }

  /// Traces an original eSpace transaction, or skips lookup for `noopTracer`.
  pub fn espace_debug_trace_transaction(
    &self,
    tx_hash: H256,
    tracer: GethTracer,
  ) -> Result<GethTrace, RuntimeTraceError> {
    self
      .runtime()
      .espace_debug_trace_transaction(tx_hash, tracer)
  }

  /// Traces original eSpace transactions in execution order across a visible epoch.
  pub fn espace_debug_trace_block(
    &self,
    selector: EspaceBlockSelector,
    tracer: GethTracer,
  ) -> Result<Vec<GethBlockTraceEntry>, RuntimeTraceError> {
    self.runtime().espace_debug_trace_block(selector, tracer)
  }

  /// Returns Parity traces for an original or phantom eSpace transaction.
  pub fn espace_trace_transaction(
    &self,
    tx_hash: H256,
  ) -> Result<Option<Vec<EspaceLocalizedTrace>>, RuntimeTraceError> {
    self.runtime().espace_trace_transaction(tx_hash)
  }

  /// Returns Parity traces in eSpace block order, including phantom transactions.
  pub fn espace_trace_block(
    &self,
    selector: EspaceBlockSelector,
  ) -> Result<Option<Vec<EspaceLocalizedTrace>>, RuntimeTraceError> {
    self.runtime().espace_trace_block(selector)
  }

  pub fn espace_trace_call(
    &self,
    request: TransactionRequest,
    selector: StateSelector,
    overrides: SimulationOverrides,
  ) -> Result<EspaceTraceCallResults, RuntimeSimulationError> {
    self
      .runtime()
      .espace_trace_call(request, selector, overrides)
  }

  /// Returns the transaction's ordered Core actions, including reverted actions.
  /// Genesis transactions have no traces and return `None`.
  pub fn core_trace_transaction(
    &self,
    tx_hash: H256,
  ) -> Result<Option<Vec<CoreLocalizedTrace>>, RuntimeTraceError> {
    self.runtime().core_trace_transaction(tx_hash)
  }

  /// Returns one group per Core transaction, or `None` for a block not executed locally.
  /// Remote fork history and missing replay state return errors.
  pub fn core_trace_block(
    &self,
    block_hash: H256,
  ) -> Result<Option<CoreBlockTrace>, RuntimeTraceError> {
    self.runtime().core_trace_block(block_hash)
  }

  /// Returns Core and eSpace traces for one local epoch, or `None` above the chain head.
  /// Genesis, remote fork history, and missing replay state return errors.
  pub fn core_trace_epoch(
    &self,
    selector: EpochSelector,
  ) -> Result<Option<CoreEpochTrace>, RuntimeTraceError> {
    self.runtime().core_trace_epoch(selector)
  }

  pub fn mine(&mut self, request: MineRequest) -> MiningOutcome {
    self
      .worker
      .mine(request, self.id, self.message_cancel, self.call_cancel)
  }

  pub fn mining_mode(&self) -> MiningMode {
    self.worker.scheduler.mode()
  }

  pub fn set_automine(&mut self, enabled: bool) -> MiningMode {
    let previous = self.worker.scheduler.mode();
    self.worker.scheduler.set_automine(enabled);
    let mode = self.worker.scheduler.mode();
    *self.auto_mine |= previous != MiningMode::Auto && mode == MiningMode::Auto;
    mode
  }

  /// Zero disables interval mining; positive values select interval mode.
  pub fn set_interval_mining(
    &mut self,
    interval: Duration,
  ) -> Result<MiningMode, InvalidMiningInterval> {
    self.worker.scheduler.set_interval(interval)?;
    Ok(self.worker.scheduler.mode())
  }
}
