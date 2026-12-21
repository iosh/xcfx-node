//! On-demand transaction and block tracing over retained local epoch history.

use cfx_types::{H256, Space};
use primitives::block::BlockHeight;
use thiserror::Error;

use crate::{
  chain::{AppliedStateControls, EspaceTransactionRef},
  execution::{EpochReplayContext, ReplayTarget, ReplayedTrace, replay_epoch_traces},
  state::StateError,
  state_overlay::StateControlPreparationError,
};
use xcfx_execution::trace::{
  geth::{BlockTraceResult, GethTraceOutput, GethTracer},
  parity::{
    CoreLocalizedTrace, CoreTraceLocation, EspaceLocalizedTrace, EspaceTraceLocation,
    core_localized_traces, espace_localized_traces,
  },
};

use super::{EpochSelector, EspaceBlockSelector, NodeRuntime};

#[derive(Debug, Error)]
pub enum RuntimeTraceError {
  #[error("transaction not found")]
  TransactionNotFound,

  #[error("block not found")]
  BlockNotFound,

  #[error("{0}")]
  Unavailable(String),

  #[error("trace replay state access failed: {0}")]
  State(#[from] StateError),
}

const REMOTE_FORK_HISTORY_UNSUPPORTED: &str =
  "cannot trace remote fork history before the local fork baseline";

struct LocatedEspaceTransaction {
  epoch_height: BlockHeight,
  block_index: usize,
  transaction_index: usize,
  espace_position: usize,
}

impl NodeRuntime {
  /// Replays the local epoch containing `tx_hash` and returns its Geth-format trace.
  pub(crate) fn espace_debug_trace_transaction(
    &self,
    tx_hash: H256,
    tracer: GethTracer,
  ) -> Result<GethTraceOutput, RuntimeTraceError> {
    let located = self.locate_local_espace_transaction(tx_hash)?;
    if matches!(tracer, GethTracer::Noop) {
      return Ok(GethTraceOutput::Noop);
    }

    let mut replayed = self.replay_local_epoch(
      located.epoch_height,
      ReplayTarget::SingleTransaction {
        block_index: located.block_index,
        transaction_index: located.transaction_index,
      },
    )?;

    let entry = replayed
      .pop()
      .ok_or(RuntimeTraceError::TransactionNotFound)?;

    Ok(GethTraceOutput::from_execution(
      &entry.trace,
      entry.tx_gas_used,
      tracer,
    ))
  }

  /// Replays a local eSpace block (epoch) and returns Geth-format traces for every
  /// executed eSpace transaction in it.
  pub(crate) fn espace_debug_trace_block(
    &self,
    selector: EspaceBlockSelector,
    tracer: GethTracer,
  ) -> Result<Vec<BlockTraceResult>, RuntimeTraceError> {
    let Some(height) = self.resolve_local_espace_block_height(selector)? else {
      return Ok(Vec::new());
    };

    if matches!(tracer, GethTracer::Noop) {
      let epoch_record = self
        .runtime_state
        .history
        .epoch_at_height(height)
        .ok_or(RuntimeTraceError::BlockNotFound)?;
      let Some(artifacts) = epoch_record.artifacts() else {
        return Ok(Vec::new());
      };

      let mut results = Vec::new();
      for block in artifacts.ordered_blocks() {
        for tx in block.runtime_block().transactions() {
          if tx.space() == Space::Ethereum {
            results.push(BlockTraceResult {
              tx_hash: tx.hash(),
              result: GethTraceOutput::Noop,
            });
          }
        }
      }
      return Ok(results);
    }

    let replayed = self.replay_local_epoch(height, ReplayTarget::AllInSpace(Space::Ethereum))?;

    Ok(
      replayed
        .into_iter()
        .map(|entry| BlockTraceResult {
          tx_hash: entry.transaction_hash,
          result: GethTraceOutput::from_execution(&entry.trace, entry.tx_gas_used, tracer),
        })
        .collect(),
    )
  }

