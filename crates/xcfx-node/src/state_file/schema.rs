//! Versioned JSON fields and their canonical protocol encodings.

use std::{collections::HashSet, sync::Arc};

use cfx_parameters::genesis::GENESIS_ACCOUNT_ADDRESS;
use cfx_types::{Address, AddressWithSpace, H256, Space, U256};
use primitives::{
  Block, BlockHeader, BlockReceipts, Cip112TransitionHeight, Receipt, SignedTransaction,
  TransactionWithSignature,
};
use rlp::{Decodable, Encodable, Rlp};
use rustc_hex::{FromHex, ToHex};
use serde::{Deserialize, Serialize, de::Error};

use crate::{
  block_producer::{RuntimeBlock, local_header_digest},
  chain::EpochArtifacts,
  execution::DeferredStateValidity,
  production_environment::{ProductionEnvironment, RestoredProductionEnvironment},
  rewards::BlockReward,
  runtime::{EpochPosition, EpochPositionSource, EpochPositions},
  state_overlay::StateControl,
  transaction_pool::TransactionPoolCheckpoint,
};
use xcfx_execution::{
  chain_spec::{ChainIds, ChainSpec},
  runtime_transaction::{RuntimeTransaction, TransactionOrigin},
};
use xcfx_fork::base::ExecutionCommitment;

use super::{
  StateDumpError, StateLoadError,
  fork_codec::{ForkBaseFile, ForkCacheFile, ForkEpochChanges},
  mpt_codec::MptEntryFile,
};

pub(super) const FORMAT_VERSION: u32 = 1;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Version {
  pub(super) format_version: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct StateFile {
  pub(super) format_version: u32,
  pub(super) spec_fingerprint: H256,
  pub(super) mode: Mode,
  pub(super) chain_identity: ChainIdentity,
  pub(super) fork_base: Option<ForkBaseFile>,
  pub(super) epoch_positions: PositionsFile,
  pub(super) production_environment: EnvironmentFile,
  pub(super) epochs: Vec<EpochFile>,
  pub(super) detached_blocks: Vec<BlockFile>,
  pub(super) states: StatesFile,
  pub(super) state_overlay: Vec<ControlFile>,
  pub(super) transaction_pool: PoolFile,
  pub(super) fork_read_cache: Option<ForkCacheFile>,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Mode {
  Local,
  Fork,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum StatesFile {
  Mpt { entries: Vec<MptEntryFile> },
  Fork { entries: Vec<ForkEpochChanges> },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ChainIdentity {
  network_id: u64,
  core_chain_id: u32,
  espace_chain_id: u32,
}

impl From<ChainIds> for ChainIdentity {
  fn from(ids: ChainIds) -> Self {
    Self {
      network_id: ids.network_id,
      core_chain_id: ids.chain_id,
      espace_chain_id: ids.espace_chain_id,
    }
  }
}

impl From<&ChainIdentity> for ChainIds {
  fn from(ids: &ChainIdentity) -> Self {
    Self {
      network_id: ids.network_id,
      chain_id: ids.core_chain_id,
      espace_chain_id: ids.espace_chain_id,
    }
  }
}

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct HexBytes(pub(super) Vec<u8>);

impl Serialize for HexBytes {
  fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&format!("0x{}", self.0.as_slice().to_hex::<String>()))
  }
}

impl<'de> Deserialize<'de> for HexBytes {
  fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    let hex = String::deserialize(deserializer)?;
    let bytes = hex
      .strip_prefix("0x")
      .ok_or_else(|| D::Error::custom("missing hex prefix"))?
      .from_hex()
      .map_err(|_| D::Error::custom("invalid hex bytes"))?;
    Ok(Self(bytes))
  }
}

impl HexBytes {
  pub(super) fn encode(value: &impl Encodable) -> Self {
    Self(rlp::encode(value).to_vec())
  }

  pub(super) fn decode<T: Decodable + Encodable>(&self) -> Result<T, StateLoadError> {
    let value =
      rlp::decode::<T>(&self.0).map_err(|_| StateLoadError::Integrity("invalid protocol RLP"))?;
    if rlp::encode(&value).as_ref() != self.0.as_slice() {
      return Err(StateLoadError::Integrity("non-canonical protocol RLP"));
    }
    Ok(value)
  }
}

#[derive(Serialize, Deserialize)]
#[serde(
  tag = "kind",
  content = "body",
  rename_all = "camelCase",
  deny_unknown_fields
)]
pub(super) enum BlockFile {
  Standard(HexBytes),
  Local(LocalBlockFile),
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct LocalBlockFile {
  header: HexBytes,
  transactions: Vec<TransactionFile>,
}

impl BlockFile {
  pub(super) fn capture(block: &RuntimeBlock) -> Result<Self, StateDumpError> {
    match block.standard_block() {
      Some(block) => Ok(Self::Standard(HexBytes::encode(block))),
      None => Ok(Self::Local(LocalBlockFile {
        header: HexBytes::encode(block.header()),
        transactions: block
          .transactions()
          .iter()
          .map(TransactionFile::capture)
          .collect::<Result<_, _>>()?,
      })),
    }
  }

