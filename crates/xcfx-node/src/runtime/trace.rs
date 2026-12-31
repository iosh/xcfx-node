//! Transaction observers and on-demand tracing over retained local history.

use std::sync::Arc;

use alloy_rpc_types_trace::geth::{CallConfig, GethDebugTracingOptions, GethTrace, NoopFrame};
use cfx_execute_helper::{
  exec_tracer::{ExecTraceKey, recover_phantom_traces},
  observer::Observer,
};
use cfx_executor::{executive::Executed, machine::Machine};
use cfx_parity_trace_types::{
  ExecTrace, LocalizedTrace as CoreLocalizedTrace, TraceFilter, TransactionExecTraces,
};
use cfx_rpc_common_impl::trace::into_eth_localized_traces;
use cfx_rpc_eth_types::trace::LocalizedTrace as EspaceLocalizedTrace;
use cfx_types::{H256, Space};
use cfx_vm_types::Env;
use geth_tracer::{GethTraceKey, TxExecContext};
use primitives::{Transaction, block::BlockHeight};
use serde::Serialize;
use thiserror::Error;
use xcfx_execution::trace::TransactionTracer;

use crate::{
  chain::{
    AppliedStateControls, EpochRecord, EspaceBlockView, EspaceTransactionRef, EspaceTransactionView,
  },
  execution::{
    EpochExecutionContext, ReplayError, ReplayTarget, ReplayedTransaction, replay_epoch_traces,
  },
  state::StateError,
  state_overlay::StateControlPreparationError,
};

use super::{EpochSelector, EspaceBlockSelector, NodeRuntime, query::EspaceBlockTarget};

/// Built-in tracers supported by the eSpace `debug_trace*` methods.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GethTracer {
  /// Collect a call tree with Conflux's `onlyTopCall` and `withLog` options.
  Call { only_top_call: bool, with_log: bool },
  /// Count four-byte selectors by trailing input length.
  FourByte,
  /// Return an empty object without executing the transaction.
  Noop,
}

/// One original eSpace transaction in a Geth block trace.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GethBlockTraceEntry {
  /// Hash of the original eSpace transaction.
  pub tx_hash: H256,
  /// Trace produced for this transaction, including VM failures.
  pub result: GethTrace,
}

pub(super) struct PreparedGethTracer<'a> {
  machine: &'a Arc<Machine>,
  options: GethDebugTracingOptions,
}

impl GethTracer {
  pub(super) fn prepare(self, machine: &Arc<Machine>) -> Option<PreparedGethTracer<'_>> {
    let options = match self {
      Self::Call {
        only_top_call,
        with_log,
      } => GethDebugTracingOptions::call_tracer(CallConfig {
        only_top_call: Some(only_top_call),
        with_log: Some(with_log),
      }),
      Self::FourByte => GethDebugTracingOptions::four_byte_tracer(),
      Self::Noop => return None,
    };
    Some(PreparedGethTracer { machine, options })
  }
}

impl TransactionTracer for PreparedGethTracer<'_> {
  type Observer = Observer;
  type Trace = GethTrace;

  fn observer(&self, transaction: &Transaction, env: &Env) -> Result<Self::Observer, String> {
    let tx_gas_limit = u64::try_from(*transaction.gas()).map_err(|_| {
      format!(
        "transaction gas exceeds the Geth tracer limit of {}",
        u64::MAX
      )
    })?;
    Ok(Observer::geth_tracer(
      TxExecContext {
        tx_gas_limit,
        block_height: env.epoch_height,
        block_number: env.number,
      },
      Arc::clone(self.machine),
      self.options.clone(),
    ))
  }

  fn take_trace(executed: &mut Executed) -> Self::Trace {
    executed
      .ext_result
      .remove::<GethTraceKey>()
      .expect("the Geth observer must store its trace")
  }
}

struct ActionTracer;

impl TransactionTracer for ActionTracer {
  type Observer = Observer;
  type Trace = TransactionExecTraces;

  fn observer(&self, _: &Transaction, _: &Env) -> Result<Self::Observer, String> {
    Ok(Observer::with_tracing())
  }

  fn take_trace(executed: &mut Executed) -> Self::Trace {
    executed
      .ext_result
      .remove::<ExecTraceKey>()
      .expect("the action observer must store its trace")
      .into()
  }
}

