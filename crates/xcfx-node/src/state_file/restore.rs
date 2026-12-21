//! Validation and reconstruction before publishing a loaded Runtime.

use std::{
  collections::{BTreeMap, HashMap, HashSet, VecDeque},
  sync::Arc,
};

use cfx_parameters::consensus::{DEFERRED_STATE_EPOCH_COUNT, SNAPSHOT_EPOCHS_CAPACITY};
use cfx_types::{H256, U256};
use diem_types::block_info::PivotBlockDecision;
use imbl::OrdMap;
use primitives::{BlockHeaderBuilder, BlockReceipts, Cip112TransitionHeight, NULL_EPOCH};

use crate::{
  block_producer::RuntimeBlock,
  chain::{BlockGraph, EpochExecutionView, EpochRecord, RestoredEpoch, latest_state_height},
  execution::{DeferredStateValidity, compute_epoch_receipts_root},
  pos::{GENESIS_POS_REFERENCE, GenesisPosDefinition, PosContext, bootstrap_genesis_pos_state},
  rewards::SettledEpochReward,
  runtime::{EpochPositionSource, EpochPositions, NodeRuntime, RuntimeConfig, RuntimeSnapshot},
  state::state_version::StateVersion,
  state_overlay::{StateControlBatch, StateOverlay},
  transaction_pool::TransactionPoolCheckpoint,
};
use xcfx_fork::{
  base::{ExecutionCommitment, REWARD_EPOCH_DELAY},
  service::ForkClient,
};

use super::{
  StateLoadError::{self, Integrity},
  fork_codec, mpt_codec,
  schema::{EpochFile, ExecutedEpochFile, Mode, StateFile, StatesFile, fingerprint},
};