  pub(super) fn restore(
    self,
    transition: Cip112TransitionHeight,
    genesis: bool,
  ) -> Result<RuntimeBlock, StateLoadError> {
    let (mut header, transactions, standard) = match self {
      Self::Standard(raw) => {
        let block = Block::decode_with_cip112(&Rlp::new(&raw.0), transition)
          .map_err(|_| StateLoadError::Integrity("invalid block RLP"))?;
        if HexBytes::encode(&block) != raw {
          return Err(StateLoadError::Integrity("non-canonical block RLP"));
        }
        let mut transactions = Vec::with_capacity(block.transactions.len());
        let mut hashes = HashSet::new();
        for (index, decoded) in block.transactions.into_iter().enumerate() {
          let signed = decoded.transaction.clone();
          let restored = if genesis {
            if signed.space() != Space::Native || !hashes.insert(signed.hash()) {
              return Err(StateLoadError::Integrity("invalid genesis transaction"));
            }
            let sender = if index == 0 {
              Address::zero()
            } else {
              GENESIS_ACCOUNT_ADDRESS
            };
            RuntimeTransaction::from_system(Arc::new(SignedTransaction {
              transaction: signed,
              sender,
              public: None,
            }))
          } else {
            recover_signed(signed)?
          };
          transactions.push(restored);
        }
        (block.block_header, transactions, true)
      }
      Self::Local(_) if genesis => {
        return Err(StateLoadError::Integrity(
          "genesis requires a standard block",
        ));
      }
      Self::Local(local) => {
        let header = BlockHeader::decode_with_cip112(&Rlp::new(&local.header.0), transition)
          .map_err(|_| StateLoadError::Integrity("invalid block header RLP"))?;
        if HexBytes::encode(&header) != local.header {
          return Err(StateLoadError::Integrity("non-canonical block header RLP"));
        }
        let transactions = local
          .transactions
          .into_iter()
          .map(TransactionFile::restore)
          .collect::<Result<Vec<_>, _>>()?;
        if !transactions.iter().any(RuntimeTransaction::is_impersonated) {
          return Err(StateLoadError::Integrity(
            "local block is missing an impersonated transaction",
          ));
        }
        (header, transactions, false)
      }
    };
    header.pow_hash = Some(if genesis {
      H256::zero()
    } else {
      local_header_digest(&header)
    });
    RuntimeBlock::from_restored(header, transactions, standard).map_err(StateLoadError::Integrity)
  }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum TransactionFile {
  Signed { raw: HexBytes },
  Impersonated { unsigned: HexBytes, sender: Address },
}

fn recover_signed(
  transaction: TransactionWithSignature,
) -> Result<RuntimeTransaction, StateLoadError> {
  if transaction.is_unsigned() || !transaction.is_canonical_rlp() {
    return Err(StateLoadError::Integrity("invalid signed transaction"));
  }
  transaction
    .check_y_parity()
    .and_then(|_| transaction.check_low_s())
    .map_err(|_| StateLoadError::Integrity("invalid transaction signature"))?;
  let public = transaction
    .recover_public()
    .map_err(|_| StateLoadError::Integrity("could not recover transaction sender"))?;
  Ok(RuntimeTransaction::from_recovered_signature(
    SignedTransaction::new(public, transaction),
  ))
}

impl TransactionFile {
  fn capture(transaction: &RuntimeTransaction) -> Result<Self, StateDumpError> {
    match transaction.origin() {
      TransactionOrigin::Signed => Ok(Self::Signed {
        raw: HexBytes(transaction.query_raw()),
      }),
      TransactionOrigin::Impersonated => Ok(Self::Impersonated {
        unsigned: HexBytes::encode(&TransactionWithSignature::new_unsigned(
          transaction.transaction().clone(),
        )),
        sender: transaction.sender(),
      }),
      TransactionOrigin::System => Err(StateDumpError::Capture(
        "system transaction outside genesis",
      )),
    }
  }

