//! Wire projections of information already captured on the execution thread.

use std::collections::BTreeMap;

use cfx_rpc_cfx_types::RpcAddress;
use cfx_types::{Address, H256, Space, SpaceMap, U64, U256};
use serde::Serialize;

use crate::{config::MiningMode, logs::network, node};
use xcfx_execution::chain_spec::ChainIds;

use super::super::{client_version, core::convert::address};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ChainChange {
  common_ancestor: EpochSummary,
  old_head: EpochSummary,
  new_head: EpochSummary,
  removed: Vec<EpochSummary>,
  added: Vec<EpochSummary>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EpochSummary {
  hash: H256,
  epoch_number: U256,
}

fn epoch_summary(view: &crate::chain::EpochRecord) -> EpochSummary {
  EpochSummary {
    hash: view.epoch_id(),
    epoch_number: U256::from(view.epoch_height()),
  }
}

pub(super) fn chain_change(change: &crate::runtime::ChainChange) -> ChainChange {
  let history = change.history();
  ChainChange {
    common_ancestor: epoch_summary(history.common_ancestor()),
    old_head: epoch_summary(history.old_head()),
    new_head: epoch_summary(history.new_head()),
    removed: history
      .removed()
      .iter()
      .map(|view| epoch_summary(view))
      .collect(),
    added: history
      .added()
      .iter()
      .map(|view| epoch_summary(view))
      .collect(),
  }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct NodeInfo {
  client_version: String,
  instance_id: H256,
  network_id: U64,
  chain_ids: SpaceMap<U64>,
  accounts: Accounts,
  chain: ChainInfo,
  fork: Option<ForkInfo>,
  mining: MiningInfo,
  limits: Limits,
  environment: Environment,
}

#[derive(Serialize)]
struct Accounts {
  core: Vec<RpcAddress>,
  espace: Vec<Address>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ChainInfo {
  best_hash: H256,
  epoch_number: U64,
  latest_state: U64,
  latest_confirmed: U64,
  latest_finalized: U64,
  latest_checkpoint: U64,
  core_block_number: U64,
  core_block_count: U64,
  timestamp: U64,
  pool_transactions: U64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ForkInfo {
  network_id: U64,
  chain_ids: SpaceMap<U64>,
  genesis_hash: H256,
  epoch_number: U64,
  pivot_hash: H256,
  core_block_number: U64,
}

#[derive(Serialize)]
#[serde(
  tag = "mode",
  rename_all = "camelCase",
  rename_all_fields = "camelCase"
)]
enum MiningInfo {
  Auto,
  Manual,
  Interval {
    interval_seconds: U64,
    interval_nanoseconds: U64,
  },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Limits {
  max_transactions: U64,
  max_state_controls: U64,
  state_history_limit: U64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Environment {
  time_offset: String,
  next_block_timestamp: Option<U64>,
  block_timestamp_interval: Option<U64>,
  core_author: RpcAddress,
  block_gas_target: U64,
  difficulty: U256,
}

pub(super) fn node_info(info: node::NodeInfo) -> NodeInfo {
  let ids = info.chain.chain_ids();
  let network = network(ids.network_id);
  let production = info.production;
  NodeInfo {
    client_version: client_version(),
    instance_id: info.instance_id,
    network_id: ids.network_id.into(),
    chain_ids: chain_ids(ids),
    accounts: Accounts {
      core: info
        .core_accounts
        .into_iter()
        .map(|account| address(account, network))
        .collect(),
      espace: info.espace_accounts,
    },
    chain: ChainInfo {
      best_hash: info.chain.best_hash(),
      epoch_number: info.chain.epoch_height().into(),
      latest_state: info.chain.latest_state().into(),
      latest_confirmed: info.chain.latest_confirmed().into(),
      latest_finalized: info.chain.latest_finalized().into(),
      latest_checkpoint: info.chain.latest_checkpoint().into(),
      core_block_number: info.chain.core_block_number().into(),
      core_block_count: info.chain.core_block_count().into(),
      timestamp: info.chain.timestamp().into(),
      pool_transactions: info.chain.pool_transactions().into(),
    },
    fork: info.fork.map(|fork| ForkInfo {
      network_id: fork.network.chain_ids.network_id.into(),
      chain_ids: chain_ids(&fork.network.chain_ids),
      genesis_hash: fork.network.genesis_hash,
      epoch_number: fork.epoch_height.into(),
      pivot_hash: fork.pivot_hash,
      core_block_number: fork.core_block_number.into(),
    }),
    mining: match info.mining {
      MiningMode::Auto => MiningInfo::Auto,
      MiningMode::Manual => MiningInfo::Manual,
      MiningMode::Interval(period) => MiningInfo::Interval {
        interval_seconds: period.as_secs().into(),
        interval_nanoseconds: period.subsec_nanos().into(),
      },
    },
    limits: Limits {
      max_transactions: info.limits.max_transactions().into(),
      max_state_controls: info.limits.max_state_controls().into(),
      state_history_limit: info
        .limits
        .state_history_limit()
        .map_or(0, |limit| limit.get())
        .into(),
    },
    environment: Environment {
      time_offset: production.time_offset().to_string(),
      next_block_timestamp: production.next_block_timestamp().map(Into::into),
      block_timestamp_interval: production.block_timestamp_interval().map(Into::into),
      core_author: address(production.author(), network),
      block_gas_target: production.block_gas_target().into(),
      difficulty: production.difficulty(),
    },
  }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Metadata {
  client_version: String,
  client_semver: Option<&'static str>,
  client_commit_sha: Option<&'static str>,
  chain_id: u64,
  instance_id: H256,
  latest_block_number: u64,
  latest_block_hash: H256,
  forked_network: Option<ForkedNetwork>,
  snapshots: BTreeMap<U256, (u64, H256)>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ForkedNetwork {
  chain_id: u64,
  fork_block_number: u64,
  fork_block_hash: H256,
}

pub(super) fn metadata(info: node::NodeMetadata, space: Space) -> Metadata {
  Metadata {
    client_version: client_version(),
    client_semver: Some(crate::build_info().version),
    client_commit_sha: None,
    chain_id: chain_id(info.chain.chain_ids(), space),
    instance_id: info.instance_id,
    latest_block_number: block_number(
      space,
      info.chain.epoch_height(),
      info.chain.core_block_number(),
    ),
    latest_block_hash: info.chain.best_hash(),
    forked_network: info.fork.map(|fork| ForkedNetwork {
      chain_id: chain_id(&fork.network.chain_ids, space),
      fork_block_number: block_number(space, fork.epoch_height, fork.core_block_number),
      fork_block_hash: fork.pivot_hash,
    }),
    snapshots: info
      .snapshots
      .into_iter()
      .map(|snapshot| {
        (
          snapshot.id.sequence().into(),
          (
            block_number(space, snapshot.epoch_height, snapshot.core_block_number),
            snapshot.hash,
          ),
        )
      })
      .collect(),
  }
}

fn chain_ids(ids: &ChainIds) -> SpaceMap<U64> {
  SpaceMap::new(ids.chain_id.into(), ids.espace_chain_id.into())
}

fn chain_id(ids: &ChainIds, space: Space) -> u64 {
  match space {
    Space::Native => u64::from(ids.chain_id),
    Space::Ethereum => u64::from(ids.espace_chain_id),
  }
}

fn block_number(space: Space, epoch_height: u64, core_block_number: u64) -> u64 {
  match space {
    Space::Native => core_block_number,
    Space::Ethereum => epoch_height,
  }
}