pub(super) fn load(
  file: StateFile,
  config: RuntimeConfig,
  fork: Option<ForkClient>,
) -> Result<NodeRuntime, StateLoadError> {
  if (file.mode == Mode::Fork) != fork.is_some() {
    return Err(Integrity("state file mode disagrees with the read backend"));
  }
  if file.spec_fingerprint != fingerprint(&config.chain_spec) {
    return Err(StateLoadError::SpecMismatch);
  }
  let machine = config.chain_spec.machine();
  let params = machine.params();
  let transition = Cip112TransitionHeight::new(params.transition_heights.cip112);
  let mut epochs = Vec::<Arc<EpochRecord>>::with_capacity(file.epochs.len());
  let mut encoded_epochs = file.epochs.into_iter();
  let initial_height = if let Some(client) = &fork {
    let Some(EpochFile::ForkBase { height }) = encoded_epochs.next() else {
      return Err(Integrity("Fork history is missing its origin"));
    };
    if height != client.base().anchor.epoch_height {
      return Err(Integrity("Fork history does not begin at its origin"));
    }
    epochs.push(Arc::new(EpochRecord::from_fork_base(client.clone())));
    height
  } else {
    0
  };
  for epoch in encoded_epochs {
    let EpochFile::Executed(epoch) = epoch else {
      return Err(Integrity("unexpected Fork origin in chain history"));
    };
    let genesis = epochs.is_empty();
    let input = restore_epoch(epoch, transition, genesis)?;
    let pivot = &input
      .ordered_blocks
      .last()
      .ok_or(Integrity("an epoch has no pivot"))?
      .0;
    let height = initial_height
      .checked_add(epochs.len() as u64)
      .ok_or(Integrity("epoch height overflow"))?;
    if pivot.header().height() != height {
      return Err(Integrity("non-contiguous epoch heights"));
    }
    let expected_start = match epochs.last() {
      Some(previous) => previous
        .pivot_block_number()
        .checked_add(1)
        .ok_or(Integrity("Core block number overflow"))?,
      None => 0,
    };
    if input.start_block_number != expected_start {
      return Err(Integrity("non-contiguous cumulative Core block numbers"));
    }
    if input.commitment.state_root.is_some() == fork.is_some() {
      return Err(Integrity(
        "state commitment does not match the execution backend",
      ));
    }
    validate_header_state(pivot, &input, &epochs, initial_height)?;
    validate_reward_history(
      input.settled_reward.as_ref(),
      &epochs,
      initial_height,
      height,
    )?;
    epochs.push(Arc::new(
      EpochRecord::from_restored(machine, input).map_err(Integrity)?,
    ));
  }
  let (origin, tail) = epochs
    .split_first()
    .ok_or(Integrity("chain history has no origin"))?;
  let head = tail.last().unwrap_or(origin);
  let detached_blocks = file
    .detached_blocks
    .into_iter()
    .map(|block| block.restore(transition, false))
    .collect::<Result<Vec<_>, _>>()?;
  let graph = restore_graph(&epochs, detached_blocks, params)?;
  let states = match (file.states, &fork) {
    (StatesFile::Mpt { entries }, None) => {
      let pos = PosContext::Full(Arc::new(bootstrap_genesis_pos_state(
        &GenesisPosDefinition::default(),
        &crate::pos::default_pos_state_config(),
        PivotBlockDecision {
          height: 0,
          block_hash: origin.epoch_id(),
        },
      )));
      restore_local_states(mpt_codec::restore(entries)?, &epochs, pos)?
    }
    (StatesFile::Fork { entries }, Some(client)) => {
      let base = client.base();
      let pos = PosContext::Fixed {
        reference: base.anchor.pos_reference,
        environment: crate::pos::PosEnvInput {
          pos_view: base.anchor.pos_view,
          finalized_epoch: base.anchor.pivot_decision.height,
        },
      };
      fork_codec::restore(client, entries)?
        .into_iter()
        .map(|(height, state)| {
          let record = epoch_at(&epochs, initial_height, height)
            .ok_or(Integrity("state height has no corresponding epoch"))?;
          Ok((
            height,
            Arc::new(EpochExecutionView::from_restored(
              Arc::clone(record),
              state,
              pos.clone(),
            )),
          ))
        })
        .collect::<Result<_, StateLoadError>>()?
    }
    _ => return Err(Integrity("state versions do not match the file mode")),
  };
  let epoch_positions = file.epoch_positions.into();
  validate_state_window(
    &states,
    epoch_positions,
    initial_height,
    head.epoch_height(),
    fork.is_some(),
  )?;
  let production_environment = file
    .production_environment
    .restore(head.execution_parent().timestamp)?;
  if file.state_overlay.len() > config.max_state_controls {
    return Err(StateLoadError::IncompatibleConfig(
      "state controls exceed their configured capacity",
    ));
  }
  let controls = StateControlBatch::new(file.state_overlay.into_iter().map(Into::into).collect())
    .map_err(|_| Integrity("invalid state control"))?;
  let pool = file.transaction_pool;
  if pool.entries.len() > config.transaction_pool_policy.max_transactions {
    return Err(StateLoadError::IncompatibleConfig(
      "transaction pool exceeds its configured capacity",
    ));
  }
  let entries = pool
    .entries
    .into_iter()
    .map(|entry| Ok((entry.transaction.restore()?, entry.arrival_sequence)))
    .collect::<Result<_, StateLoadError>>()?;
  let transaction_pool = TransactionPoolCheckpoint::from_restored(
    entries,
    pool.next_arrival_sequence,
    config.transaction_pool_policy,
  )
  .map_err(Integrity)?;
  NodeRuntime::from_loaded(
    config,
    RuntimeSnapshot {
      epochs,
      states,
      graph,
      epoch_positions,
      transaction_pool,
      production_environment,
      state_overlay: StateOverlay::from_batch(controls),
    },
  )
  .map_err(Integrity)
}