  pub(super) fn restore(self) -> Result<RuntimeTransaction, StateLoadError> {
    match self {
      Self::Signed { raw } => {
        let transaction = TransactionWithSignature::from_raw(&raw.0)
          .map_err(|_| StateLoadError::Integrity("invalid signed transaction RLP"))?;
        recover_signed(transaction)
      }
      Self::Impersonated { unsigned, sender } => {
        let transaction: TransactionWithSignature = unsigned.decode()?;
        if !transaction.is_unsigned() {
          return Err(StateLoadError::Integrity(
            "impersonated transaction must be unsigned",
          ));
        }
        Ok(RuntimeTransaction::from_impersonated(
          transaction.unsigned.clone(),
          sender,
        ))
      }
    }
  }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum EpochFile {
  Executed(ExecutedEpochFile),
  ForkBase { height: u64 },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ExecutedEpochFile {
  pub(super) start_block_number: u64,
  pub(super) ordered_blocks: Vec<ExecutedBlockFile>,
  pub(super) skipped_blocks: Vec<BlockFile>,
  pub(super) commitment: CommitmentFile,
  pub(super) has_state_controls: bool,
  pub(super) deferred_state_valid: bool,
  pub(super) settled_reward: Option<Vec<RewardFile>>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ExecutedBlockFile {
  pub(super) block: BlockFile,
  pub(super) receipts: ReceiptsFile,
}

impl ExecutedEpochFile {
  pub(super) fn capture(
    artifacts: &EpochArtifacts,
    validity: DeferredStateValidity,
  ) -> Result<Self, StateDumpError> {
    let ordered_blocks = artifacts
      .ordered_blocks()
      .iter()
      .map(|block| {
        let receipts = block.block_receipts().ok_or(StateDumpError::Capture(
          "an executed block is missing receipts",
        ))?;
        Ok(ExecutedBlockFile {
          block: BlockFile::capture(block.runtime_block())?,
          receipts: ReceiptsFile::from(receipts),
        })
      })
      .collect::<Result<_, StateDumpError>>()?;
    Ok(Self {
      start_block_number: artifacts.start_block_number(),
      ordered_blocks,
      skipped_blocks: artifacts
        .skipped_blocks()
        .iter()
        .map(|block| BlockFile::capture(block.runtime_block()))
        .collect::<Result<_, _>>()?,
      commitment: CommitmentFile::from(artifacts.commitment()),
      has_state_controls: artifacts.has_state_controls(),
      deferred_state_valid: validity == DeferredStateValidity::Valid,
      settled_reward: artifacts
        .settled_reward()
        .map(|reward| reward.blocks().iter().map(RewardFile::from).collect()),
    })
  }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ReceiptsFile {
  block_number: u64,
  secondary_reward: U256,
  tx_execution_error_messages: Vec<String>,
  receipts: Vec<HexBytes>,
}

impl From<&BlockReceipts> for ReceiptsFile {
  fn from(receipts: &BlockReceipts) -> Self {
    Self {
      block_number: receipts.block_number,
      secondary_reward: receipts.secondary_reward,
      tx_execution_error_messages: receipts.tx_execution_error_messages.clone(),
      receipts: receipts.receipts.iter().map(HexBytes::encode).collect(),
    }
  }
}

impl ReceiptsFile {
  pub(super) fn restore(self) -> Result<BlockReceipts, StateLoadError> {
    let receipts = self
      .receipts
      .iter()
      .map(HexBytes::decode::<Receipt>)
      .collect::<Result<_, _>>()?;
    Ok(BlockReceipts {
      block_number: self.block_number,
      secondary_reward: self.secondary_reward,
      tx_execution_error_messages: self.tx_execution_error_messages,
      receipts,
    })
  }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct CommitmentFile {
  state_root: Option<H256>,
  receipts_root: H256,
  logs_bloom_hash: H256,
}

impl From<&ExecutionCommitment> for CommitmentFile {
  fn from(value: &ExecutionCommitment) -> Self {
    Self {
      state_root: value.state_root,
      receipts_root: value.receipts_root,
      logs_bloom_hash: value.logs_bloom_hash,
    }
  }
}

impl From<CommitmentFile> for ExecutionCommitment {
  fn from(value: CommitmentFile) -> Self {
    Self {
      state_root: value.state_root,
      receipts_root: value.receipts_root,
      logs_bloom_hash: value.logs_bloom_hash,
    }
  }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RewardFile {
  hash: H256,
  author: Address,
  total_reward: U256,
  base_reward: U256,
  tx_fee: U256,
}

impl From<&BlockReward> for RewardFile {
  fn from(reward: &BlockReward) -> Self {
    Self {
      hash: reward.hash,
      author: reward.author,
      total_reward: reward.total_reward,
      base_reward: reward.base_reward,
      tx_fee: reward.tx_fee,
    }
  }
}

impl From<RewardFile> for BlockReward {
  fn from(reward: RewardFile) -> Self {
    Self {
      hash: reward.hash,
      author: reward.author,
      total_reward: reward.total_reward,
      base_reward: reward.base_reward,
      tx_fee: reward.tx_fee,
    }
  }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct PositionsFile {
  confirmed: PositionFile,
  finalized: PositionFile,
  checkpoint: PositionFile,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PositionFile {
  height: u64,
  source: PositionSource,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum PositionSource {
  Genesis,
  Fork,
  Local,
}

impl From<EpochPositions> for PositionsFile {
  fn from(positions: EpochPositions) -> Self {
    let position = |value: EpochPosition| PositionFile {
      height: value.height,
      source: match value.source {
        EpochPositionSource::Genesis => PositionSource::Genesis,
        EpochPositionSource::Fork => PositionSource::Fork,
        EpochPositionSource::Local => PositionSource::Local,
      },
    };
    Self {
      confirmed: position(positions.confirmed),
      finalized: position(positions.finalized),
      checkpoint: position(positions.checkpoint),
    }
  }
}

impl From<PositionsFile> for EpochPositions {
  fn from(positions: PositionsFile) -> Self {
    let position = |value: PositionFile| EpochPosition {
      height: value.height,
      source: match value.source {
        PositionSource::Genesis => EpochPositionSource::Genesis,
        PositionSource::Fork => EpochPositionSource::Fork,
        PositionSource::Local => EpochPositionSource::Local,
      },
    };
    Self {
      confirmed: position(positions.confirmed),
      finalized: position(positions.finalized),
      checkpoint: position(positions.checkpoint),
    }
  }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct EnvironmentFile {
  time_offset: String,
  next_block_timestamp: Option<u64>,
  block_timestamp_interval: Option<u64>,
  author: Address,
  block_gas_target: u64,
  difficulty: U256,
}

impl From<ProductionEnvironment> for EnvironmentFile {
  fn from(env: ProductionEnvironment) -> Self {
    Self {
      time_offset: env.time_offset().to_string(),
      next_block_timestamp: env.next_block_timestamp(),
      block_timestamp_interval: env.block_timestamp_interval(),
      author: env.author(),
      block_gas_target: env.block_gas_target(),
      difficulty: env.difficulty(),
    }
  }
}

impl EnvironmentFile {
  pub(super) fn restore(
    self,
    parent_timestamp: u64,
  ) -> Result<ProductionEnvironment, StateLoadError> {
    let offset = self
      .time_offset
      .parse::<i128>()
      .map_err(|_| StateLoadError::Integrity("invalid time offset"))?;
    let env = ProductionEnvironment::from_restored(RestoredProductionEnvironment {
      time_offset: offset,
      next_block_timestamp: self.next_block_timestamp,
      block_timestamp_interval: self.block_timestamp_interval,
      author: self.author,
      block_gas_target: self.block_gas_target,
      difficulty: self.difficulty,
    })
    .map_err(|_| StateLoadError::Integrity("invalid block difficulty"))?;
    env
      .validate_next_block_timestamp(parent_timestamp)
      .map_err(|_| StateLoadError::Integrity("invalid next block timestamp"))?;
    Ok(env)
  }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct AddressFile {
  pub(super) address: Address,
  pub(super) space: Space,
}

impl From<AddressWithSpace> for AddressFile {
  fn from(value: AddressWithSpace) -> Self {
    Self {
      address: value.address,
      space: value.space,
    }
  }
}

impl From<AddressFile> for AddressWithSpace {
  fn from(value: AddressFile) -> Self {
    Self {
      address: value.address,
      space: value.space,
    }
  }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum ControlFile {
  Transfer {
    from: AddressFile,
    to: AddressFile,
    amount: U256,
  },
  Mint {
    to: AddressFile,
    amount: U256,
  },
  Burn {
    from: AddressFile,
    amount: U256,
  },
  SetBalance {
    address: AddressFile,
    balance: U256,
  },
  SetNonce {
    address: AddressFile,
    nonce: U256,
  },
  SetEspaceCode {
    address: Address,
    code: HexBytes,
  },
  SetEspaceStorage {
    address: Address,
    slot: H256,
    value: U256,
  },
}

impl From<&StateControl> for ControlFile {
  fn from(control: &StateControl) -> Self {
    match control {
      StateControl::Transfer { from, to, amount } => Self::Transfer {
        from: (*from).into(),
        to: (*to).into(),
        amount: *amount,
      },
      StateControl::Mint { to, amount } => Self::Mint {
        to: (*to).into(),
        amount: *amount,
      },
      StateControl::Burn { from, amount } => Self::Burn {
        from: (*from).into(),
        amount: *amount,
      },
      StateControl::SetBalance { address, balance } => Self::SetBalance {
        address: (*address).into(),
        balance: *balance,
      },
      StateControl::SetNonce { address, nonce } => Self::SetNonce {
        address: (*address).into(),
        nonce: *nonce,
      },
      StateControl::SetEspaceCode { address, code } => Self::SetEspaceCode {
        address: *address,
        code: HexBytes(code.as_ref().clone()),
      },
      StateControl::SetEspaceStorage {
        address,
        slot,
        value,
      } => Self::SetEspaceStorage {
        address: *address,
        slot: *slot,
        value: *value,
      },
    }
  }
}

impl From<ControlFile> for StateControl {
  fn from(control: ControlFile) -> Self {
    match control {
      ControlFile::Transfer { from, to, amount } => Self::Transfer {
        from: from.into(),
        to: to.into(),
        amount,
      },
      ControlFile::Mint { to, amount } => Self::Mint {
        to: to.into(),
        amount,
      },
      ControlFile::Burn { from, amount } => Self::Burn {
        from: from.into(),
        amount,
      },
      ControlFile::SetBalance { address, balance } => Self::SetBalance {
        address: address.into(),
        balance,
      },
      ControlFile::SetNonce { address, nonce } => Self::SetNonce {
        address: address.into(),
        nonce,
      },
      ControlFile::SetEspaceCode { address, code } => Self::SetEspaceCode {
        address,
        code: Arc::new(code.0),
      },
      ControlFile::SetEspaceStorage {
        address,
        slot,
        value,
      } => Self::SetEspaceStorage {
        address,
        slot,
        value,
      },
    }
  }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct PoolFile {
  pub(super) next_arrival_sequence: u64,
  pub(super) entries: Vec<PoolEntryFile>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct PoolEntryFile {
  pub(super) transaction: TransactionFile,
  pub(super) arrival_sequence: u64,
}

impl PoolFile {
  pub(super) fn capture(pool: &TransactionPoolCheckpoint) -> Result<Self, StateDumpError> {
    let mut entries = pool
      .transactions()
      .iter()
      .map(|entry| {
        Ok(PoolEntryFile {
          transaction: TransactionFile::capture(entry.transaction())?,
          arrival_sequence: entry.arrival_sequence(),
        })
      })
      .collect::<Result<Vec<_>, StateDumpError>>()?;
    entries.sort_unstable_by_key(|entry| entry.arrival_sequence);
    Ok(Self {
      next_arrival_sequence: pool.next_arrival_sequence(),
      entries,
    })
  }
}

pub(super) fn fingerprint(spec: &ChainSpec) -> H256 {
  let params = spec.machine().params();
  // The ordered reward schedule and fixed transition settings contain no run-local state.
  let rules = format!(
    "xcfx-node/execution/v1|{}|{}|{}|{:?}|{}|{}|{}|{}|{}|{}|{:?}|{:?}|{:?}",
    params.min_gas_limit,
    params.gas_limit_bound_divisor,
    params.max_transaction_size,
    params.base_block_rewards,
    params.anticone_penalty_ratio,
    params.evm_transaction_block_ratio,
    params.evm_transaction_gas_ratio,
    params.params_dao_vote_period,
    params.min_base_price.in_space(Space::Native),
    params.min_base_price.in_space(Space::Ethereum),
    params.transition_numbers,
    params.transition_heights,
    crate::pos::default_pos_state_config(),
  );
  keccak_hash::keccak(rules.as_bytes())
}