  /// Replays the local epoch containing `tx_hash` and returns eSpace Parity traces.
  pub(crate) fn espace_trace_transaction(
    &self,
    tx_hash: H256,
  ) -> Result<Option<Vec<EspaceLocalizedTrace>>, RuntimeTraceError> {
    let located = match self.locate_local_espace_transaction(tx_hash) {
      Ok(found) => found,
      Err(RuntimeTraceError::TransactionNotFound) => return Ok(None),
      Err(error) => return Err(error),
    };

    let block_hash = self
      .runtime_state
      .history
      .epoch_at_height(located.epoch_height)
      .ok_or(RuntimeTraceError::BlockNotFound)?
      .epoch_id();

    let mut replayed = self.replay_local_epoch(
      located.epoch_height,
      ReplayTarget::SingleTransaction {
        block_index: located.block_index,
        transaction_index: located.transaction_index,
      },
    )?;

    let Some(entry) = replayed.pop() else {
      return Ok(None);
    };

    Ok(Some(espace_localized_traces(
      &entry.trace,
      EspaceTraceLocation {
        block_number: located.epoch_height,
        block_hash,
        transaction_hash: entry.transaction_hash,
        transaction_position: located.espace_position,
      },
    )))
  }

  /// Replays a local eSpace block (epoch) and returns Parity traces for every
  /// executed eSpace transaction in it.
  pub(crate) fn espace_trace_block(
    &self,
    selector: EspaceBlockSelector,
  ) -> Result<Option<Vec<EspaceLocalizedTrace>>, RuntimeTraceError> {
    let height = match self.resolve_local_espace_block_height(selector) {
      Ok(Some(height)) => height,
      Ok(None) => return Ok(Some(Vec::new())),
      Err(RuntimeTraceError::BlockNotFound) => return Ok(None),
      Err(error) => return Err(error),
    };

    let epoch_record = self
      .runtime_state
      .history
      .epoch_at_height(height)
      .ok_or(RuntimeTraceError::BlockNotFound)?;
    let block_hash = epoch_record.epoch_id();

    let replayed = self.replay_local_epoch(height, ReplayTarget::AllInSpace(Space::Ethereum))?;

    let mut traces = Vec::new();
    for (fallback_index, entry) in replayed.into_iter().enumerate() {
      let transaction_position = self
        .runtime_state
        .history
        .mined_espace_transaction_by_hash(&entry.transaction_hash)
        .map(|view| view.transaction_index())
        .unwrap_or(fallback_index);
      traces.extend(espace_localized_traces(
        &entry.trace,
        EspaceTraceLocation {
          block_number: height,
          block_hash,
          transaction_hash: entry.transaction_hash,
          transaction_position,
        },
      ));
    }

    Ok(Some(traces))
  }

  /// Replays the local epoch containing a Core transaction and returns Core Parity traces.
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

    if mined.transaction().space() != Space::Native {
      return Ok(None);
    }

    let height = mined.block().epoch_height();
    let epoch_record = history
      .epoch_at_height(height)
      .ok_or(RuntimeTraceError::BlockNotFound)?;
    let artifacts = epoch_record.artifacts().ok_or_else(|| {
      RuntimeTraceError::Unavailable(format!("epoch {height} has no local execution artifacts"))
    })?;

    let target_block_hash = mined.block().hash();
    let Some((block_index, tx_index)) =
      artifacts
        .ordered_blocks()
        .iter()
        .enumerate()
        .find_map(|(b_idx, block)| {
          (block.runtime_block().hash() == target_block_hash).then(|| {
            block
              .runtime_block()
              .transactions()
              .iter()
              .enumerate()
              .find_map(|(t_idx, tx)| (tx.hash() == tx_hash).then_some((b_idx, t_idx)))
          })?
        })
    else {
      return Ok(None);
    };

    let replayed = self.replay_local_epoch(
      height,
      ReplayTarget::SingleTransaction {
        block_index,
        transaction_index: tx_index,
      },
    )?;

    if replayed.is_empty() {
      return Ok(None);
    }