fn restore_epoch(
  file: ExecutedEpochFile,
  transition: Cip112TransitionHeight,
  genesis: bool,
) -> Result<RestoredEpoch, StateLoadError> {
  if file.ordered_blocks.is_empty()
    || (genesis
      && (file.ordered_blocks.len() != 1
        || !file.skipped_blocks.is_empty()
        || file.settled_reward.is_some()
        || file.has_state_controls))
  {
    return Err(Integrity("invalid epoch block shape"));
  }
  let mut ordered_blocks = Vec::with_capacity(file.ordered_blocks.len());
  let mut receipt_collections = Vec::with_capacity(file.ordered_blocks.len());
  for (index, input) in file.ordered_blocks.into_iter().enumerate() {
    let block = input.block.restore(transition, genesis)?;
    let receipts = input.receipts.restore()?;
    let count = if genesis {
      0
    } else {
      block.transactions().len()
    };
    let number = if genesis {
      0
    } else {
      file
        .start_block_number
        .checked_add(index as u64)
        .and_then(|n| n.checked_add(1))
        .ok_or(Integrity("Core receipt block number overflow"))?
    };
    validate_receipts(&receipts, count, number, *block.header().gas_limit())?;
    let receipts = Arc::new(receipts);
    receipt_collections.push(Arc::clone(&receipts));
    ordered_blocks.push((block, receipts));
  }
  let commitment: ExecutionCommitment = file.commitment.into();
  if commitment.receipts_root != compute_epoch_receipts_root(&receipt_collections)
    || commitment.logs_bloom_hash
      != BlockHeaderBuilder::compute_block_logs_bloom_hash(&receipt_collections)
  {
    return Err(Integrity("epoch receipts do not match their commitments"));
  }
  Ok(RestoredEpoch {
    start_block_number: file.start_block_number,
    ordered_blocks,
    skipped_blocks: file
      .skipped_blocks
      .into_iter()
      .map(|block| block.restore(transition, false))
      .collect::<Result<_, _>>()?,
    commitment,
    has_state_controls: file.has_state_controls,
    deferred_state_validity: if file.deferred_state_valid {
      DeferredStateValidity::Valid
    } else {
      DeferredStateValidity::Invalid
    },
    settled_reward: file
      .settled_reward
      .map(|blocks| SettledEpochReward::from_blocks(blocks.into_iter().map(Into::into).collect())),
  })
}

fn validate_receipts(
  receipts: &BlockReceipts,
  count: usize,
  number: u64,
  gas_limit: U256,
) -> Result<(), StateLoadError> {
  if receipts.block_number != number
    || receipts.receipts.len() != count
    || receipts.tx_execution_error_messages.len() != count
  {
    return Err(Integrity("receipt collection does not match its block"));
  }
  let mut previous_gas = U256::zero();
  for receipt in &receipts.receipts {
    let gas = receipt.accumulated_gas_used;
    if gas < previous_gas || gas > gas_limit {
      return Err(Integrity("invalid cumulative receipt gas"));
    }
    if receipt.tx_skipped()
      && (gas != previous_gas || !receipt.gas_fee.is_zero() || !receipt.logs.is_empty())
    {
      return Err(Integrity("a skipped transaction has execution effects"));
    }
    previous_gas = gas;
  }
  Ok(())
}

fn validate_header_state(
  pivot: &RuntimeBlock,
  input: &RestoredEpoch,
  previous: &[Arc<EpochRecord>],
  initial: u64,
) -> Result<(), StateLoadError> {
  let height = pivot.header().height();
  if height == 0 {
    let header = pivot.header();
    if *header.pos_reference() != Some(GENESIS_POS_REFERENCE)
      || *header.parent_hash() != keccak_hash::KECCAK_EMPTY
      || !header.referee_hashes().is_empty()
      || *header.gas_limit() != U256::from(cfx_parameters::consensus::GENESIS_GAS_LIMIT)
      || header.base_price().is_none()
      || !header_matches_commitment(pivot, &input.commitment)
      || input.deferred_state_validity != DeferredStateValidity::Valid
    {
      return Err(Integrity("invalid genesis header"));
    }
  } else if let Some(earlier) = epoch_at(
    previous,
    initial,
    height.saturating_sub(DEFERRED_STATE_EPOCH_COUNT),
  )
  .and_then(|record| record.artifacts())
  {
    let parent = previous
      .last()
      .ok_or(Integrity("epoch parent is missing"))?;
    let expected = DeferredStateValidity::from_header(
      pivot.header(),
      parent.deferred_state_validity(),
      earlier.commitment(),
    );
    if expected != input.deferred_state_validity {
      return Err(Integrity("invalid deferred state validity"));
    }
  }
  Ok(())
}

fn epoch_at(epochs: &[Arc<EpochRecord>], initial: u64, height: u64) -> Option<&Arc<EpochRecord>> {
  let offset = height.checked_sub(initial)?;
  epochs.get(usize::try_from(offset).ok()?)
}

