//! Known local block topology and deterministic epoch execution plans.

use std::{
  collections::{BinaryHeap, HashMap, HashSet},
  sync::Arc,
};

use cfx_parameters::consensus_internal::EPOCH_EXECUTED_BLOCK_BOUND;
use cfx_types::H256;
use imbl::OrdMap;
use thiserror::Error;

use crate::block_producer::{BlockParent, RuntimeBlock};

#[derive(Debug, Error)]
pub(crate) enum GraphError {
  #[error("unknown local block {0:?}")]
  UnknownBlock(H256),
  #[error("block does not extend its parent at the next height")]
  InvalidHeight,
  #[error("a block cannot repeat its parent or a referee in its reference list")]
  DuplicateReference,
  #[error("local block production requires an unchanged PoS reference")]
  UnsupportedPosReference,
  #[error("local block production supports only blame-zero headers")]
  UnsupportedBlame,
}

/// A fixed origin and immutable blocks; choosing a pivot is a separate operation.
#[derive(Clone)]
pub(crate) struct BlockGraph {
  origin: BlockParent,
  blocks: OrdMap<H256, Arc<RuntimeBlock>>,
}

pub(crate) struct OrderedEpoch {
  pub(crate) blocks: Vec<RuntimeBlock>,
  pub(crate) skipped: Vec<RuntimeBlock>,
}

impl BlockGraph {
  pub(crate) fn new(origin: BlockParent) -> Self {
    Self {
      origin,
      blocks: OrdMap::new(),
    }
  }

  pub(crate) fn len(&self) -> usize {
    self.blocks.len()
  }

  pub(crate) fn block(&self, hash: &H256) -> Option<&Arc<RuntimeBlock>> {
    self.blocks.get(hash)
  }

  pub(crate) fn parent_input(&self, hash: H256) -> Result<BlockParent, GraphError> {
    if hash == self.origin.hash {
      return Ok(self.origin);
    }
    self
      .blocks
      .get(&hash)
      .map(|block| BlockParent::from_header(block.header()))
      .ok_or(GraphError::UnknownBlock(hash))
  }

  /// All predecessor blocks must be known before a new block is registered.
  /// This insertion order makes cycles impossible without a second graph pass.
  pub(crate) fn insert(&mut self, block: RuntimeBlock) -> Result<bool, GraphError> {
    let hash = block.hash();
    if hash == self.origin.hash || self.blocks.contains_key(&hash) {
      return Ok(false);
    }
    let header = block.header();
    let parent = self.parent_input(*header.parent_hash())?;
    if parent.height.checked_add(1) != Some(header.height()) {
      return Err(GraphError::InvalidHeight);
    }
    if *header.pos_reference() != Some(self.origin.pos_reference) {
      return Err(GraphError::UnsupportedPosReference);
    }
    if header.blame() != 0 {
      return Err(GraphError::UnsupportedBlame);
    }
    let mut predecessors = HashSet::from([parent.hash]);
    for referee in header.referee_hashes() {
      self.parent_input(*referee)?;
      if !predecessors.insert(*referee) {
        return Err(GraphError::DuplicateReference);
      }
    }
    self.blocks.insert(hash, Arc::new(block));
    Ok(true)
  }

  /// Returns the selected pivot's parent path after the fixed origin.
  pub(crate) fn pivot_path(&self, pivot: H256) -> Result<Vec<H256>, GraphError> {
    let mut path = Vec::new();
    let mut cursor = pivot;
    while cursor != self.origin.hash {
      let block = self
        .blocks
        .get(&cursor)
        .ok_or(GraphError::UnknownBlock(cursor))?;
      path.push(cursor);
      cursor = *block.header().parent_hash();
    }
    path.reverse();
    Ok(path)
  }