    Ok(Some(self.format_core_traces(
      height,
      epoch_record.epoch_id(),
      replayed,
    )))
  }

  /// Replays the local epoch containing a Core block and returns its Core Parity traces.
  pub(crate) fn core_trace_block(
    &self,
    block_hash: H256,
  ) -> Result<Option<Vec<CoreLocalizedTrace>>, RuntimeTraceError> {
    let history = &self.runtime_state.history;
    let Some(mined_block) = history.mined_block_by_hash(&block_hash) else {
      if self.reset_state.origin_record().fork_client().is_some() {
        return Err(RuntimeTraceError::Unavailable(
          REMOTE_FORK_HISTORY_UNSUPPORTED.into(),
        ));
      }
      return Ok(None);
    };

    let height = mined_block.epoch_height();
    if height == self.reset_state.origin_record().epoch_height() {
      return Ok(Some(Vec::new()));
    }

    let epoch_record = history
      .epoch_at_height(height)
      .ok_or(RuntimeTraceError::BlockNotFound)?;
    let artifacts = epoch_record.artifacts().ok_or_else(|| {
      RuntimeTraceError::Unavailable(format!("epoch {height} has no local execution artifacts"))
    })?;

    let Some(block_index) = artifacts
      .ordered_blocks()
      .iter()
      .position(|block| block.runtime_block().hash() == block_hash)
    else {
      return Ok(Some(Vec::new()));
    };

    let replayed = self.replay_local_epoch(height, ReplayTarget::CoreBlock { block_index })?;
    Ok(Some(self.format_core_traces(
      height,
      epoch_record.epoch_id(),
      replayed,
    )))
  }

  /// Replays a local epoch and returns all Core Parity traces in it.
  pub(crate) fn core_trace_epoch(
    &self,
    selector: EpochSelector,
  ) -> Result<Option<Vec<CoreLocalizedTrace>>, RuntimeTraceError> {
    let initial = self.reset_state.origin_record();
    let height = self.epoch_height(selector);

    if let Some(client) = initial.fork_client()
      && height <= client.base().anchor.epoch_height
    {
      return Err(RuntimeTraceError::Unavailable(
        REMOTE_FORK_HISTORY_UNSUPPORTED.into(),
      ));
    }

    if height == initial.epoch_height() {
      return Ok(Some(Vec::new()));
    }

    let Some(epoch_record) = self.runtime_state.history.epoch_at_height(height) else {
      return Ok(None);
    };

    let replayed = self.replay_local_epoch(height, ReplayTarget::AllInSpace(Space::Native))?;
    Ok(Some(self.format_core_traces(
      height,
      epoch_record.epoch_id(),
      replayed,
    )))
  }

  fn format_core_traces(
    &self,
    epoch_height: BlockHeight,
    epoch_hash: H256,
    replayed: Vec<ReplayedTrace>,
  ) -> Vec<CoreLocalizedTrace> {
    let network = xcfx_fork::base::cip37_network(self.network_id());
    let mut traces = Vec::new();
    for entry in replayed {
      traces.extend(core_localized_traces(
        &entry.trace,
        CoreTraceLocation {
          epoch_number: epoch_height,
          epoch_hash,
          block_hash: entry.block_hash,
          transaction_hash: entry.transaction_hash,
          transaction_position: entry.core_transaction_index.unwrap_or(0),
        },
        network,
      ));
    }
    traces
  }