fn validate_reward_history(
  settled: Option<&SettledEpochReward>,
  epochs: &[Arc<EpochRecord>],
  initial: u64,
  height: u64,
) -> Result<(), StateLoadError> {
  let paid_height = height.saturating_sub(REWARD_EPOCH_DELAY);
  if paid_height <= initial {
    return if settled.is_none() {
      Ok(())
    } else {
      Err(Integrity("unexpected reward settlement"))
    };
  }
  let source = epoch_at(epochs, initial, paid_height)
    .and_then(|epoch| epoch.artifacts())
    .ok_or(Integrity("reward settlement source is missing"))?;
  let settled = settled.ok_or(Integrity("expected reward settlement is missing"))?;
  if !source
    .ordered_blocks()
    .iter()
    .map(|block| {
      (
        block.runtime_block().hash(),
        *block.runtime_block().header().author(),
      )
    })
    .eq(
      settled
        .blocks()
        .iter()
        .map(|reward| (reward.hash, reward.author)),
    )
  {
    return Err(Integrity("reward settlement does not match its paid epoch"));
  }
  Ok(())
}

fn header_matches_commitment(block: &RuntimeBlock, commitment: &ExecutionCommitment) -> bool {
  let header = block.header();
  header.blame() == 0
    && Some(*header.deferred_state_root()) == commitment.state_root
    && *header.deferred_receipts_root() == commitment.receipts_root
    && *header.deferred_logs_bloom_hash() == commitment.logs_bloom_hash
}

fn restore_graph(
  epochs: &[Arc<EpochRecord>],
  detached_blocks: Vec<RuntimeBlock>,
  params: &cfx_executor::spec::CommonParams,
) -> Result<BlockGraph, StateLoadError> {
  let (origin, epochs) = epochs
    .split_first()
    .ok_or(Integrity("missing graph origin"))?;
  let parent = origin.execution_parent();
  let mut graph = BlockGraph::new(parent);
  let mut blocks = BTreeMap::new();
  for block in epochs
    .iter()
    .filter_map(|epoch| epoch.artifacts())
    .flat_map(|artifacts| artifacts.all_blocks())
    .cloned()
    .chain(detached_blocks)
  {
    let hash = block.hash();
    if hash == parent.hash || blocks.insert(hash, block).is_some() {
      return Err(Integrity("duplicate block hash in graph"));
    }
  }
  let mut successors: HashMap<H256, Vec<H256>> = HashMap::new();
  let mut pending = HashMap::new();
  let mut ready = VecDeque::new();
  for (hash, block) in &blocks {
    let header = block.header();
    if header.height() == u64::MAX
      || header.difficulty().is_zero()
      || header.base_price().is_none()
      || *header.gas_limit() < params.min_gas_limit
      || header.gas_limit().bits() > 64
    {
      return Err(Integrity("invalid block production parameters"));
    }
    let mut missing = 0;
    for predecessor in std::iter::once(header.parent_hash()).chain(header.referee_hashes()) {
      if *predecessor != parent.hash {
        if !blocks.contains_key(predecessor) {
          return Err(Integrity("block graph predecessor is missing"));
        }
        successors.entry(*predecessor).or_default().push(*hash);
        missing += 1;
      }
    }
    pending.insert(*hash, missing);
    if missing == 0 {
      ready.push_back(*hash);
    }
  }
  while let Some(hash) = ready.pop_front() {
    let block = blocks
      .remove(&hash)
      .ok_or(Integrity("duplicate block graph registration"))?;
    let header = block.header();
    let predecessor = graph
      .parent_input(*header.parent_hash())
      .map_err(|_| Integrity("block graph parent is missing"))?;
    if header.timestamp() < predecessor.timestamp {
      return Err(Integrity("block timestamp precedes its parent"));
    }
    graph
      .insert(block)
      .map_err(|_| Integrity("invalid block graph topology"))?;
    for child in successors.remove(&hash).into_iter().flatten() {
      let missing = pending
        .get_mut(&child)
        .ok_or(Integrity("missing graph successor"))?;
      *missing -= 1;
      if *missing == 0 {
        ready.push_back(child);
      }
    }
  }
  if !blocks.is_empty() {
    return Err(Integrity("cycle in block graph"));
  }
  let mut past = HashSet::from([parent.hash]);
  let mut previous = parent.hash;
  for epoch in epochs {
    let artifacts = epoch
      .artifacts()
      .ok_or(Integrity("active epoch has no artifacts"))?;
    if *artifacts.pivot_runtime_block().header().parent_hash() != previous {
      return Err(Integrity("pivot parent does not extend the active chain"));
    }
    let ordered = graph.ordered_epoch(epoch.epoch_id(), &past);
    if !ordered.blocks.iter().map(RuntimeBlock::hash).eq(
      artifacts
        .ordered_blocks()
        .iter()
        .map(|block| block.runtime_block().hash()),
    ) || !ordered.skipped.iter().map(RuntimeBlock::hash).eq(
      artifacts
        .skipped_blocks()
        .iter()
        .map(|block| block.runtime_block().hash()),
    ) {
      return Err(Integrity("epoch block order does not match the graph"));
    }
    past.extend(artifacts.all_blocks().map(RuntimeBlock::hash));
    previous = epoch.epoch_id();
  }
  Ok(graph)
}

