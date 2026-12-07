//! Read-only access to retained history, state versions, and instance metadata.

mod core;
mod espace;

pub(crate) use core::{
  CoreBlockSelectionError, CoreBlockSelector, CoreBlockSource, CoreBlockWithPivotSource,
  CoreDebugTransactionsSource, CoreEpochQueryError, CoreEpochReceiptsSource, CoreReceiptSource,
  CoreRewardSelectionError, CoreRewardSource, CoreStorageRootError, CoreTransactionSource,
};
pub(crate) use espace::{
  EspaceBlockSelector, EspaceBlockSource, EspaceTransactionSource, LocalEspaceTransactionSource,
};

use std::{num::NonZeroUsize, sync::Arc};

use cfx_parameters::rpc::GAS_PRICE_DEFAULT_VALUE;
use cfx_types::{Address, AddressSpaceUtil, H256, Space, U256};
use primitives::{BlockNumber, block::BlockHeight};
use thiserror::Error;

use crate::{
  chain::{
    EpochExecutionView, EpochHistoryView, EpochRecord, EspaceTransactionView, MinedBlockView,
    MinedTransactionView, TransactionReceiptView,
  },
  chain_spec::{ChainIds, ChainSpec},
  fork::{ForkBase, ForkClient, ForkReadError},
  production_environment::ProductionEnvironment,
  state::{StateReadError, state_version::StateVersion},
};

use super::{CheckpointId, EpochPositions, NodeRuntime};

/// Chain identity, positions and pool count captured during one Runtime operation.
/// The summary owns its values independently of block, receipt and state history.
pub struct ChainInfo {
  chain_ids: ChainIds,
  best_hash: H256,
  epoch_height: BlockHeight,
  core_block_number: BlockNumber,
  timestamp: u64,
  latest_state: BlockHeight,
  latest_confirmed: BlockHeight,
  latest_finalized: BlockHeight,
  latest_checkpoint: BlockHeight,
  pool_transactions: usize,
}

impl ChainInfo {
  /// Hash of the mined pivot at the capture boundary.
  pub fn best_hash(&self) -> H256 {
    self.best_hash
  }

  /// Epoch height of the captured mined pivot.
  pub fn epoch_height(&self) -> BlockHeight {
    self.epoch_height
  }

  /// Cumulative number of ordered Core blocks, including the captured pivot.
  pub fn core_block_count(&self) -> BlockNumber {
    self
      .core_block_number
      .checked_add(1)
      .expect("a captured pivot must permit a subsequent Core block number")
  }

  /// Cumulative Core block number of the captured pivot.
  pub fn core_block_number(&self) -> BlockNumber {
    self.core_block_number
  }

  /// Unix timestamp of the captured pivot, in seconds.
  pub fn timestamp(&self) -> u64 {
    self.timestamp
  }

  /// Effective local identifiers at the capture boundary.
  pub fn chain_ids(&self) -> &ChainIds {
    &self.chain_ids
  }

  /// Highest epoch available through standard state and receipt queries.
  pub fn latest_state(&self) -> BlockHeight {
    self.latest_state
  }

  /// Reported confirmed epoch at the capture boundary.
  pub fn latest_confirmed(&self) -> BlockHeight {
    self.latest_confirmed
  }

  /// Reported finalized epoch at the capture boundary.
  pub fn latest_finalized(&self) -> BlockHeight {
    self.latest_finalized
  }

  /// Reported checkpoint epoch at the capture boundary.
  pub fn latest_checkpoint(&self) -> BlockHeight {
    self.latest_checkpoint
  }

  /// Transactions retained in both Space pools, including queued transactions.
  pub fn pool_transactions(&self) -> usize {
    self.pool_transactions
  }
}

/// Capacity policies captured independently of Runtime state.
pub struct NodeLimits {
  max_transactions: usize,
  max_state_controls: usize,
  state_history_limit: Option<NonZeroUsize>,
}

