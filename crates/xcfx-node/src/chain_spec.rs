use cfx_executor::{
  machine::{Machine, VmFactory},
  spec::{CommonParams, TransitionsBlockNumber, TransitionsEpochHeight},
};
use cfx_internal_common::ChainIdParamsInner;
use cfx_parameters::consensus_internal::{
  INITIAL_1559_CORE_BASE_PRICE, INITIAL_1559_ETH_BASE_PRICE, INITIAL_BASE_MINING_REWARD_IN_UCFX,
  MINING_REWARD_TANZANITE_IN_UCFX,
};
use cfx_types::{AllChainID, SpaceMap, U256};
use diem_types::term_state::pos_state_config::PosStateConfig;
use primitives::block::BlockHeight;
use std::{collections::BTreeMap, sync::Arc};

/// Chain and address-network identifiers for a source or local instance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChainIds {
  /// Core transaction chain ID.
  pub chain_id: u32,
  /// eSpace transaction chain ID.
  pub espace_chain_id: u32,
  /// Core address-network ID.
  pub network_id: u64,
}

impl Default for ChainIds {
  fn default() -> Self {
    let chain_id = 201_029;
    Self {
      chain_id,
      espace_chain_id: 31_337,
      network_id: u64::from(chain_id),
    }
  }
}

const MAINNET_CORE_CHAIN_ID: u32 = 1029;
const MAINNET_ESPACE_CHAIN_ID: u32 = 1030;
const TESTNET_CORE_CHAIN_ID: u32 = 1;
const TESTNET_ESPACE_CHAIN_ID: u32 = 71;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ExecutionSchedule {
  Latest,
  Mainnet,
  Testnet,
}

impl ExecutionSchedule {
  fn for_source_network(source: ChainIds) -> Self {
    match (source.chain_id, source.espace_chain_id) {
      (MAINNET_CORE_CHAIN_ID, MAINNET_ESPACE_CHAIN_ID) => Self::Mainnet,
      (TESTNET_CORE_CHAIN_ID, TESTNET_ESPACE_CHAIN_ID) => Self::Testnet,
      _ => Self::Latest,
    }
  }

  fn transitions(self) -> (TransitionsBlockNumber, TransitionsEpochHeight) {
    match self {
      Self::Latest => (
        TransitionsBlockNumber::default(),
        TransitionsEpochHeight {
          // Upstream defaults all transitions to zero, including this test-only override.
          align_evm: u64::MAX,
          ..Default::default()
        },
      ),
      Self::Mainnet => (
        TransitionsBlockNumber {
          cip43a: 92_060_600,
          cip43b: 92_751_800,
          cip62: 7_600_000,
          cip64: 92_060_600,
          cip71: 92_060_600,
          cip78a: 92_060_600,
          cip78b: 92_060_600,
          cip90b: 92_060_600,
          cip92: 92_060_600,
          cip94n: 133_800_000,
          cip97: 133_800_000,
          cip98: 133_800_000,
          cip105: 133_800_000,
          cip107: 188_900_000,
          cip118: 188_900_000,
          cip119: 188_900_000,
          cip131: 247_480_000,
          cip132: 247_480_000,
          cip133b: 247_480_000,
          cip137: 247_480_000,
          cip144: 247_480_000,
          cip145: 247_480_000,
          cancun_opcodes: 247_480_000,
          cip_sigma_fix: 137_740_000,
        },
        TransitionsEpochHeight {
          cip40: 3_615_000,
          cip76: 36_935_000,
          cip86: 36_935_000,
          cip90a: 36_935_000,
          cip94h: 56_800_000,
          cip112: 79_050_000,
          cip130: 101_900_000,
          cip133e: 101_900_000,
          cip1559: 101_900_000,
          cip_c2_fix: 118_580_000,
          cip150: 129_680_000,
          cip151: 129_680_000,
          cip152: 129_680_000,
          cip154: 129_680_000,
          cip645: 129_680_000,
          cip7702: 129_680_000,
          eip2537: 129_680_000,
          eip2935: 129_680_000,
          eip7623: 129_680_000,
          cip145_fix: 129_680_000,
          cip166: 155_140_000,
          cip167: 155_140_000,
          cip172: 155_140_000,
          cip174: 155_140_000,
          cip175: 155_140_000,
          cip176: 155_140_000,
          cip_hn_fix: 155_140_000,
          align_evm: u64::MAX,
        },
      ),
      Self::Testnet => (
        TransitionsBlockNumber {
          cip43a: 68_845_000,
          cip43b: 69_245_000,
          cip62: 5_940_000,
          cip64: 68_845_000,
          cip71: 68_845_000,
          cip78a: 68_845_000,
          cip78b: 77_340_000,
          cip90b: 77_340_000,
          cip92: 77_340_000,
          cip94n: 112_400_000,
          cip97: 112_400_000,
          cip98: 112_400_000,
          cip105: 122_700_000,
          cip107: 167_000_000,
          cip118: 171_570_000,
          cip119: 171_570_000,
          cip131: 226_570_000,
          cip132: 226_570_000,
          cip133b: 226_570_000,
          cip137: 226_570_000,
          cip144: 226_570_000,
          cip145: 226_570_000,
          cancun_opcodes: 226_570_000,
          cip_sigma_fix: 125_360_000,
        },
        TransitionsEpochHeight {
          cip40: 4_990_000,
          cip76: 55_095_000,
          cip86: 55_095_000,
          cip90a: 61_465_000,
          cip94h: 88_100_000,
          cip112: 129_100_000,
          cip130: 175_600_000,
          cip133e: 175_600_000,
          cip1559: 175_600_000,
          cip_c2_fix: 208_160_000,
          cip150: 223_340_000,
          cip151: 223_340_000,
          cip152: 223_340_000,
          cip154: 223_340_000,
          cip645: 223_340_000,
          cip7702: 223_340_000,
          eip2537: 223_340_000,
          eip2935: 223_340_000,
          eip7623: 223_340_000,
          cip145_fix: 229_140_000,
          cip166: 259_240_000,
          cip167: 259_240_000,
          cip172: 259_240_000,
          cip174: 259_240_000,
          cip175: 259_240_000,
          cip176: 259_240_000,
          cip_hn_fix: 259_240_000,
          align_evm: u64::MAX,
        },
      ),
    }
  }
}