/// Core actions grouped by transaction in one block of the selected history.
pub struct CoreBlockTrace {
  /// Pivot identifying the execution of this block.
  pub epoch_hash: H256,
  pub epoch_height: BlockHeight,
  pub block_hash: H256,
  /// Native transaction hashes and actions in block order. Skipped transactions have no actions.
  pub transaction_traces: Vec<(H256, TransactionExecTraces)>,
}

/// Traces from both Spaces under the same epoch pivot.
pub struct CoreEpochTrace {
  /// Core actions in execution order, with transaction positions local to each block.
  pub core_traces: Vec<CoreLocalizedTrace>,
  /// eSpace frames in projected block order, including phantom transactions.
  pub espace_traces: Vec<EspaceLocalizedTrace>,
}

#[derive(Debug, Error)]
pub enum RuntimeTraceError {
  #[error("transaction not found")]
  TransactionNotFound,

  #[error("block not found")]
  BlockNotFound,

  #[error("block {0:?} has no execution traces")]
  MissingBlockTraces(H256),

  #[error("epoch {epoch_height} exceeds the latest state epoch {latest_state}")]
  EpochNotVisible {
    epoch_height: BlockHeight,
    latest_state: BlockHeight,
  },

  #[error("{0}")]
  Unavailable(String),

