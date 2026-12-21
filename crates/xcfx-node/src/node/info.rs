//! Owned instance information captured at an execution boundary.

use cfx_types::{Address, H256, Space, U256};
use primitives::{BlockNumber, block::BlockHeight};

use crate::{
  config::MiningMode,
  production_environment::ProductionEnvironment,
  runtime::{ChainInfo, CheckpointInfo, NodeLimits},
};
use xcfx_execution::chain_spec::ChainIds;
use xcfx_fork::base::ForkBase;

use super::Node;

/// Effective settings and chain positions, without startup secrets or remote endpoints.
/// Values are captured together on the execution thread and do not change afterwards.
/// All fields are owned metadata independent of block, receipt and state history.
pub struct NodeInfo {
  pub(crate) instance_id: H256,
  pub(crate) chain: ChainInfo,
  pub(crate) core_accounts: Vec<Address>,
  pub(crate) espace_accounts: Vec<Address>,
  pub(crate) fork: Option<ForkInfo>,
  pub(crate) mining: MiningMode,
  pub(crate) limits: NodeLimits,
  pub(crate) production: ProductionInfo,
  pub(crate) loaded_from_state_file: bool,
}

impl NodeInfo {
  /// Instance session identifier at the capture boundary.
  pub fn instance_id(&self) -> H256 {
    self.instance_id
  }

  /// Effective local identifiers, including explicit overrides in fork mode.
  pub fn chain_ids(&self) -> &ChainIds {
    self.chain.chain_ids()
  }

  /// Chain positions and identities captured by the same operation.
  pub fn chain(&self) -> &ChainInfo {
    &self.chain
  }

  /// Transactions retained in both Space pools, including queued transactions.
  pub fn pool_transaction_count(&self) -> usize {
    self.chain.pool_transactions()
  }

  /// Core accounts available when this information was captured.
  pub fn core_accounts(&self) -> &[Address] {
    &self.core_accounts
  }

  /// eSpace accounts available when this information was captured.
  pub fn espace_accounts(&self) -> &[Address] {
    &self.espace_accounts
  }

  /// Fixed remote baseline, if this instance was started in fork mode.
  pub fn fork(&self) -> Option<&ForkInfo> {
    self.fork.as_ref()
  }

  /// Block-production mode at the capture boundary.
  pub fn mining_mode(&self) -> MiningMode {
    self.mining
  }

  /// Capacity policies at the capture boundary.
  pub fn limits(&self) -> &NodeLimits {
    &self.limits
  }

  /// Current inputs for subsequent local block production.
  pub fn production(&self) -> &ProductionInfo {
    &self.production
  }

  /// Whether this instance started by loading an existing state file.
  pub fn loaded_from_state_file(&self) -> bool {
    self.loaded_from_state_file
  }
}

/// Current production inputs captured independently of the mutable environment.
/// These settings describe subsequent blocks rather than an already prepared Header.
pub struct ProductionInfo {
  time_offset: i128,
  next_block_timestamp: Option<u64>,
  block_timestamp_interval: Option<u64>,
  author: Address,
  block_gas_target: u64,
  difficulty: U256,
}

impl ProductionInfo {
  /// Signed offset applied to the wall clock, in seconds.
  pub fn time_offset(&self) -> i128 {
    self.time_offset
  }

  /// One-shot timestamp override, in Unix seconds, if configured.
  pub fn next_block_timestamp(&self) -> Option<u64> {
    self.next_block_timestamp
  }

  /// Fixed increment between block timestamps, in seconds, if configured.
  pub fn block_timestamp_interval(&self) -> Option<u64> {
    self.block_timestamp_interval
  }

  /// Shared 20-byte Header author used by both Space VMs.
  pub fn author(&self) -> Address {
    self.author
  }

  /// Gas target used when preparing subsequent blocks, before protocol adjustment.
  pub fn block_gas_target(&self) -> u64 {
    self.block_gas_target
  }