  fn locate_local_espace_transaction(
    &self,
    tx_hash: H256,
  ) -> Result<LocatedEspaceTransaction, RuntimeTraceError> {
    let history = &self.runtime_state.history;
    let Some(view) = history.mined_espace_transaction_by_hash(&tx_hash) else {
      if self.reset_state.origin_record().fork_client().is_some() {
        return Err(RuntimeTraceError::Unavailable(
          REMOTE_FORK_HISTORY_UNSUPPORTED.into(),
        ));
      }
      return Err(RuntimeTraceError::TransactionNotFound);
    };

    let epoch_height = view.block().pivot_header().height();
    let espace_position = view.transaction_index();

    match view.transaction() {
      EspaceTransactionRef::Original(original) => {
        let artifacts = history
          .epoch_at_height(epoch_height)
          .and_then(|record| record.artifacts())
          .ok_or_else(|| {
            RuntimeTraceError::Unavailable(format!(
              "epoch {epoch_height} has no local execution artifacts"
            ))
          })?;

        let target_hash = original.hash();
        let (block_index, transaction_index) = artifacts
          .ordered_blocks()
          .iter()
          .enumerate()
          .find_map(|(block_idx, block)| {
            block
              .runtime_block()
              .transactions()
              .iter()
              .enumerate()
              .find_map(|(tx_idx, tx)| (tx.hash() == target_hash).then_some((block_idx, tx_idx)))
          })
          .ok_or(RuntimeTraceError::TransactionNotFound)?;

        Ok(LocatedEspaceTransaction {
          epoch_height,
          block_index,
          transaction_index,
          espace_position,
        })
      }
      EspaceTransactionRef::Phantom(_) => Err(RuntimeTraceError::Unavailable(
        "cannot trace cross-space phantom transactions".into(),
      )),
    }
  }

  /// Resolves an eSpace block selector to a local replayable epoch height.
  /// Returns `Ok(None)` for the local Genesis block (which has no transactions to replay).
  fn resolve_local_espace_block_height(
    &self,
    selector: EspaceBlockSelector,
  ) -> Result<Option<BlockHeight>, RuntimeTraceError> {
    let initial = self.reset_state.origin_record();
    let height = match selector {
      EspaceBlockSelector::Epoch(epoch) => self.epoch_height(epoch),
      EspaceBlockSelector::Hash(hash) => {
        if hash == initial.epoch_id() {
          initial.epoch_height()
        } else if let Some(block) = self.runtime_state.history.mined_block_by_hash(&hash) {
          if block.epoch_id() != hash {
            return Err(RuntimeTraceError::BlockNotFound);
          }
          block.epoch_height()
        } else if self.runtime_state.graph.block(&hash).is_some() {
          return Err(RuntimeTraceError::BlockNotFound);
        } else if initial.fork_client().is_some() {
          return Err(RuntimeTraceError::Unavailable(
            REMOTE_FORK_HISTORY_UNSUPPORTED.into(),
          ));
        } else {
          return Err(RuntimeTraceError::BlockNotFound);
        }
      }
    };

    if let Some(client) = initial.fork_client()
      && height <= client.base().anchor.epoch_height
    {
      return Err(RuntimeTraceError::Unavailable(
        REMOTE_FORK_HISTORY_UNSUPPORTED.into(),
      ));
    }

    if height == initial.epoch_height() {
      return Ok(None);
    }

    if self.runtime_state.history.epoch_at_height(height).is_none() {
      return Err(RuntimeTraceError::BlockNotFound);
    }

    Ok(Some(height))
  }

  fn replay_local_epoch(
    &self,
    height: BlockHeight,
    target: ReplayTarget,
  ) -> Result<Vec<ReplayedTrace>, RuntimeTraceError> {
    let epoch_record = self
      .runtime_state
      .history
      .epoch_at_height(height)
      .ok_or(RuntimeTraceError::BlockNotFound)?;
    let artifacts = epoch_record.artifacts().ok_or_else(|| {
      RuntimeTraceError::Unavailable(format!("epoch {height} has no local execution artifacts"))
    })?;

    let parent_height = height.checked_sub(1).ok_or_else(|| {
      RuntimeTraceError::Unavailable(format!("epoch {height} has no local execution artifacts"))
    })?;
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
      EpochReplayContext {
        machine: self.chain_spec.machine(),
        parent_block: &parent_block,
        parent_state: parent_view.state(),
        execution_state,
        parent_pos_context: parent_view.pos_context(),
        start_block_number: parent_view.record().next_epoch_start_block_number(),
        ordered_blocks: artifacts.ordered_blocks(),
      },
      target,
    )
    .map_err(RuntimeTraceError::State)
  }
}