impl NodeLimits {
  /// Maximum transactions retained in the pool. Zero is zero capacity.
  pub fn max_transactions(&self) -> usize {
    self.max_transactions
  }

  /// Maximum pending persistent state controls. Zero is zero capacity.
  pub fn max_state_controls(&self) -> usize {
    self.max_state_controls
  }

  /// Recent queryable state epochs retained; `None` keeps all.
  /// Execution anchors and checkpoints may retain additional states.
  pub fn state_history_limit(&self) -> Option<NonZeroUsize> {
    self.state_history_limit
  }
}

/// Describes a live checkpoint without retaining its recoverable state.
pub(crate) struct CheckpointInfo {
  pub(crate) id: CheckpointId,
  pub(crate) epoch_height: BlockHeight,
  pub(crate) core_block_number: BlockNumber,
  pub(crate) hash: H256,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum EpochSelector {
  Number(BlockHeight),
  Earliest,
  LatestMined,
  LatestState,
  Confirmed,
  Finalized,
  Checkpoint,
}

#[derive(Clone, Copy)]
pub(crate) enum StateSelector {
  Epoch(EpochSelector),
  Hash { hash: H256, require_pivot: bool },
}

#[derive(Debug, Error)]
#[error("state at epoch {epoch_height} is unavailable")]
pub(crate) struct StateUnavailable {
  pub(crate) epoch_height: BlockHeight,
}

#[derive(Debug, Error)]
pub(crate) enum StateSelectionError {
  #[error(transparent)]
  Unavailable(#[from] StateUnavailable),
  #[error("unknown or inapplicable state block {0:?}")]
  UnknownBlock(H256),
  #[error(transparent)]
  Fork(#[from] ForkReadError),
}

#[derive(Debug, Error)]
pub(crate) enum StateQueryError {
  #[error(transparent)]
  Selection(#[from] StateSelectionError),
  #[error(transparent)]
  State(#[from] cfx_statedb::Error),
  #[error(transparent)]
  Fork(#[from] ForkReadError),
}

impl From<StateReadError> for StateQueryError {
  fn from(error: StateReadError) -> Self {
    match error {
      StateReadError::State(error) => Self::State(error),
      StateReadError::Fork(error) => Self::Fork(error),
    }
  }
}

enum StateSource<'a> {
  Local(&'a EpochExecutionView),
  Fork {
    client: &'a ForkClient,
    epoch_height: BlockHeight,
  },
}

/// A receipt source selected under the current pool and history. A remote
/// lookup borrows the Runtime and retains the hash to which that decision applies.
pub(crate) enum EspaceReceiptSource<'a> {
  Local(EspaceTransactionView),
  Fork { client: &'a ForkClient, hash: H256 },
}

impl NodeRuntime {
  pub(crate) fn limits(&self) -> NodeLimits {
    NodeLimits {
      max_transactions: self.transaction_pool_policy.max_transactions,
      max_state_controls: self.max_state_controls,
      state_history_limit: self.state_history_limit,
    }
  }

  pub(crate) fn production_environment(&self) -> ProductionEnvironment {
    self.runtime_state.production_environment
  }

  pub(crate) fn checkpoints(&self) -> impl Iterator<Item = CheckpointInfo> + '_ {
    self.checkpoints.iter().map(|(&sequence, checkpoint)| {
      let head = checkpoint.history.head();
      CheckpointInfo {
        id: self.checkpoint_id(sequence),
        epoch_height: head.epoch_height(),
        core_block_number: head.pivot_block_number(),
        hash: head.epoch_id(),
      }
    })
  }

  pub(crate) fn chain_info(&self) -> ChainInfo {
    let head = self.runtime_state.history.head_record();
    let epoch_height = head.epoch_height();
    let positions = self.epoch_positions();
    let params = self.chain_spec.machine().params();
    let chain_ids = ChainIds {
      chain_id: params.chain_id(epoch_height, Space::Native),
      espace_chain_id: params.chain_id(epoch_height, Space::Ethereum),
      network_id: self.network_id(),
    };
    ChainInfo {
      chain_ids,
      best_hash: head.epoch_id(),
      epoch_height,
      core_block_number: head.pivot_block_number(),
      timestamp: head.execution_parent().timestamp,
      latest_state: self.runtime_state.history.latest_state_height(),
      latest_confirmed: positions.confirmed.height,
      latest_finalized: positions.finalized.height,
      latest_checkpoint: positions.checkpoint.height,
      pool_transactions: self.runtime_state.transaction_pool.len(),
    }
  }

  /// The eSpace header price is also used when preparing node transactions.
  pub(crate) fn espace_gas_price(&self) -> U256 {
    Self::espace_gas_price_at(&self.runtime_state.history)
  }

  pub(super) fn espace_gas_price_at(history: &crate::chain::ChainHistory) -> U256 {
    let prices = history.head_record().execution_parent().base_price;
    prices.map_or(U256::from(GAS_PRICE_DEFAULT_VALUE), |prices| {
      prices[Space::Ethereum]
    })
  }

  pub(crate) fn network_id(&self) -> u64 {
    self.chain_spec.machine().params().network_id
  }

  pub(crate) fn espace_chain_id(&self) -> u32 {
    self
      .chain_spec
      .machine()
      .params()
      .chain_id
      .read()
      .get_chain_id(self.runtime_state.history.optimistic_height())
      .in_evm_space()
  }

  /// Returns the pivot hash at the current mined tip, including a fixed fork base.
  pub(crate) fn best_block_hash(&self) -> H256 {
    self.runtime_state.history.head_record().epoch_id()
  }

  /// The executed tip, including states not yet queryable through standard selectors.
  pub(crate) fn execution_head(&self) -> Arc<EpochExecutionView> {
    Arc::clone(self.runtime_state.history.execution_head())
  }

  /// The original remote identity, unchanged by local execution or reset.
  pub(crate) fn fork_base(&self) -> Option<&ForkBase> {
    self.reset_state.initial_view.record().fork_base()
  }

  /// A retained epoch record, starting at Local Genesis or the fixed Fork Base.
  /// Earlier remote epochs are available only through `epoch_history_at_height`.
  /// This may return epochs beyond `latest_state`; use `state_at` for visible state.
  pub(crate) fn epoch_at_height(&self, epoch_height: BlockHeight) -> Option<Arc<EpochRecord>> {
    self
      .runtime_state
      .history
      .epoch_at_height(epoch_height)
      .map(Arc::clone)
  }

  /// Resolves history by execution height. Positions through the fixed Fork
  /// Base use remote history; later positions must exist in local history.
  pub(crate) fn epoch_history_at_height(
    &self,
    epoch_height: BlockHeight,
  ) -> Option<EpochHistoryView> {
    self
      .runtime_state
      .history
      .epoch_history_at_height(epoch_height)
  }

  /// Looks up local mined artifacts. Remote history requires an epoch-bound view.
  pub(crate) fn mined_block_by_hash(&self, block_hash: &H256) -> Option<MinedBlockView> {
    self.runtime_state.history.mined_block_by_hash(block_hash)
  }

  /// Pins a locally retained block by Core execution-order number.
  /// Fork Base and earlier blocks require remote history; skipped blocks have no number.
  pub(crate) fn mined_block_by_number(&self, number: BlockNumber) -> Option<MinedBlockView> {
    self.runtime_state.history.mined_block_by_number(number)
  }

  pub(crate) fn mined_transaction_by_hash(
    &self,
    transaction_hash: &H256,
  ) -> Option<MinedTransactionView> {
    self
      .runtime_state
      .history
      .mined_transaction_by_hash(transaction_hash)
  }

  /// Local receipt visibility. `None` also covers Genesis and not-yet-visible
  /// transactions; it does not by itself permit a remote history fallback.
  pub(crate) fn transaction_receipt_by_hash(
    &self,
    transaction_hash: &H256,
  ) -> Option<TransactionReceiptView> {
    self
      .runtime_state
      .history
      .transaction_receipt_by_hash(transaction_hash)
  }

  /// Includes ordinary eSpace transactions and phantom entries in retained local
  /// epochs, even beyond `latest_state`. Does not read the pool or remote history.
  pub(crate) fn mined_espace_transaction_by_hash(
    &self,
    transaction_hash: &H256,
  ) -> Option<EspaceTransactionView> {
    self
      .runtime_state
      .history
      .mined_espace_transaction_by_hash(transaction_hash)
  }

  /// Selects a complete eSpace receipt lookup without performing remote IO.
  ///
  /// Pool entries and local transactions without a visible eSpace receipt end
  /// the lookup here. Only absence from both local indexes permits a Fork read.
  pub(crate) fn espace_receipt_source(
    &self,
    transaction_hash: &H256,
  ) -> Option<EspaceReceiptSource<'_>> {
    match self.espace_transaction_source(*transaction_hash)? {
      EspaceTransactionSource::Local(LocalEspaceTransactionSource::Pool(_)) => None,
      EspaceTransactionSource::Local(LocalEspaceTransactionSource::Mined(transaction)) => {
        (transaction.block().epoch_height() <= self.runtime_state.history.latest_state_height())
          .then_some(EspaceReceiptSource::Local(transaction))
      }
      EspaceTransactionSource::Fork { client, hash } => {
        Some(EspaceReceiptSource::Fork { client, hash })
      }
    }
  }

  pub(crate) fn latest_state_epoch(&self) -> Arc<EpochRecord> {
    Arc::clone(self.runtime_state.history.latest_state_epoch())
  }

  pub(crate) fn latest_header_committed_epoch(&self) -> EpochHistoryView {
    self.runtime_state.history.latest_header_committed_epoch()
  }

  /// Retained records in ascending epoch order, starting at Genesis or the Fork Base.
  ///
  /// Includes epochs beyond `latest_state`; use `state_at` for visible state.
  pub(crate) fn local_epochs(&self) -> &[Arc<EpochRecord>] {
    self.runtime_state.history.epochs()
  }

  pub(crate) fn chain_spec(&self) -> &ChainSpec {
    self.chain_spec.as_ref()
  }

  /// Lists keys in registration order, then other explicit grants in address order.
  /// Automatic impersonation does not register a default sender.
  pub(crate) fn accounts(&self, space: Space) -> impl Iterator<Item = Address> + '_ {
    self.signing_keys.addresses(space).chain(
      self
        .impersonation
        .explicit_addresses(space)
        .filter(move |address| !self.signing_keys.contains(address.with_space(space))),
    )
  }

  /// Resolves a position without checking whether its history or state is available.
  pub(crate) fn epoch_height(&self, selector: EpochSelector) -> BlockHeight {
    match selector {
      EpochSelector::Number(height) => height,
      EpochSelector::Earliest => 0,
      EpochSelector::LatestMined => self.runtime_state.history.optimistic_height(),
      EpochSelector::LatestState => self.runtime_state.history.latest_state_height(),
      EpochSelector::Confirmed => self.runtime_state.epoch_positions.confirmed.height,
      EpochSelector::Finalized => self.runtime_state.epoch_positions.finalized.height,
      EpochSelector::Checkpoint => self.runtime_state.epoch_positions.checkpoint.height,
    }
  }

  pub(crate) fn epoch_positions(&self) -> EpochPositions {
    self.runtime_state.epoch_positions
  }

  /// Pins a committed state version selected under the current visibility rules.
  ///
  /// Stable tags resolve retained executed states even when a rollback moves
  /// `latest_state` below them. Other selectors use the deferred state boundary.
  ///
  /// Later chain changes do not modify this version. Uncached Fork reads
  /// still require the instance's remote read service.
  ///
  /// # Errors
  ///
  /// Returns an error if the selected epoch is outside the readable range or
  /// its state version has been evicted.
  pub(crate) fn state_at(
    &self,
    selector: EpochSelector,
  ) -> Result<Arc<StateVersion>, StateUnavailable> {
    let epoch = self.epoch_for_state(selector)?;
    Ok(Arc::clone(&epoch.state().version))
  }

  fn state_source(&self, selector: StateSelector) -> Result<StateSource<'_>, StateSelectionError> {
    let epoch = self.state_epoch_selector(selector)?;
    Ok(self.state_epoch_source(epoch)?)
  }

  fn state_epoch_source(&self, epoch: EpochSelector) -> Result<StateSource<'_>, StateUnavailable> {
    let height = self.epoch_height(epoch);
    if let Some(client) = self.reset_state.initial_view.record().fork_client()
      && height < client.base().epoch_height
    {
      return Ok(StateSource::Fork {
        client,
        epoch_height: height,
      });
    }
    Ok(StateSource::Local(self.epoch_for_state(epoch)?))
  }