  /// Computes the execution order for a pivot in a validated parent path.
  ///
  /// `pivot` must be registered in this graph. `past` must include all blocks
  /// assigned to preceding epochs, including skipped blocks and the pivot parent.
  /// Only the pivot's referee past can introduce additional members.
  pub(crate) fn ordered_epoch(&self, pivot: H256, past: &HashSet<H256>) -> OrderedEpoch {
    let pivot_block = self
      .blocks
      .get(&pivot)
      .unwrap_or_else(|| panic!("pivot {pivot:?} from a validated parent path must exist"));
    let parent = pivot_block.header().parent_hash();
    assert!(
      past.contains(parent),
      "execution history for pivot {pivot:?} must include parent {parent:?}",
    );
    let mut pending = pivot_block.header().referee_hashes().clone();
    let mut members = HashSet::new();
    while let Some(hash) = pending.pop() {
      if hash == self.origin.hash || past.contains(&hash) || !members.insert(hash) {
        continue;
      }
      let block = &self.blocks[&hash];
      pending.push(*block.header().parent_hash());
      pending.extend(block.header().referee_hashes());
    }

    // Count references from remaining epoch members. Zero counts identify the
    // sinks removed by the reverse topological traversal.
    let mut successors: HashMap<H256, usize> = members.iter().map(|hash| (*hash, 0)).collect();
    for hash in &members {
      for predecessor in self.predecessors(hash) {
        if let Some(count) = successors.get_mut(&predecessor) {
          *count += 1;
        }
      }
    }
    // Conflux chooses the largest hash among available sinks, then reverses the
    // result. A forward smallest-hash traversal is not equivalent.
    let mut ready: BinaryHeap<H256> = successors
      .iter()
      .filter_map(|(hash, count)| (*count == 0).then_some(*hash))
      .collect();
    let mut order = Vec::with_capacity(members.len() + 1);
    while let Some(hash) = ready.pop() {
      order.push(hash);
      for predecessor in self.predecessors(&hash) {
        if let Some(count) = successors.get_mut(&predecessor) {
          *count -= 1;
          if *count == 0 {
            ready.push(predecessor);
          }
        }
      }
    }
    order.reverse();
    order.push(pivot);
    // Only the suffix ending at the pivot is executed. The skipped prefix still
    // belongs to this epoch and must be included in subsequent `past` sets.
    let cut = order.len().saturating_sub(EPOCH_EXECUTED_BLOCK_BOUND);
    let blocks = order.split_off(cut);
    OrderedEpoch {
      blocks: blocks
        .into_iter()
        .map(|hash| self.blocks[&hash].as_ref().clone())
        .collect(),
      skipped: order
        .into_iter()
        .map(|hash| self.blocks[&hash].as_ref().clone())
        .collect(),
    }
  }

  fn predecessors(&self, hash: &H256) -> impl Iterator<Item = H256> + '_ {
    let header = self.blocks[hash].header();
    std::iter::once(*header.parent_hash()).chain(header.referee_hashes().iter().copied())
  }

  pub(crate) fn execution_block_count(
    &self,
    referees: &[H256],
    in_past: impl Fn(&H256) -> bool,
  ) -> Result<usize, GraphError> {
    let mut seen = HashSet::new();
    let mut pending = referees.to_vec();
    while let Some(hash) = pending.pop() {
      if hash == self.origin.hash || in_past(&hash) || !seen.insert(hash) {
        continue;
      }
      let block = self
        .blocks
        .get(&hash)
        .ok_or(GraphError::UnknownBlock(hash))?;
      pending.push(*block.header().parent_hash());
      pending.extend(block.header().referee_hashes());
    }
    Ok((seen.len() + 1).min(EPOCH_EXECUTED_BLOCK_BOUND))
  }

  /// Drops detached topology while preserving every predecessor of retained tips.
  pub(crate) fn retain_ancestors(&mut self, tips: impl IntoIterator<Item = H256>) {
    let mut keep = HashSet::new();
    let mut pending: Vec<_> = tips.into_iter().collect();
    while let Some(hash) = pending.pop() {
      if hash == self.origin.hash || !keep.insert(hash) {
        continue;
      }
      if let Some(block) = self.blocks.get(&hash) {
        pending.push(*block.header().parent_hash());
        pending.extend(block.header().referee_hashes());
      }
    }
    let discarded: Vec<_> = self
      .blocks
      .keys()
      .filter(|hash| !keep.contains(hash))
      .copied()
      .collect();
    for hash in discarded {
      self.blocks.remove(&hash);
    }
  }

  /// Keeps independently registered branches when replacing the active history.
  /// An old active block survives only if a retained tip still references it.
  pub(crate) fn prune_replaced_history(&mut self, previous_past: &HashSet<H256>, pivot: H256) {
    let mut tips = self
      .blocks
      .keys()
      .filter(|hash| !previous_past.contains(hash))
      .copied()
      .collect::<Vec<_>>();
    tips.push(pivot);
    self.retain_ancestors(tips);
  }
}
