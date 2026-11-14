//! Owned instance information captured at an execution boundary.

use cfx_types::{Address, H256, Space};
use primitives::{BlockNumber, block::BlockHeight};

use crate::{
  config::MiningMode,
  fork::{ForkBase, NetworkIdentity},
  production_environment::ProductionEnvironment,
  runtime::{ChainStatus, CheckpointInfo, RuntimeLimits},
};

use super::Node;

/// Effective settings and chain positions, without startup secrets or remote endpoints.
pub(crate) struct NodeInfo {
  pub(crate) instance_id: H256,
  pub(crate) chain: ChainStatus,
  pub(crate) core_accounts: Vec<Address>,
  pub(crate) espace_accounts: Vec<Address>,
  pub(crate) fork: Option<ForkInfo>,
  pub(crate) mining: MiningMode,
  pub(crate) limits: RuntimeLimits,
  pub(crate) environment: ProductionEnvironment,
}

/// A session's mined head and available checkpoints, captured before later operations.
pub(crate) struct NodeMetadata {
  pub(crate) instance_id: H256,
  pub(crate) chain: ChainStatus,
  pub(crate) fork: Option<ForkInfo>,
  pub(crate) snapshots: Vec<CheckpointInfo>,
}

pub(crate) struct ForkInfo {
  pub(crate) network: NetworkIdentity,
  pub(crate) epoch_height: BlockHeight,
  pub(crate) pivot_hash: H256,
  pub(crate) core_block_number: BlockNumber,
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