/// Protocol rules shared by genesis and runtime execution.
pub(crate) struct ChainSpec {
  schedule: ExecutionSchedule,
  machine: Arc<Machine>,
  pos_state_config: PosStateConfig,
}

impl ChainSpec {
  /// Uses execution parameters with protocol upgrades active from Genesis.
  /// PoS view upgrades remain unscheduled; each instance owns its chain-ID lock.
  pub(crate) fn new(ids: ChainIds) -> Self {
    Self::with_schedule(ids, ExecutionSchedule::Latest)
  }

  /// Selects the official Mainnet or Testnet upgrade schedule when forking
  /// those networks, and falls back to all-active Genesis rules otherwise.
  pub(crate) fn for_fork(ids: ChainIds, source_ids: ChainIds) -> Self {
    Self::with_schedule(ids, ExecutionSchedule::for_source_network(source_ids))
  }

  fn with_schedule(ids: ChainIds, schedule: ExecutionSchedule) -> Self {
    let (transition_numbers, transition_heights) = schedule.transitions();
    let base_block_rewards = match schedule {
      ExecutionSchedule::Latest => {
        BTreeMap::from([(0, U256::from(MINING_REWARD_TANZANITE_IN_UCFX))])
      }
      ExecutionSchedule::Mainnet | ExecutionSchedule::Testnet => BTreeMap::from([
        (0, U256::from(INITIAL_BASE_MINING_REWARD_IN_UCFX)),
        (
          transition_heights.cip40,
          U256::from(MINING_REWARD_TANZANITE_IN_UCFX),
        ),
      ]),
    };

    let params = CommonParams {
      network_id: ids.network_id,
      chain_id: ChainIdParamsInner::new_simple(AllChainID::new(ids.chain_id, ids.espace_chain_id)),
      base_block_rewards,
      min_base_price: SpaceMap::new(
        U256::from(INITIAL_1559_CORE_BASE_PRICE),
        U256::from(INITIAL_1559_ETH_BASE_PRICE),
      ),
      transition_numbers,
      transition_heights,
      ..Default::default()
    };

    Self {
      schedule,
      machine: Arc::new(Machine::new_with_builtin(params, VmFactory::new(32 * 1024))),
      pos_state_config: PosStateConfig::default(),
    }
  }

  pub(crate) fn machine(&self) -> &Arc<Machine> {
    &self.machine
  }

  pub(crate) fn pos_state_config(&self) -> &PosStateConfig {
    &self.pos_state_config
  }

  /// Returns the block header `custom` prefix for `height`.
  ///
  /// Upstream's `CommonParams::custom_prefix` embeds Mainnet header version
  /// constants (`[4]` after CIP-1559), while official Testnet uses `[7]`.
  pub(crate) fn custom_prefix(&self, height: BlockHeight) -> Vec<Vec<u8>> {
    let params = self.machine.params();
    if self.schedule == ExecutionSchedule::Testnet && height >= params.transition_heights.cip1559 {
      return vec![vec![7]];
    }
    params.custom_prefix(height).unwrap_or_default()
  }
}
