//! Fixed remote fork baselines, execution commitments, and shared Conflux network constants.

use std::{borrow::Cow, fmt, num::NonZeroU64};

use alloy_transport::TransportError;
use cfx_addr::Network;
use cfx_parameters::{
  RATIO_BASE_TEN,
  block::{CIP1559_CORE_TRANSACTION_GAS_RATIO, CIP1559_ESPACE_TRANSACTION_GAS_RATIO},
  consensus::ERA_DEFAULT_EPOCH_COUNT,
};
use cfx_rpc_cfx_types::{Block as CoreBlock, EpochNumber};
use cfx_types::{Address, H256, SpaceMap, U256, U512};
use diem_types::block_info::PivotBlockDecision;
use primitives::{BlockNumber, block::BlockHeight, pos::PosBlockId};
use thiserror::Error;
use xcfx_rpc_client::ConfluxRpcClient;

/// Number of epochs between block execution and PoW reward settlement.
pub const REWARD_EPOCH_DELAY: u64 = 12;

/// Maps a Conflux Core network ID to its canonical CIP-37 address network.
pub fn cip37_network(network_id: u64) -> Network {
  match network_id {
    1 => Network::Test,
    1029 => Network::Main,
    id => Network::Id(id),
  }
}

/// Known Header summaries for one execution position.
/// The state root is absent when no real commitment is available.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExecutionCommitment {
  pub state_root: Option<H256>,
  pub receipts_root: H256,
  pub logs_bloom_hash: H256,
}

/// Source identity retained independently of local execution overrides.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NetworkIdentity {
  pub chain_id: u32,
  pub espace_chain_id: u32,
  pub network_id: u64,
  pub genesis_hash: H256,
}

/// Selects the remote epoch used to establish a fixed fork baseline.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ForkEpoch {
  /// Resolve the source's latest executed epoch once at startup.
  LatestState,
  /// Load the specified source epoch.
  Number(BlockHeight),
}

/// Remote status positions observed once when pinning the fork baseline,
/// before clamping to the selected anchor epoch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SourceStatus {
  pub latest_confirmed: BlockHeight,
  pub latest_finalized: BlockHeight,
  pub latest_checkpoint: BlockHeight,
}

/// Immutable remote pivot and parent inputs that identify a fixed fork anchor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ForkAnchor {
  pub network: NetworkIdentity,
  /// Source network's Core epochs per consensus era, used to align checkpoints.
  /// Defaults to Conflux's standard era length (`20000`) unless overridden.
  /// Loading verifies that the remote checkpoint is aligned with this length.
  pub era_epoch_count: NonZeroU64,
  pub epoch_height: BlockHeight,
  pub pivot_hash: H256,
  /// Core counts all ordered blocks, so this can exceed the epoch height.
  pub pivot_block_number: BlockNumber,
  pub timestamp: u64,
  pub author: Address,
  /// The lower bound recovered from RPC, within one gas of the remote header.
  pub header_gas_limit: U256,
  pub base_price: Option<SpaceMap<U256>>,
  pub pos_reference: PosBlockId,
  pub pos_view: u64,
  pub pivot_decision: PivotBlockDecision,
}

/// A remote pivot and the parent inputs needed to extend it locally.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ForkBase {
  pub status: SourceStatus,
  pub anchor: ForkAnchor,
}

fn validate_source_status(
  status: SourceStatus,
  era_epoch_count: NonZeroU64,
) -> Result<(), Cow<'static, str>> {
  if !status
    .latest_checkpoint
    .is_multiple_of(era_epoch_count.get())
  {
    return Err(Cow::Owned(format!(
      "remote checkpoint {} is not aligned with era_epoch_count {era_epoch_count}; set fork.eraEpochCount to match the source network",
      status.latest_checkpoint,
    )));
  }
  if status.latest_confirmed < status.latest_finalized {
    return Err(Cow::Borrowed(
      "remote latestConfirmed is behind latestFinalized",
    ));
  }
  Ok(())
}