  #[error("trace replay state access failed: {0}")]
  State(#[from] StateError),
}

const REMOTE_FORK_HISTORY_UNSUPPORTED: &str =
  "cannot trace remote fork history before the local fork baseline";

fn native_actions(traces: TransactionExecTraces) -> Result<Vec<ExecTrace>, RuntimeTraceError> {
  TraceFilter::space_filter(Space::Native)
    .filter_traces(traces)
    .map_err(RuntimeTraceError::Unavailable)
}

fn localize_core_actions(
  epoch: &EpochRecord,
  entry: ReplayedTransaction<'_, TransactionExecTraces>,
) -> Result<impl Iterator<Item = CoreLocalizedTrace>, RuntimeTraceError> {
  let epoch_hash = epoch.epoch_id();
  let epoch_number = epoch.epoch_height().into();
  let block_hash = entry.block.runtime_block().hash();
  let transaction_hash = entry.transaction().hash();
  let transaction_position = entry.core_transaction_index().into();
  let actions = native_actions(entry.trace)?;
  Ok(actions.into_iter().map(move |trace| CoreLocalizedTrace {
    action: trace.action,
    valid: trace.valid,
    epoch_number,
    epoch_hash,
    block_hash,
    transaction_hash,
    transaction_position,
  }))
}

enum ProjectedTraceRequest<'a> {
  Transaction(&'a EspaceTransactionView),
  Block(&'a EspaceBlockView),
  CoreEpoch {
    block: &'a EspaceBlockView,
    core_traces: &'a mut Vec<CoreLocalizedTrace>,
  },
}

impl<'a> ProjectedTraceRequest<'a> {
  fn replay_target(&self) -> (&'a EspaceBlockView, ReplayTarget) {
    match self {
      Self::Transaction(view) => (
        view.block(),
        ReplayTarget::Transaction(view.source_position()),
      ),
      Self::Block(block) => (block, ReplayTarget::EspaceProjectionSources),
      Self::CoreEpoch { block, .. } => (block, ReplayTarget::AllTransactions),
    }
  }
}

fn projection_mismatch() -> RuntimeTraceError {
  RuntimeTraceError::Unavailable("eSpace traces do not match the projected transactions".into())
}

impl NodeRuntime {
  /// Replays an eSpace transaction once its epoch is visible. `noopTracer`
  /// returns an empty frame without looking up the transaction.
  pub(crate) fn espace_debug_trace_transaction(
    &self,
    tx_hash: H256,
    tracer: GethTracer,
  ) -> Result<GethTrace, RuntimeTraceError> {
    let Some(tracer) = tracer.prepare(self.chain_spec.machine()) else {
      return Ok(GethTrace::NoopTracer(NoopFrame::default()));
    };

    let view = self
      .local_espace_transaction_for_trace(tx_hash)?
      .ok_or(RuntimeTraceError::TransactionNotFound)?;
    if matches!(view.transaction(), EspaceTransactionRef::Phantom(_)) {
      return Err(RuntimeTraceError::Unavailable(
        "cannot trace cross-space phantom transactions".into(),
      ));
    }
    let epoch = view.block().epoch_record();
    self.check_geth_trace_height(epoch.epoch_height())?;
    let entry = self
      .replay_local_epoch(
        epoch,
        ReplayTarget::Transaction(view.source_position()),
        tracer,
      )?
      .pop()
      .ok_or(RuntimeTraceError::TransactionNotFound)?;

    Ok(entry.trace)
  }

  /// Traces the original eSpace transactions in a visible epoch. Any block in
  /// that epoch can identify it for Geth tracing, not just the pivot.
  pub(crate) fn espace_debug_trace_block(
    &self,
    selector: EspaceBlockSelector,
    tracer: GethTracer,
  ) -> Result<Vec<GethBlockTraceEntry>, RuntimeTraceError> {
    let height = self.geth_trace_block_height(selector)?;
    if height == 0 {
      return Ok(Vec::new());
    }

    let epoch = self
      .runtime_state
      .history
      .epoch_at_height(height)
      .ok_or(RuntimeTraceError::BlockNotFound)?;
    let Some(tracer) = tracer.prepare(self.chain_spec.machine()) else {
      let artifacts = epoch
        .artifacts()
        .expect("a visible local trace epoch must retain its execution artifacts");

      return Ok(
        artifacts
          .espace_transactions()
          .filter_map(|transaction| match transaction {
            EspaceTransactionRef::Original(original) => Some(GethBlockTraceEntry {
              tx_hash: original.hash(),
              result: GethTrace::NoopTracer(NoopFrame::default()),
            }),
            EspaceTransactionRef::Phantom(_) => None,
          })
          .collect(),
      );
    };

    let replayed = self.replay_local_epoch(epoch, ReplayTarget::EspaceOriginals, tracer)?;

    Ok(
      replayed
        .into_iter()
        .map(|entry| GethBlockTraceEntry {
          tx_hash: entry.transaction().hash(),
          result: entry.trace,
        })
        .collect(),
    )
  }

  /// Replays through the source of one original or phantom eSpace transaction.
  pub(crate) fn espace_trace_transaction(
    &self,
    tx_hash: H256,
  ) -> Result<Option<Vec<EspaceLocalizedTrace>>, RuntimeTraceError> {
    let Some(view) = self.local_espace_transaction_for_trace(tx_hash)? else {
      return Ok(None);
    };

    self
      .replay_projected_traces(ProjectedTraceRequest::Transaction(&view))
      .map(Some)
  }

  /// Returns Parity traces in the same order as the eSpace block's transactions.
  pub(crate) fn espace_trace_block(
    &self,
    selector: EspaceBlockSelector,
  ) -> Result<Option<Vec<EspaceLocalizedTrace>>, RuntimeTraceError> {
    let Some(block) = self.local_espace_block_for_trace(selector)? else {
      return Ok(None);
    };
    if block.epoch_height() == 0 {
      return Ok(Some(Vec::new()));
    }
    self
      .replay_projected_traces(ProjectedTraceRequest::Block(&block))
      .map(Some)
  }

  /// Replays through the original execution position, not the Native-only RPC position.
  pub(crate) fn core_trace_transaction(
    &self,
    tx_hash: H256,
  ) -> Result<Option<Vec<CoreLocalizedTrace>>, RuntimeTraceError> {
    let history = &self.runtime_state.history;
    let Some(mined) = history.mined_transaction_by_hash(&tx_hash) else {
      if self.reset_state.origin_record().fork_client().is_some() {
        return Err(RuntimeTraceError::Unavailable(
          REMOTE_FORK_HISTORY_UNSUPPORTED.into(),
        ));
      }
      return Ok(None);
    };

    if mined.transaction().space() != Space::Native || mined.block().epoch_height() == 0 {
      return Ok(None);
    }

    let Some(position) = mined.original_position() else {
      return Ok(None);
    };
    let epoch = mined.block().epoch_record();
    let Some(entry) = self
      .replay_local_epoch(epoch, ReplayTarget::Transaction(position), ActionTracer)?
      .pop()
    else {
      return Ok(None);
    };
    Ok(Some(localize_core_actions(epoch, entry)?.collect()))
  }

  /// Replays through one Core block, including effects of earlier blocks in the epoch.
  pub(crate) fn core_trace_block(
    &self,
    block_hash: H256,
  ) -> Result<Option<CoreBlockTrace>, RuntimeTraceError> {
    let Some(block) = self.mined_block_by_hash(&block_hash) else {
      if self.fork_base().is_some() && self.runtime_state.graph.block(&block_hash).is_none() {
        return Err(RuntimeTraceError::Unavailable(
          REMOTE_FORK_HISTORY_UNSUPPORTED.into(),
        ));
      }
      return Ok(None);
    };

    if block.epoch_height() == 0 {
      return Ok(None);
    }
    let Some(block_index) = block.ordered_index() else {
      return Ok(None);
    };

    let mut transaction_traces = block
      .core_transaction_hashes()
      .map(|hash| (hash, TransactionExecTraces(Vec::new())))
      .collect::<Vec<_>>();
    if !transaction_traces.is_empty() {
      let replayed = self.replay_local_epoch(
        block.epoch_record(),
        ReplayTarget::CoreBlock(block_index),
        ActionTracer,
      )?;
      for entry in replayed {
        let (_, actions) = &mut transaction_traces[entry.core_transaction_index()];
        *actions = native_actions(entry.trace)?.into();
      }
    }

    Ok(Some(CoreBlockTrace {
      epoch_hash: block.epoch_id(),
      epoch_height: block.epoch_height(),
      block_hash,
      transaction_traces,
    }))
  }

  /// Replays both Spaces once, before filtering the actions of cross-space calls.
  pub(crate) fn core_trace_epoch(
    &self,
    selector: EpochSelector,
  ) -> Result<Option<CoreEpochTrace>, RuntimeTraceError> {
    let Some(block) = self.local_espace_block_for_trace(EspaceBlockSelector::Epoch(selector))?
    else {
      return Ok(None);
    };
    let mut core_traces = Vec::new();
    let espace_traces = self.replay_projected_traces(ProjectedTraceRequest::CoreEpoch {
      block: &block,
      core_traces: &mut core_traces,
    })?;
    Ok(Some(CoreEpochTrace {
      core_traces,
      espace_traces,
    }))
  }

  /// Match the entire source group even when only one phantom transaction was requested.
  fn replay_projected_traces(
    &self,
    mut request: ProjectedTraceRequest<'_>,
  ) -> Result<Vec<EspaceLocalizedTrace>, RuntimeTraceError> {
    let (block, target) = request.replay_target();
    let epoch = block.epoch_record();
    let replayed = self.replay_local_epoch(epoch, target, ActionTracer)?;
    let range = match &request {
      ProjectedTraceRequest::Transaction(view) => view.source_range(),
      _ => 0..block.transactions().len(),
    };
    let mut projected = block
      .transactions()
      .skip(range.start)
      .take(range.len())
      .peekable();
    let mut espace_result: Result<_, RuntimeTraceError> = Ok(Vec::new());
    for entry in replayed {
      let position = entry.position;
      let source = entry.transaction();
      let unfiltered = if let ProjectedTraceRequest::CoreEpoch { core_traces, .. } = &mut request
        && source.space() == Space::Native
      {
        let shared = (espace_result.is_ok()
          && projected
            .peek()
            .is_some_and(|view| view.source_position() == position))
        .then(|| entry.trace.clone());
        core_traces.extend(localize_core_actions(epoch, entry)?);
        let Some(shared) = shared else { continue };
        shared
      } else {
        entry.trace
      };

      espace_result = espace_result.and_then(|mut traces| {
        let recovered;
        let traces_by_transaction = match source.space() {
          Space::Ethereum => std::slice::from_ref(&unfiltered),
          Space::Native => {
            recovered = recover_phantom_traces(unfiltered, source.hash())
              .map_err(RuntimeTraceError::Unavailable)?;
            recovered.as_slice()
          }
        };
        for actions in traces_by_transaction {
          let view = projected
            .next_if(|view| view.source_position() == position)
            .ok_or_else(projection_mismatch)?;
          if let ProjectedTraceRequest::Transaction(selected) = &request
            && selected.transaction_index() != view.transaction_index()
          {
            continue;
          }
          traces.extend(
            into_eth_localized_traces(
              &actions.0,
              block.epoch_height(),
              block.hash(),
              view.hash(),
              view.transaction_index(),
            )
            .map_err(RuntimeTraceError::Unavailable)?,
          );
        }
        Ok(traces)
      });
    }
    let traces = espace_result?;
    if projected.next().is_some() {
      return Err(projection_mismatch());
    }
    Ok(traces)
  }

  fn local_espace_block_for_trace(
    &self,
    selector: EspaceBlockSelector,
  ) -> Result<Option<EspaceBlockView>, RuntimeTraceError> {
    match self.espace_block_target(selector) {
      Some(EspaceBlockTarget::Local(block)) => Ok(Some(block)),
      Some(EspaceBlockTarget::Fork { .. }) => Err(RuntimeTraceError::Unavailable(
        REMOTE_FORK_HISTORY_UNSUPPORTED.into(),
      )),
      None => Ok(None),
    }
  }

  fn local_espace_transaction_for_trace(
    &self,
    tx_hash: H256,
  ) -> Result<Option<EspaceTransactionView>, RuntimeTraceError> {
    let view = self
      .runtime_state
      .history
      .mined_espace_transaction_by_hash(&tx_hash);
    if view.is_none() && self.fork_base().is_some() {
      return Err(RuntimeTraceError::Unavailable(
        REMOTE_FORK_HISTORY_UNSUPPORTED.into(),
      ));
    }
    Ok(view)
  }

  fn geth_trace_block_height(
    &self,
    selector: EspaceBlockSelector,
  ) -> Result<BlockHeight, RuntimeTraceError> {
    let fork_base = self.fork_base();
    let height = match selector {
      EspaceBlockSelector::Epoch(epoch) => self.epoch_height(epoch),
      EspaceBlockSelector::Hash(hash) => {
        if let Some(block) = self.mined_block_by_hash(&hash) {
          block.epoch_height()
        } else if fork_base.is_some() && self.runtime_state.graph.block(&hash).is_none() {
          return Err(RuntimeTraceError::Unavailable(
            REMOTE_FORK_HISTORY_UNSUPPORTED.into(),
          ));
        } else {
          return Err(RuntimeTraceError::BlockNotFound);
        }
      }
    };

    if fork_base.is_some_and(|base| height <= base.anchor.epoch_height) {
      return Err(RuntimeTraceError::Unavailable(
        REMOTE_FORK_HISTORY_UNSUPPORTED.into(),
      ));
    }

    self.check_geth_trace_height(height)?;
    Ok(height)
  }

  fn check_geth_trace_height(&self, epoch_height: BlockHeight) -> Result<(), RuntimeTraceError> {
    let latest_state = self.runtime_state.history.latest_state_height();
    if epoch_height > latest_state {
      return Err(RuntimeTraceError::EpochNotVisible {
        epoch_height,
        latest_state,
      });
    }
    Ok(())
  }

  fn replay_local_epoch<'a, Tracer: TransactionTracer>(
    &self,
    epoch: &'a EpochRecord,
    target: ReplayTarget,
    tracer: Tracer,
  ) -> Result<Vec<ReplayedTransaction<'a, Tracer::Trace>>, RuntimeTraceError> {
    let height = epoch.epoch_height();
    let artifacts = epoch.artifacts().ok_or_else(|| {
      RuntimeTraceError::Unavailable(format!("epoch {height} has no local execution artifacts"))
    })?;

    if height == 0 {
      return Err(RuntimeTraceError::MissingBlockTraces(epoch.epoch_id()));
    }
    let parent_height = height - 1;
    let parent_view = self
      .runtime_state
      .history
      .execution_view_at_height(parent_height)
      .ok_or_else(|| {
        RuntimeTraceError::Unavailable(format!(
          "historical state for epoch {parent_height} is no longer retained"
        ))
      })?;

    let replayed_pre_state;
    let execution_state = if let Some(pre_state) = self
      .runtime_state
      .history
      .execution_view_at_height(height)
      .and_then(|view| view.pre_execution_state())
    {
      pre_state
    } else {
      match artifacts.applied_state_controls() {
        AppliedStateControls::None => &parent_view.state().version,
        AppliedStateControls::Recorded(controls) => {
          replayed_pre_state = controls
            .prepare_effective_state(parent_view.state())
            .map_err(|error| match error {
              StateControlPreparationError::State(state) => RuntimeTraceError::State(state),
              _ => RuntimeTraceError::Unavailable(format!(
                "pre-execution state controls for epoch {height} cannot be replayed"
              )),
            })?;
          &replayed_pre_state
        }
        AppliedStateControls::Unrecorded => {
          return Err(RuntimeTraceError::Unavailable(format!(
            "pre-execution state with state controls for epoch {height} is unavailable"
          )));
        }
      }
    };

    let parent_block = parent_view.record().execution_parent();

    replay_epoch_traces(
      EpochExecutionContext {
        machine: self.chain_spec.machine(),
        parent_block: &parent_block,
        parent_state: parent_view.state(),
        execution_state,
        parent_pos_context: parent_view.pos_context(),
        start_block_number: parent_view.record().next_epoch_start_block_number(),
      },
      artifacts,
      target,
      tracer,
    )
    .map_err(|error| match error {
      ReplayError::State(error) => RuntimeTraceError::State(error),
      ReplayError::Unavailable(reason) => RuntimeTraceError::Unavailable(reason),
    })
  }
}
