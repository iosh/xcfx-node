//! Owned instance information captured at an execution boundary.

use cfx_types::{Address, H256, Space};
use primitives::{BlockNumber, block::BlockHeight};

use crate::{
  chain_spec::ChainIds,
  config::MiningMode,
  fork::{ForkBase, NetworkIdentity},
  production_environment::ProductionEnvironment,
  runtime::{ChainStatus, CheckpointInfo, RuntimeLimits},
};

use super::Node;

/// Effective settings and chain positions, without startup secrets or remote endpoints.
/// Values are captured together on the execution thread and do not change afterwards.
/// Retaining this value also retains its captured chain view.
pub struct NodeInfo {
  pub(crate) instance_id: H256,
  pub(crate) chain: ChainStatus,
  pub(crate) core_accounts: Vec<Address>,
  pub(crate) espace_accounts: Vec<Address>,
  pub(crate) fork: Option<ForkInfo>,
  pub(crate) mining: MiningMode,
  pub(crate) limits: RuntimeLimits,
  pub(crate) environment: ProductionEnvironment,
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
}

/// A session's mined head and available checkpoints, captured before later operations.
pub(crate) struct NodeMetadata {
  pub(crate) instance_id: H256,
  pub(crate) chain: ChainStatus,
  pub(crate) fork: Option<ForkInfo>,
  pub(crate) snapshots: Vec<CheckpointInfo>,
}

/// The fixed remote baseline and its source identity, without endpoint credentials.
pub struct ForkInfo {
  pub(crate) network: NetworkIdentity,
  pub(crate) epoch_height: BlockHeight,
  pub(crate) pivot_hash: H256,
  pub(crate) core_block_number: BlockNumber,
}

impl ForkInfo {
  /// Source identifiers before any local overrides.
  pub fn chain_ids(&self) -> &ChainIds {
    &self.network.chain_ids
  }

  /// Genesis hash identifying the source network.
  pub fn genesis_hash(&self) -> H256 {
    self.network.genesis_hash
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
      network: base.network,
      epoch_height: base.epoch_height,
      pivot_hash: base.pivot_hash,
      core_block_number: base.pivot_block_number,
    }
  }
}

impl Node {
  pub(super) fn info(&self, mining: MiningMode) -> NodeInfo {
    let runtime = self.runtime();
    NodeInfo {
      instance_id: self.instance_id,
      chain: runtime.chain_status(),
      core_accounts: runtime.accounts(Space::Native).collect(),
      espace_accounts: runtime.accounts(Space::Ethereum).collect(),
      fork: runtime.fork_base().map(ForkInfo::from),
      mining,
      limits: runtime.limits(),
      environment: runtime.production_environment(),
    }
  }

  pub(super) fn metadata(&self) -> NodeMetadata {
    let runtime = self.runtime();
    NodeMetadata {
      instance_id: self.instance_id,
      chain: runtime.chain_status(),
      fork: runtime.fork_base().map(ForkInfo::from),
      snapshots: runtime.checkpoints().collect(),
    }
  }
}
