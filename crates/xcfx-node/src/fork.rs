//! Fixed remote baselines and shared reads for local fork execution.

mod cache;
mod client;
mod history;
mod rpc;
mod service;
mod state_value;
mod storage_points;

#[cfg(test)]
pub(crate) mod tests;

pub(crate) use state_value::StateValue;

pub use cache::ForkCacheConfig;
pub(crate) use cache::ForkReadCacheSnapshot;
pub(crate) use client::ForkClient;
pub(crate) use history::HistoryBlockId;
pub(crate) use rpc::ForkRpc;
pub(crate) use rpc::StateKey;
pub(crate) use service::{ForkReadTask, HiddenWhitelistRead, HiddenWhitelistReadCallback};

use history::{CoreStateQuery, EspaceStateQuery, HistoryQuery, HistoryResult};
use std::{fmt, num::NonZeroU64, sync::Arc};

use alloy_transport::TransportError;
use cfx_parameters::{
  RATIO_BASE_TEN,
  block::{CIP1559_CORE_TRANSACTION_GAS_RATIO, CIP1559_ESPACE_TRANSACTION_GAS_RATIO},
  consensus::ERA_DEFAULT_EPOCH_COUNT,
};
use cfx_rpc_cfx_types::{Block as CoreBlock, EpochNumber, Receipt};
use cfx_types::{Address, H256, SpaceMap, U256, U512};
use diem_types::block_info::PivotBlockDecision;
use primitives::{BlockNumber, block::BlockHeight, pos::PosBlockId};
use thiserror::Error;

use crate::{chain_spec::ChainIds, rpc_client::ConfluxRpcClient};

/// Source identity retained independently of local execution overrides.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct NetworkIdentity {
  pub(crate) chain_ids: ChainIds,
  pub(crate) genesis_hash: H256,
}

/// Selects the remote epoch used to establish a fixed fork baseline.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForkEpoch {
  /// Resolve the source's latest executed epoch once at startup.
  LatestState,
  /// Load the specified source epoch.
  Number(BlockHeight),
}

/// A remote pivot and the parent inputs needed to extend it locally.
#[derive(Debug)]
pub(crate) struct ForkBase {
  /// Original status positions, before clamping to the selected fork epoch.
  pub(crate) latest_confirmed: BlockHeight,
  pub(crate) latest_finalized: BlockHeight,
  pub(crate) latest_checkpoint: BlockHeight,
  pub(crate) network: NetworkIdentity,
  /// Source network's Core epochs per consensus era, used to align checkpoints.
  /// Defaults to Conflux's standard era length (`20000`) unless overridden.
  /// Loading verifies that the remote checkpoint is aligned with this length.
  pub(crate) era_epoch_count: NonZeroU64,
  pub(crate) epoch_height: BlockHeight,
  pub(crate) pivot_hash: H256,
  /// Core counts all ordered blocks, so this can exceed the epoch height.
  pub(crate) pivot_block_number: BlockNumber,
  pub(crate) timestamp: u64,
  pub(crate) author: Address,
  /// The lower bound recovered from RPC, within one gas of the remote header.
  pub(crate) header_gas_limit: U256,
  pub(crate) base_price: Option<SpaceMap<U256>>,
  pub(crate) pos_reference: PosBlockId,
  pub(crate) pos_view: u64,
  pub(crate) pivot_decision: PivotBlockDecision,
}

impl ForkBase {
  /// Compares the pinned execution inputs independently of the source's advancing status.
  pub(crate) fn matches_anchor(&self, other: &Self) -> bool {
    self.network == other.network
      && self.era_epoch_count == other.era_epoch_count
      && self.epoch_height == other.epoch_height
      && self.pivot_hash == other.pivot_hash
      && self.pivot_block_number == other.pivot_block_number
      && self.timestamp == other.timestamp
      && self.author == other.author
      && self.header_gas_limit == other.header_gas_limit
      && self.base_price == other.base_price
      && self.pos_reference == other.pos_reference
      && self.pos_view == other.pos_view
      && self.pivot_decision == other.pivot_decision
  }
}

/// Remote epoch receipts in block execution order, tied to the queried pivot.
///
/// `receipts[i]` belongs to `block_hashes[i]`, including blocks with no receipts.
pub(crate) struct ForkEpochReceipts {
  pub(crate) pivot_hash: H256,
  pub(crate) block_hashes: Vec<H256>,
  pub(crate) receipts: Vec<Vec<Receipt>>,
}