fn restore_local_states(
  entries: Vec<(u64, Arc<StateVersion>)>,
  epochs: &[Arc<EpochRecord>],
  pos: PosContext,
) -> Result<OrdMap<u64, Arc<EpochExecutionView>>, StateLoadError> {
  let mut states = OrdMap::new();
  let rotation = u64::from(SNAPSHOT_EPOCHS_CAPACITY);
  for (height, state) in entries {
    let record = usize::try_from(height)
      .ok()
      .and_then(|height| epochs.get(height))
      .ok_or(Integrity("state height has no corresponding epoch"))?;
    let expected = record
      .artifacts()
      .and_then(|epoch| epoch.commitment().state_root)
      .ok_or(Integrity("Local epoch has no state root"))?;
    let root = state
      .root_with_aux_info()
      .ok_or(Integrity("Local state has no MPT root"))?;
    if root.aux_info.state_root_hash != expected {
      return Err(Integrity(
        "MPT state root does not match the epoch commitment",
      ));
    }
    let intermediate_height = height.saturating_sub(1) / rotation * rotation;
    let rotation_id = |height: u64| {
      if height == 0 {
        return Ok(NULL_EPOCH);
      }
      usize::try_from(height)
        .ok()
        .and_then(|index| epochs.get(index))
        .map(|epoch| epoch.epoch_id())
        .ok_or(Integrity("state rotation height is missing"))
    };
    if root.aux_info.intermediate_epoch_id != rotation_id(intermediate_height)?
      || root.aux_info.snapshot_epoch_id
        != rotation_id(intermediate_height.saturating_sub(rotation))?
      || root.aux_info.maybe_intermediate_mpt_key_padding.is_some() != (intermediate_height != 0)
    {
      return Err(Integrity("invalid MPT layer identity"));
    }
    states.insert(
      height,
      Arc::new(EpochExecutionView::from_restored(
        Arc::clone(record),
        state,
        pos.clone(),
      )),
    );
  }
  Ok(states)
}

fn validate_state_window(
  states: &OrdMap<u64, Arc<EpochExecutionView>>,
  positions: EpochPositions,
  origin: u64,
  head: u64,
  forked: bool,
) -> Result<(), StateLoadError> {
  let latest = latest_state_height(origin, head);
  if positions.finalized.height > positions.confirmed.height
    || positions.confirmed.height > latest
    || positions.checkpoint.height > latest
  {
    return Err(Integrity("invalid epoch positions"));
  }
  for position in [
    positions.confirmed,
    positions.finalized,
    positions.checkpoint,
  ] {
    if (position.source == EpochPositionSource::Genesis && (forked || position.height != 0))
      || (position.source == EpochPositionSource::Local && !forked && position.height == 0)
      || (position.height >= origin && !states.contains_key(&position.height))
      || (position.source == EpochPositionSource::Fork && (!forked || position.height > origin))
    {
      return Err(Integrity("missing or invalid stable epoch position"));
    }
  }
  let lower = earliest_required_state(origin, head, positions);
  let required = head
    .checked_sub(lower)
    .and_then(|n| n.checked_add(1))
    .ok_or(Integrity("invalid state window bounds"))?;
  if !states.contains_key(&origin) || states.range(lower..=head).count() as u64 != required {
    return Err(Integrity(
      "state versions are missing from the safe history window",
    ));
  }
  Ok(())
}

pub(super) fn earliest_required_state(origin: u64, head: u64, positions: EpochPositions) -> u64 {
  let latest = latest_state_height(origin, head);
  origin.max(
    latest
      .min(positions.confirmed.height)
      .min(positions.reorg_boundary()),
  )
}