  fn state_epoch_selector(
    &self,
    selector: StateSelector,
  ) -> Result<EpochSelector, StateSelectionError> {
    Ok(match selector {
      StateSelector::Epoch(epoch) => epoch,
      StateSelector::Hash {
        hash,
        require_pivot,
      } => EpochSelector::Number(self.state_epoch_by_hash(hash, require_pivot)?),
    })
  }

  /// Simulation requires an executable local version, including the funded Fork Base.
  /// The earlier remote scalar-query prefix cannot supply this execution state.
  pub(in crate::runtime) fn epoch_for_simulation(
    &self,
    selector: StateSelector,
  ) -> Result<&EpochExecutionView, StateSelectionError> {
    Ok(self.epoch_for_state(self.state_epoch_selector(selector)?)?)
  }

  fn state_epoch_by_hash(
    &self,
    hash: H256,
    require_pivot: bool,
  ) -> Result<BlockHeight, StateSelectionError> {
    let initial = self.reset_state.initial_view.record();
    if hash == initial.epoch_id() {
      return Ok(initial.epoch_height());
    }
    if let Some(block) = self.runtime_state.history.mined_block_by_hash(&hash) {
      if require_pivot && block.epoch_id() != hash {
        return Err(StateSelectionError::UnknownBlock(hash));
      }
      return Ok(block.epoch_height());
    }
    if self.runtime_state.graph.block(&hash).is_some() {
      return Err(StateSelectionError::UnknownBlock(hash));
    }
    if let Some(client) = initial.fork_client()
      && let Some(height) = client.history_epoch_by_hash(hash, require_pivot)?
    {
      return Ok(height);
    }
    Err(StateSelectionError::UnknownBlock(hash))
  }

  pub(super) fn epoch_for_state(
    &self,
    selector: EpochSelector,
  ) -> Result<&EpochExecutionView, StateUnavailable> {
    let epoch_height = self.epoch_height(selector);
    let earliest = self.reset_state.initial_view.record().epoch_height();
    let latest_readable = match selector {
      EpochSelector::Confirmed | EpochSelector::Finalized | EpochSelector::Checkpoint => {
        self.runtime_state.history.optimistic_height()
      }
      EpochSelector::Number(_)
      | EpochSelector::Earliest
      | EpochSelector::LatestMined
      | EpochSelector::LatestState => self.runtime_state.history.latest_state_height(),
    };

    if epoch_height < earliest || epoch_height > latest_readable {
      return Err(StateUnavailable { epoch_height });
    }

    let epoch = self
      .runtime_state
      .history
      .execution_view_at_height(epoch_height)
      .ok_or(StateUnavailable { epoch_height })?;

    Ok(epoch.as_ref())
  }
}