impl ForkBase {
  /// Validates structural invariants shared by live RPC loading and state-file restoration.
  pub fn validate(&self) -> Result<(), Cow<'static, str>> {
    validate_source_status(self.status, self.anchor.era_epoch_count)?;
    // The first local epoch and block each advance by one.
    // BlockReceipts preserves Conflux's historical extra increment, so the
    // first local execution needs room for two block-number increments.
    if self.anchor.epoch_height == BlockHeight::MAX
      || self.anchor.pivot_block_number.checked_add(2).is_none()
    {
      return Err(Cow::Borrowed("fork epoch or block number cannot advance"));
    }
    if self.anchor.pivot_block_number < self.anchor.epoch_height {
      return Err(Cow::Borrowed(
        "Core pivot blockNumber is below epoch height",
      ));
    }
    if self.anchor.header_gas_limit.is_zero() {
      return Err(Cow::Borrowed("Core gasLimit must be nonzero"));
    }
    Ok(())
  }

  /// Compares the pinned execution inputs independently of the source's advancing status.
  pub fn matches_anchor(&self, other: &Self) -> bool {
    self.anchor == other.anchor
  }

  /// Returns whether the anchored epoch was already PoS-finalized on the source network.
  pub const fn is_finalized(&self) -> bool {
    self.anchor.epoch_height <= self.status.latest_finalized
  }
}