  /// Difficulty configured for subsequent local blocks.
  pub fn difficulty(&self) -> U256 {
    self.difficulty
  }
}

impl From<ProductionEnvironment> for ProductionInfo {
  fn from(environment: ProductionEnvironment) -> Self {
    Self {
      time_offset: environment.time_offset(),
      next_block_timestamp: environment.next_block_timestamp(),
      block_timestamp_interval: environment.block_timestamp_interval(),
      author: environment.author(),
      block_gas_target: environment.block_gas_target(),
      difficulty: environment.difficulty(),
    }
  }
}

/// A session's mined head and available checkpoints, captured before later operations.
pub struct NodeMetadata {
  instance_id: H256,
  chain: ChainInfo,
  fork: Option<ForkInfo>,
  snapshots: Vec<CheckpointInfo>,
}

impl NodeMetadata {
  /// Instance session identifier at the capture boundary.
  pub fn instance_id(&self) -> H256 {
    self.instance_id
  }

  /// Chain positions and identities captured at the same boundary.
  pub fn chain(&self) -> &ChainInfo {
    &self.chain
  }

  /// Fixed remote baseline, if this instance is in fork mode.
  pub fn fork(&self) -> Option<&ForkInfo> {
    self.fork.as_ref()
  }

  /// Live checkpoints available at the capture boundary.
  pub fn snapshots(&self) -> &[CheckpointInfo] {
    &self.snapshots
  }
}

/// The fixed remote baseline and its source identity, without endpoint credentials.
pub struct ForkInfo {
  pub(crate) chain_ids: ChainIds,
  pub(crate) genesis_hash: H256,
  pub(crate) epoch_height: BlockHeight,
  pub(crate) pivot_hash: H256,
  pub(crate) core_block_number: BlockNumber,
}

impl ForkInfo {
  /// Source identifiers before any local overrides.
  pub fn chain_ids(&self) -> &ChainIds {
    &self.chain_ids
  }

  /// Genesis hash identifying the source network.
  pub fn genesis_hash(&self) -> H256 {
    self.genesis_hash
  }

  /// Epoch height of the fixed remote baseline.
  pub fn epoch_height(&self) -> BlockHeight {
    self.epoch_height
  }

  /// Pivot hash of the fixed remote baseline.
  pub fn pivot_hash(&self) -> H256 {
    self.pivot_hash
  }

  /// Source Core block number of the baseline pivot.
  pub fn core_block_number(&self) -> BlockNumber {
    self.core_block_number
  }
}

impl From<&ForkBase> for ForkInfo {
  fn from(base: &ForkBase) -> Self {
    Self {
      chain_ids: super::source_chain_ids(base.anchor.network),
      genesis_hash: base.anchor.network.genesis_hash,
      epoch_height: base.anchor.epoch_height,
      pivot_hash: base.anchor.pivot_hash,
      core_block_number: base.anchor.pivot_block_number,
    }
  }
}

impl Node {
  pub(super) fn info(&self, mining: MiningMode) -> NodeInfo {
    let runtime = self.runtime();
    NodeInfo {
      instance_id: self.instance_id,
      chain: runtime.chain_info(),
      core_accounts: runtime.accounts(Space::Native).collect(),
      espace_accounts: runtime.accounts(Space::Ethereum).collect(),
      fork: runtime.fork_base().map(ForkInfo::from),
      mining,
      limits: runtime.limits(),
      production: runtime.production_environment().into(),
      loaded_from_state_file: runtime.loaded_from_state_file(),
    }
  }

  pub(super) fn metadata(&self) -> NodeMetadata {
    let runtime = self.runtime();
    NodeMetadata {
      instance_id: self.instance_id,
      chain: runtime.chain_info(),
      fork: runtime.fork_base().map(ForkInfo::from),
      snapshots: runtime.checkpoints().collect(),
    }
  }
}