/// Display and Debug omit raw RPC errors; the source retains the original cause.
#[derive(Clone, Error)]
pub(crate) enum ForkReadError {
  #[error("the state file lacks this remote data; supply Fork endpoints to read it")]
  OfflineUnavailable,
  #[error("remote RPC request failed")]
  Rpc(#[source] Arc<TransportError>),

  #[error("fork read service is closed")]
  Closed,

  #[error("fork read service stopped unexpectedly")]
  ServiceStopped,

  #[error("fork data unavailable: {0}")]
  Unavailable(&'static str),

  #[error("inconsistent fork response: {0}")]
  Inconsistent(&'static str),

  #[error("pivot chain assumption failed")]
  PivotAssumption,

  #[error("fork value exceeds the supported range: {0}")]
  OutOfRange(&'static str),

  #[error("unsupported fork read: {0}")]
  Unsupported(&'static str),
}

impl From<TransportError> for ForkReadError {
  fn from(error: TransportError) -> Self {
    Self::Rpc(Arc::new(error))
  }
}

impl fmt::Debug for ForkReadError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self, formatter)
  }
}

/// Display and Debug omit raw RPC errors; the source retains the original cause.
#[derive(Error)]
pub(crate) enum ForkLoadError {
  #[error("remote RPC request failed")]
  Rpc(#[from] TransportError),

  #[error("fork data unavailable: {0}")]
  Unavailable(String),

  #[error("required RPC field is missing: {0}")]
  MissingField(&'static str),

  #[error("RPC field {0} exceeds the supported integer range")]
  OutOfRange(&'static str),

  #[error("invalid fork base: {0}")]
  InvalidBase(String),

  #[error("unsupported fork base: {0}")]
  Unsupported(&'static str),

  #[error(
    "remote checkpoint {checkpoint} is not aligned with era_epoch_count {era_epoch_count}; set fork.eraEpochCount to match the source network"
  )]
  CheckpointEraMismatch {
    checkpoint: BlockHeight,
    era_epoch_count: NonZeroU64,
  },
}

impl fmt::Debug for ForkLoadError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self, formatter)
  }
}

/// Loads a fixed remote epoch and the parent inputs for local execution.
///
/// `LatestState` is resolved once. Core and eSpace must identify the same pivot
/// at the selected epoch.
///
/// # Errors
/// Returns an error if required data is unavailable, inconsistent, out of range,
/// or unsupported.
pub(crate) async fn load_fork_base(
  rpc: &ConfluxRpcClient,
  epoch: ForkEpoch,
  era_epoch_count: Option<NonZeroU64>,
) -> Result<ForkBase, ForkLoadError> {
  let status = rpc.cfx_get_status().await?;
  // Conflux exposes its u32 chain IDs as U64 RPC quantities.
  let chain_ids = ChainIds {
    chain_id: u32::try_from(status.chain_id.as_u64())
      .map_err(|_| ForkLoadError::OutOfRange("chainId"))?,
    espace_chain_id: u32::try_from(status.ethereum_space_chain_id.as_u64())
      .map_err(|_| ForkLoadError::OutOfRange("ethereumSpaceChainId"))?,
    network_id: status.network_id.as_u64(),
  };
  let era_epoch_count = era_epoch_count.unwrap_or_else(|| {
    NonZeroU64::new(ERA_DEFAULT_EPOCH_COUNT).expect("the default era length must be nonzero")
  });
  let latest_checkpoint = status.latest_checkpoint.as_u64();
  if !latest_checkpoint.is_multiple_of(era_epoch_count.get()) {
    return Err(ForkLoadError::CheckpointEraMismatch {
      checkpoint: latest_checkpoint,
      era_epoch_count,
    });
  }
  // Keep the selected epoch fixed while the remote chain advances.
  let latest_state = status.latest_state.as_u64();
  let epoch_height = match epoch {
    ForkEpoch::LatestState => latest_state,
    ForkEpoch::Number(height) => height,
  };
  if epoch_height > latest_state {
    return Err(ForkLoadError::Unavailable(format!(
      "epoch {epoch_height} is beyond latest_state {latest_state}",
    )));
  }

  let genesis = load_pivot(rpc, 0).await?;
  let network = NetworkIdentity {
    chain_ids,
    genesis_hash: genesis.hash,
  };
  let pivot = if epoch_height == 0 {
    genesis
  } else {
    load_pivot(rpc, epoch_height).await?
  };
  let block_number = pivot
    .block_number
    .ok_or(ForkLoadError::MissingField("Core blockNumber"))?;
  let block_number = BlockNumber::try_from(block_number)
    .map_err(|_| ForkLoadError::OutOfRange("Core blockNumber"))?;
  // The first local epoch and block each advance by one.
  // BlockReceipts preserves Conflux's historical extra increment, so the
  // first local execution needs room for two block-number increments.
  if epoch_height == BlockHeight::MAX || block_number.checked_add(2).is_none() {
    return Err(ForkLoadError::Unsupported(
      "fork epoch or block number cannot advance",
    ));
  }
  let timestamp =
    u64::try_from(pivot.timestamp).map_err(|_| ForkLoadError::OutOfRange("Core timestamp"))?;

  let espace = rpc
    .eth_get_block_by_number(epoch_height.into(), false)
    .await?
    .ok_or_else(|| ForkLoadError::Unavailable(format!("eSpace block at epoch {epoch_height}")))?
    .header;
  let espace_height = espace.number.as_u64();
  if espace_height != epoch_height {
    return Err(ForkLoadError::InvalidBase(format!(
      "eSpace block number mismatch: expected {epoch_height}, received {espace_height}",
    )));
  }
  let espace_hash = espace.hash;
  if espace_hash != pivot.hash {
    return Err(ForkLoadError::InvalidBase(format!(
      "Core/eSpace pivot mismatch at epoch {epoch_height}: {:?} / {espace_hash:?}",
      pivot.hash,
    )));
  }

  let (base_price, header_gas_limit_lower_bound) = fork_gas_parameters(&pivot, &espace)?;

  let pos_reference = pivot.pos_reference.ok_or(ForkLoadError::Unsupported(
    "local extension requires a fixed PoS reference",
  ))?;
  let (pos_view, pivot_decision) = load_pos_metadata(rpc, pos_reference).await?;

  // blockNumber depends on epoch ordering and is not part of the header hash.
  let current = load_pivot(rpc, epoch_height).await?;
  if current.hash != pivot.hash || current.block_number != pivot.block_number {
    return Err(ForkLoadError::InvalidBase(format!(
      "fork pivot or block number changed while loading epoch {epoch_height}",
    )));
  }

  Ok(ForkBase {
    latest_confirmed: status.latest_confirmed.as_u64(),
    latest_finalized: status.latest_finalized.as_u64(),
    latest_checkpoint,
    network,
    era_epoch_count,
    epoch_height,
    pivot_hash: pivot.hash,
    pivot_block_number: block_number,
    timestamp,
    author: pivot.miner.hex_address,
    header_gas_limit: header_gas_limit_lower_bound,
    base_price,
    pos_reference,
    pos_view,
    pivot_decision,
  })
}

async fn load_pos_metadata(
  rpc: &ConfluxRpcClient,
  reference: PosBlockId,
) -> Result<(u64, PivotBlockDecision), ForkLoadError> {
  let pos = rpc
    .pos_get_block_by_hash(reference)
    .await?
    .ok_or_else(|| ForkLoadError::Unavailable(format!("PoS block for reference {reference:?}")))?;
  let pivot_decision = pos
    .pivot_decision
    .ok_or(ForkLoadError::MissingField("PoS pivotDecision"))?;

  Ok((
    pos.height.as_u64(),
    PivotBlockDecision {
      block_hash: pivot_decision.block_hash,
      height: pivot_decision.height.as_u64(),
    },
  ))
}

async fn load_pivot(
  rpc: &ConfluxRpcClient,
  epoch_height: BlockHeight,
) -> Result<CoreBlock, ForkLoadError> {
  rpc
    .cfx_get_block_by_epoch_number(EpochNumber::Num(epoch_height.into()))
    .await?
    .ok_or_else(|| ForkLoadError::Unavailable(format!("Core pivot at epoch {epoch_height}")))
}

/// Returns source base prices and the header gas-limit lower bound.
///
/// The caller must establish that both responses identify the same pivot.
/// RPC projections can leave adjacent header limits indistinguishable; the
/// returned limit is at most one gas below the source header.
fn fork_gas_parameters(
  core: &CoreBlock,
  espace: &cfx_rpc_eth_types::Header,
) -> Result<(Option<SpaceMap<U256>>, U256), ForkLoadError> {
  let ratio_base = U512::from(RATIO_BASE_TEN);
  let (base_price, header_gas_limit_lower_bound) =
    match (core.base_fee_per_gas, espace.base_fee_per_gas) {
      (Some(core_base_price), Some(espace_base_price)) => {
        // Core RPC reports floor(9 * header_limit / 10); use the interval's lower bound.
        let divisor = U512::from(CIP1559_CORE_TRANSACTION_GAS_RATIO);
        let numerator = U512::from(core.gas_limit) * ratio_base;
        let lower_bound = (numerator + divisor - U512::one()) / divisor;
        let lower_bound =
          U256::try_from(lower_bound).map_err(|_| ForkLoadError::OutOfRange("Core gasLimit"))?;
        (
          Some(SpaceMap::new(core_base_price, espace_base_price)),
          lower_bound,
        )
      }
      (None, None) => (None, core.gas_limit),
      _ => {
        return Err(ForkLoadError::InvalidBase(
          "Core and eSpace disagree on baseFeePerGas presence".into(),
        ));
      }
    };

  if header_gas_limit_lower_bound.is_zero() {
    return Err(ForkLoadError::InvalidBase(
      "Core gasLimit must be nonzero".into(),
    ));
  }
  let espace_projection = U512::from(header_gas_limit_lower_bound)
    * U512::from(CIP1559_ESPACE_TRANSACTION_GAS_RATIO)
    / ratio_base;
  if espace_projection != U512::from(espace.gas_limit) {
    return Err(ForkLoadError::InvalidBase(format!(
      "eSpace gasLimit mismatch: expected {espace_projection}, received {}",
      espace.gas_limit,
    )));
  }

  Ok((base_price, header_gas_limit_lower_bound))
}