/// Display and Debug omit raw RPC errors; the source retains the original cause.
#[derive(Error)]
pub enum ForkLoadError {
  #[error("remote RPC request failed")]
  Rpc(#[from] TransportError),

  #[error("invalid fork base: {0}")]
  InvalidBase(Cow<'static, str>),
}

impl ForkLoadError {
  fn invalid(message: impl Into<Cow<'static, str>>) -> Self {
    Self::InvalidBase(message.into())
  }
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
pub async fn load_fork_base(
  rpc: &ConfluxRpcClient,
  epoch: ForkEpoch,
  era_epoch_count: Option<NonZeroU64>,
) -> Result<ForkBase, ForkLoadError> {
  let status = rpc.core().cfx_get_status().await?;
  // Conflux exposes its u32 chain IDs as U64 RPC quantities.
  let chain_id = u32::try_from(status.chain_id.as_u64())
    .map_err(|_| ForkLoadError::invalid("RPC field chainId exceeds u32 range"))?;
  let espace_chain_id = u32::try_from(status.ethereum_space_chain_id.as_u64())
    .map_err(|_| ForkLoadError::invalid("RPC field ethereumSpaceChainId exceeds u32 range"))?;
  let network_id = status.network_id.as_u64();

  let era_epoch_count = era_epoch_count.unwrap_or_else(|| {
    NonZeroU64::new(ERA_DEFAULT_EPOCH_COUNT).expect("the default era length must be nonzero")
  });
  let source_status = SourceStatus {
    latest_confirmed: status.latest_confirmed.as_u64(),
    latest_finalized: status.latest_finalized.as_u64(),
    latest_checkpoint: status.latest_checkpoint.as_u64(),
  };
  validate_source_status(source_status, era_epoch_count).map_err(ForkLoadError::invalid)?;

  // Keep the selected epoch fixed while the remote chain advances.
  let latest_state = status.latest_state.as_u64();
  let epoch_height = match epoch {
    ForkEpoch::LatestState => latest_state,
    ForkEpoch::Number(height) => height,
  };
  if epoch_height > latest_state {
    return Err(ForkLoadError::invalid(format!(
      "epoch {epoch_height} is beyond latest_state {latest_state}",
    )));
  }

  let (genesis, pivot, espace) = if epoch_height == 0 {
    let (genesis, espace) = tokio::try_join!(load_pivot(rpc, 0), load_espace_header(rpc, 0))?;
    (genesis.clone(), genesis, espace)
  } else {
    tokio::try_join!(
      load_pivot(rpc, 0),
      load_pivot(rpc, epoch_height),
      load_espace_header(rpc, epoch_height),
    )?
  };

  let network = NetworkIdentity {
    chain_id,
    espace_chain_id,
    network_id,
    genesis_hash: genesis.hash,
  };
  let block_number = pivot
    .block_number
    .ok_or_else(|| ForkLoadError::invalid("missing Core blockNumber"))?;
  let block_number = BlockNumber::try_from(block_number)
    .map_err(|_| ForkLoadError::invalid("Core blockNumber exceeds supported range"))?;
  let timestamp = u64::try_from(pivot.timestamp)
    .map_err(|_| ForkLoadError::invalid("Core timestamp exceeds u64 range"))?;

  let espace_height = espace.number.as_u64();
  if espace_height != epoch_height {
    return Err(ForkLoadError::invalid(format!(
      "eSpace block number mismatch: expected {epoch_height}, received {espace_height}",
    )));
  }
  let espace_hash = espace.hash;
  if espace_hash != pivot.hash {
    return Err(ForkLoadError::invalid(format!(
      "Core/eSpace pivot mismatch at epoch {epoch_height}: {:?} / {espace_hash:?}",
      pivot.hash,
    )));
  }

  let (base_price, header_gas_limit_lower_bound) = fork_gas_parameters(&pivot, &espace)?;

  let pos_reference = pivot
    .pos_reference
    .ok_or_else(|| ForkLoadError::invalid("local extension requires a fixed PoS reference"))?;
  let (pos_view, pivot_decision) = load_pos_metadata(rpc, pos_reference).await?;

  // blockNumber depends on epoch ordering and is not part of the header hash.
  let current = load_pivot(rpc, epoch_height).await?;
  if current.hash != pivot.hash || current.block_number != pivot.block_number {
    return Err(ForkLoadError::invalid(format!(
      "fork pivot or block number changed while loading epoch {epoch_height}",
    )));
  }

  let base = ForkBase {
    status: source_status,
    anchor: ForkAnchor {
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
    },
  };
  base.validate().map_err(ForkLoadError::invalid)?;
  Ok(base)
}

async fn load_pos_metadata(
  rpc: &ConfluxRpcClient,
  reference: PosBlockId,
) -> Result<(u64, PivotBlockDecision), ForkLoadError> {
  let pos = rpc
    .core()
    .pos_get_block_by_hash(reference)
    .await?
    .ok_or_else(|| {
      ForkLoadError::invalid(format!("missing PoS block for reference {reference:?}"))
    })?;
  let pivot_decision = pos
    .pivot_decision
    .ok_or_else(|| ForkLoadError::invalid("missing PoS pivotDecision"))?;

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
    .core()
    .cfx_get_block_by_epoch_number(EpochNumber::Num(epoch_height.into()), false)
    .await?
    .ok_or_else(|| ForkLoadError::invalid(format!("missing Core pivot at epoch {epoch_height}")))
}

async fn load_espace_header(
  rpc: &ConfluxRpcClient,
  epoch_height: BlockHeight,
) -> Result<cfx_rpc_eth_types::Header, ForkLoadError> {
  Ok(
    rpc
      .espace()
      .eth_get_block_by_number(epoch_height.into(), false)
      .await?
      .ok_or_else(|| {
        ForkLoadError::invalid(format!("missing eSpace block at epoch {epoch_height}"))
      })?
      .header,
  )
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
        let lower_bound = U256::try_from(lower_bound)
          .map_err(|_| ForkLoadError::invalid("Core gasLimit exceeds U256 range"))?;
        (
          Some(SpaceMap::new(core_base_price, espace_base_price)),
          lower_bound,
        )
      }
      (None, None) => (None, core.gas_limit),
      _ => {
        return Err(ForkLoadError::invalid(
          "Core and eSpace disagree on baseFeePerGas presence",
        ));
      }
    };

  if header_gas_limit_lower_bound.is_zero() {
    return Err(ForkLoadError::invalid("Core gasLimit must be nonzero"));
  }
  let espace_projection = U512::from(header_gas_limit_lower_bound)
    * U512::from(CIP1559_ESPACE_TRANSACTION_GAS_RATIO)
    / ratio_base;
  if espace_projection != U512::from(espace.gas_limit) {
    return Err(ForkLoadError::invalid(format!(
      "eSpace gasLimit mismatch: expected {espace_projection}, received {}",
      espace.gas_limit,
    )));
  }

  Ok((base_price, header_gas_limit_lower_bound))
}
