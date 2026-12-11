//! Retained chain history, local artifact indexes, and deferred visibility.

use std::{
  collections::HashMap,
  ops::Bound::{Excluded, Unbounded},
  sync::Arc,
};

use cfx_parameters::consensus::DEFERRED_STATE_EPOCH_COUNT;
use cfx_types::{Address, H256, U256};
use imbl::OrdMap;
use primitives::{BlockNumber, block::BlockHeight};

use crate::{execution::ExecutionCommitment, fork::ForkReadError};

use super::{
  BlockIndex, EpochExecutionView, EpochHistoryView, EpochRecord, EpochSource,
  EspaceTransactionView, MinedBlockView, MinedTransactionView, TransactionReceiptView,
};

/// The queryable state lags the mined tip and cannot precede the chain origin.
pub(crate) fn latest_state_height(origin: BlockHeight, head: BlockHeight) -> BlockHeight {
  origin.max(head.saturating_sub(DEFERRED_STATE_EPOCH_COUNT - 1))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct BlockLocation {
  epoch_height: BlockHeight,
  block_index: BlockIndex,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TransactionLocation {
  block: BlockLocation,
  transaction_index: usize,
}

#[derive(Clone, Copy)]
struct EspaceTransactionLocation {
  epoch_height: BlockHeight,
  transaction_index: usize,
}

/// The active epoch sequence and its local block and transaction indexes.
pub(crate) struct ChainHistory {
  epochs: Vec<Arc<EpochRecord>>,
  states: OrdMap<BlockHeight, Arc<EpochExecutionView>>,
  block_locations: HashMap<H256, BlockLocation>,
  transaction_locations: HashMap<H256, TransactionLocation>,
  espace_transaction_locations: HashMap<H256, EspaceTransactionLocation>,
  espace_sender_nonce_locations: HashMap<(Address, U256), EspaceTransactionLocation>,
}

/// An epoch bookmark and the structurally shared state window saved with it.
pub(crate) struct ChainHistoryCheckpoint {
  head: Arc<EpochRecord>,
  states: OrdMap<BlockHeight, Arc<EpochExecutionView>>,
}

impl ChainHistoryCheckpoint {
  pub(crate) fn head(&self) -> &Arc<EpochRecord> {
    &self.head
  }
}

impl ChainHistory {
  pub(crate) fn from_initial(initial: Arc<EpochExecutionView>) -> Self {
    let states = [(initial.record().epoch_height(), Arc::clone(&initial))]
      .into_iter()
      .collect();
    Self::from_initial_record(Arc::clone(initial.record()), states)
  }

  fn from_initial_record(
    initial: Arc<EpochRecord>,
    states: OrdMap<BlockHeight, Arc<EpochExecutionView>>,
  ) -> Self {
    let Some(genesis) = initial.artifacts() else {
      return Self {
        epochs: vec![initial],
        states,
        block_locations: HashMap::new(),
        transaction_locations: HashMap::new(),
        espace_transaction_locations: HashMap::new(),
        espace_sender_nonce_locations: HashMap::new(),
      };
    };

    let block = genesis.pivot_runtime_block();
    let transactions = block.transactions();
    let block_location = BlockLocation {
      epoch_height: initial.epoch_height(),
      block_index: BlockIndex::Ordered(0),
    };
    let block_locations = HashMap::from([(block.hash(), block_location)]);
    let mut transaction_locations = HashMap::with_capacity(transactions.len());

    for (transaction_index, transaction) in transactions.iter().enumerate() {
      let transaction_location = TransactionLocation {
        block: block_location,
        transaction_index,
      };

      assert!(
        transaction_locations
          .insert(transaction.hash(), transaction_location)
          .is_none(),
        "the Genesis block must not contain duplicate transaction hashes",
      );
    }

    Self {
      epochs: vec![initial],
      states,
      block_locations,
      transaction_locations,
      espace_transaction_locations: HashMap::new(),
      espace_sender_nonce_locations: HashMap::new(),
    }
  }

  /// Rebuilds the indexes independently of the current active branch.
  pub(crate) fn from_records(
    epochs: &[Arc<EpochRecord>],
    states: OrdMap<BlockHeight, Arc<EpochExecutionView>>,
  ) -> Result<Self, &'static str> {
    let (origin, epochs) = epochs.split_first().ok_or("chain history has no origin")?;
    let head = epochs.last().unwrap_or(origin).epoch_height();
    if !states.contains_key(&head) {
      return Err("state for the execution head is missing");
    }

    let mut history = Self::from_initial_record(Arc::clone(origin), states);
    for epoch in epochs {
      history.try_append_record(Arc::clone(epoch))?;
    }
    Ok(history)
  }

  pub(crate) fn states(&self) -> &OrdMap<BlockHeight, Arc<EpochExecutionView>> {
    &self.states
  }

  pub(crate) fn epochs(&self) -> &[Arc<EpochRecord>] {
    &self.epochs
  }

  /// Membership in a retained execution prefix, including skipped blocks.
  pub(crate) fn is_in_epoch_prefix(&self, hash: &H256, height: BlockHeight) -> bool {
    *hash == self.initial_epoch().epoch_id()
      || self
        .block_locations
        .get(hash)
        .is_some_and(|location| location.epoch_height <= height)
  }

  pub(crate) fn contains_epoch(&self, view: &Arc<EpochRecord>) -> bool {
    self
      .epoch_at_height(view.epoch_height())
      .is_some_and(|current| Arc::ptr_eq(current, view))
  }

  /// Shares the retained prefix through an ancestor and rebuilds its indexes.
  ///
  /// # Panics
  ///
  /// The ancestor must be the same retained view, not another view at the same height.
  pub(crate) fn rebuild_through(&self, ancestor: &Arc<EpochRecord>) -> Self {
    let mut states = self.states.clone();
    let newer = states
      .range((Excluded(ancestor.epoch_height()), Unbounded))
      .map(|(height, _)| *height)
      .collect::<Vec<_>>();
    for height in newer {
      states.remove(&height);
    }
    self.rebuild_with_states(ancestor, states)
  }

  pub(crate) fn capture_checkpoint(&self) -> ChainHistoryCheckpoint {
    ChainHistoryCheckpoint {
      head: Arc::clone(self.head_record()),
      states: self.states.clone(),
    }
  }

  pub(crate) fn restore_checkpoint(&self, checkpoint: &ChainHistoryCheckpoint) -> Self {
    self.rebuild_with_states(&checkpoint.head, checkpoint.states.clone())
  }

  fn rebuild_with_states(
    &self,
    ancestor: &Arc<EpochRecord>,
    states: OrdMap<BlockHeight, Arc<EpochExecutionView>>,
  ) -> Self {
    let offset = ancestor
      .epoch_height()
      .checked_sub(self.initial_epoch().epoch_height())
      .expect("a history ancestor must not precede the initial view");
    let index =
      usize::try_from(offset).expect("an ancestor offset must fit in the retained history");
    let retained = self
      .epochs
      .get(index)
      .expect("a history ancestor must exist in the retained history");

    assert!(
      Arc::ptr_eq(retained, ancestor),
      "a history ancestor must be the same retained epoch view",
    );

    let (initial, remaining_views) = self.epochs[..=index]
      .split_first()
      .expect("a history prefix must contain the initial view");

    let mut history = Self::from_initial_record(Arc::clone(initial), states);

    for view in remaining_views {
      history.append_record(Arc::clone(view));
    }

    history
  }

  fn initial_epoch(&self) -> &Arc<EpochRecord> {
    self
      .epochs
      .first()
      .expect("committed chain history always contains its initial view")
  }

  /// The executed tip, which may be newer than queryable state.
  pub(crate) fn execution_head(&self) -> &Arc<EpochExecutionView> {
    self
      .states
      .get(&self.optimistic_height())
      .expect("the execution head's state is always retained")
  }

  pub(crate) fn head_record(&self) -> &Arc<EpochRecord> {
    self
      .epochs
      .last()
      .expect("committed chain history always contains its initial view")
  }

  pub(crate) fn optimistic_height(&self) -> BlockHeight {
    self.head_record().epoch_height()
  }

  pub(crate) fn append_executed_epoch(&mut self, view: Arc<EpochExecutionView>) {
    let height = view.record().epoch_height();
    self.append_record(Arc::clone(view.record()));
    self.states.insert(height, view);
  }

  fn append_record(&mut self, view: Arc<EpochRecord>) {
    self
      .try_append_record(view)
      .expect("an executed epoch must extend the committed history");
  }

  fn try_append_record(&mut self, view: Arc<EpochRecord>) -> Result<(), &'static str> {
    let artifacts = view
      .artifacts()
      .ok_or("an appended epoch must be executed locally")?;
    let epoch_height = view.epoch_height();
    let expected_epoch_height = self
      .optimistic_height()
      .checked_add(1)
      .ok_or("epoch height overflow")?;

    if epoch_height != expected_epoch_height {
      return Err("non-contiguous epoch heights");
    }
    if self.head_record().pivot_block_number().checked_add(1) != Some(artifacts.start_block_number)
    {
      return Err("non-contiguous cumulative Core block numbers");
    }

    let mut block_locations = HashMap::with_capacity(artifacts.ordered_blocks.len());
    let mut transaction_locations = HashMap::new();

    for (block_index, block) in artifacts.ordered_blocks.iter().enumerate() {
      let block_hash = block.runtime_block().hash();
      let block_location = BlockLocation {
        epoch_height,
        block_index: BlockIndex::Ordered(block_index),
      };

      if self.block_locations.contains_key(&block_hash)
        || block_locations.insert(block_hash, block_location).is_some()
      {
        return Err("duplicate block hash in chain history");
      }

      for result in block.transaction_receipts() {
        if result.receipt().tx_skipped() {
          continue;
        }

        let transaction_hash = result.transaction().hash();
        let transaction_location = TransactionLocation {
          block: block_location,
          transaction_index: result.block_transaction_index(),
        };

        if self.transaction_locations.contains_key(&transaction_hash)
          || transaction_locations
            .insert(transaction_hash, transaction_location)
            .is_some()
        {
          return Err("duplicate executed transaction hash in chain history");
        }
      }
    }

    for (index, block) in artifacts.skipped_blocks.iter().enumerate() {
      let hash = block.runtime_block().hash();
      if self.block_locations.contains_key(&hash)
        || block_locations
          .insert(
            hash,
            BlockLocation {
              epoch_height,
              block_index: BlockIndex::Skipped(index),
            },
          )
          .is_some()
      {
        return Err("duplicate skipped block hash in chain history");
      }
    }

    let mut espace_transaction_locations = HashMap::new();
    let mut espace_sender_nonce_locations = HashMap::new();
    for (transaction_index, transaction) in artifacts.espace_transactions().enumerate() {
      let hash = transaction.hash();
      let location = EspaceTransactionLocation {
        epoch_height,
        transaction_index,
      };
      if self.espace_transaction_locations.contains_key(&hash)
        || espace_transaction_locations
          .insert(hash, location)
          .is_some()
      {
        return Err("duplicate projected eSpace transaction hash in chain history");
      }
      // Phantom entries may repeat sender/nonce. Projection order selects the last match.
      espace_sender_nonce_locations.insert(
        (transaction.sender(), *transaction.transaction().nonce()),
        location,
      );
    }

    self.epochs.reserve(1);
    self.block_locations.reserve(block_locations.len());
    self
      .transaction_locations
      .reserve(transaction_locations.len());
    self
      .espace_transaction_locations
      .reserve(espace_transaction_locations.len());
    self
      .espace_sender_nonce_locations
      .reserve(espace_sender_nonce_locations.len());

    self.epochs.push(view);
    self.block_locations.extend(block_locations);
    self.transaction_locations.extend(transaction_locations);
    self
      .espace_transaction_locations
      .extend(espace_transaction_locations);
    self
      .espace_sender_nonce_locations
      .extend(espace_sender_nonce_locations);
    Ok(())
  }

  pub(crate) fn epoch_at_height(&self, epoch_height: BlockHeight) -> Option<&Arc<EpochRecord>> {
    let offset = epoch_height.checked_sub(self.initial_epoch().epoch_height())?;
    let index = usize::try_from(offset).ok()?;
    self.epochs.get(index)
  }

  pub(crate) fn execution_view_at_height(
    &self,
    epoch_height: BlockHeight,
  ) -> Option<&Arc<EpochExecutionView>> {
    self.states.get(&epoch_height)
  }

  /// Releases expired ordinary states while keeping the Runtime's execution anchors.
  /// Checkpoints retain their own map roots, so this never changes a saved window.
  pub(crate) fn retain_states_from(&mut self, earliest: BlockHeight, pinned: &[BlockHeight]) {
    let expired = self
      .states
      .keys()
      .take_while(|height| **height < earliest)
      .filter(|height| !pinned.contains(height))
      .copied()
      .collect::<Vec<_>>();
    for height in expired {
      self.states.remove(&height);
    }
  }

  pub(crate) fn epoch_history_at_height(
    &self,
    epoch_height: BlockHeight,
  ) -> Option<EpochHistoryView> {
    if let EpochSource::ForkBase(client) = &self.initial_epoch().source {
      if epoch_height <= client.base().epoch_height {
        return Some(EpochHistoryView::Fork {
          client: client.clone(),
          epoch_height,
        });
      }
    }

    // Missing local heights after the base never fall back to the remote chain.
    self
      .epoch_at_height(epoch_height)
      .map(|view| EpochHistoryView::Local(Arc::clone(view)))
  }

  pub(crate) fn latest_state_height(&self) -> BlockHeight {
    latest_state_height(
      self.initial_epoch().epoch_height(),
      self.optimistic_height(),
    )
  }

  pub(crate) fn latest_state_epoch(&self) -> &Arc<EpochRecord> {
    self
      .epoch_at_height(self.latest_state_height())
      .expect("a complete linear history must contain its latest state view")
  }

  /// Retained prefix visible to standard receipt queries, including the fixed
  /// initial view even when it has no local execution artifacts.
  pub(crate) fn visible_epochs(&self) -> &[Arc<EpochRecord>] {
    let latest_state = self.latest_state_height();
    let end = self
      .epochs
      .partition_point(|view| view.epoch_height() <= latest_state);
    &self.epochs[..end]
  }

  pub(crate) fn latest_header_committed_height(&self) -> BlockHeight {
    self
      .optimistic_height()
      .saturating_sub(DEFERRED_STATE_EPOCH_COUNT)
  }

  pub(crate) fn latest_header_committed_epoch(&self) -> EpochHistoryView {
    self
      .epoch_history_at_height(self.latest_header_committed_height())
      .expect("a linear history must resolve its latest Header-committed position")
  }

  /// Original transactions only: phantom query identities must not affect
  /// admission, duplicate execution checks, or reorg pool reconciliation.
  pub(crate) fn contains_mined_transaction(&self, transaction_hash: &H256) -> bool {
    self.transaction_locations.contains_key(transaction_hash)
  }

  fn mined_block_at(&self, location: BlockLocation) -> MinedBlockView {
    let epoch = Arc::clone(
      self
        .epoch_at_height(location.epoch_height)
        .expect("an indexed block must reference a committed epoch"),
    );

    MinedBlockView {
      epoch,
      block_index: location.block_index,
    }
  }

  pub(crate) fn mined_block_by_hash(&self, block_hash: &H256) -> Option<MinedBlockView> {
    self
      .block_locations
      .get(block_hash)
      .copied()
      .map(|location| self.mined_block_at(location))
  }

  /// Includes the fixed origin and skipped blocks, without pinning an execution view.
  pub(crate) fn contains_block(&self, block_hash: &H256) -> bool {
    *block_hash == self.initial_epoch().epoch_id() || self.block_locations.contains_key(block_hash)
  }

  /// Pins a local block by its Core execution-order number.
  /// Skipped blocks have no number; the fixed Fork Base has no local artifacts.
  pub(crate) fn mined_block_by_number(&self, number: BlockNumber) -> Option<MinedBlockView> {
    let epoch_index = self
      .epochs
      .partition_point(|view| view.pivot_block_number() < number);
    let epoch = self.epochs.get(epoch_index)?;
    let artifacts = epoch.artifacts()?;

    // Appends establish contiguous ranges, so the first pivot at or above
    // this number contains it. The offset is bounded by the epoch's block count.
    let block_index = usize::try_from(number - artifacts.start_block_number)
      .expect("a Core block number within its epoch must fit the block index");

    Some(MinedBlockView {
      epoch: Arc::clone(epoch),
      block_index: BlockIndex::Ordered(block_index),
    })
  }

  fn mined_transaction_at(&self, location: TransactionLocation) -> MinedTransactionView {
    let block = self.mined_block_at(location.block);

    MinedTransactionView {
      block,
      transaction_index: location.transaction_index,
    }
  }

  pub(crate) fn mined_transaction_by_hash(
    &self,
    transaction_hash: &H256,
  ) -> Option<MinedTransactionView> {
    self
      .transaction_locations
      .get(transaction_hash)
      .copied()
      .map(|location| self.mined_transaction_at(location))
  }

  pub(crate) fn transaction_receipt_by_hash(
    &self,
    transaction_hash: &H256,
  ) -> Option<TransactionReceiptView> {
    let location = *self.transaction_locations.get(transaction_hash)?;

    if location.block.epoch_height > self.latest_state_height() {
      return None;
    }

    TransactionReceiptView::new(self.mined_transaction_at(location))
  }

  fn mined_espace_transaction_at(
    &self,
    location: EspaceTransactionLocation,
  ) -> EspaceTransactionView {
    self
      .epoch_at_height(location.epoch_height)
      .expect("an indexed eSpace transaction must reference a retained epoch")
      .espace_block()
      .expect("an indexed eSpace transaction must have local artifacts")
      .transaction_at(location.transaction_index)
      .expect("an eSpace index must reference a transaction in the retained projection")
  }

  pub(crate) fn mined_espace_transaction_by_hash(
    &self,
    transaction_hash: &H256,
  ) -> Option<EspaceTransactionView> {
    self
      .espace_transaction_locations
      .get(transaction_hash)
      .copied()
      .map(|location| self.mined_espace_transaction_at(location))
  }

  pub(crate) fn mined_espace_transaction_by_sender_and_nonce(
    &self,
    sender: Address,
    nonce: U256,
  ) -> Option<EspaceTransactionView> {
    self
      .espace_sender_nonce_locations
      .get(&(sender, nonce))
      .copied()
      .map(|location| self.mined_espace_transaction_at(location))
  }

  pub(crate) fn deferred_commitment_for_header_height(
    &self,
    header_height: BlockHeight,
  ) -> Result<ExecutionCommitment, ForkReadError> {
    let deferred_epoch_height = header_height.saturating_sub(DEFERRED_STATE_EPOCH_COUNT);

    self
      .epoch_history_at_height(deferred_epoch_height)
      .expect("a next linear epoch must resolve its deferred execution position")
      .commitment()
  }
}
