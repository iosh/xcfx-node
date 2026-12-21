//! Conflux RPC adapter, base-consistency policy, and shared historical primitives.

pub(super) mod history;
mod state;

use std::{
  collections::HashSet,
  num::NonZeroU64,
  sync::{Arc, Mutex},
};

use cfx_parameters::consensus::DEFERRED_STATE_EPOCH_COUNT;
use cfx_rpc_cfx_types::{Block, EpochNumber, RpcAddress};
use cfx_rpc_eth_types::BlockId as EthereumBlockId;
use cfx_types::{Address, H256};
use primitives::BlockNumber;
use tokio::{sync::Semaphore, task::JoinError};
use xcfx_rpc_client::{ConfluxRpcClient, EpochOrPivot};

use crate::base::{
  ExecutionCommitment, ForkBase, ForkEpoch, ForkLoadError, cip37_network, load_fork_base,
};

use super::{
  ForkEpochReceipts, ForkReadError,
  cache::{ForkCache, HistoricalPivot, SharedForkCache},
};

pub(super) use state::{FetchedStateValue, FetchedStoragePointsInitialization};

pub(super) const MAX_SUBTASK_CONCURRENCY: usize = 16;

/// Connected remote fork source bound to one fixed baseline.
///
/// Immutable after `connect`; once handed to `ForkReadTask`, the service constructs
/// a `RemoteReader` combining this source with the shared cache and subtask permits.
pub struct ForkRpc {
  pub(super) base: Arc<ForkBase>,
  pub(super) rpc: ConfluxRpcClient,
}

impl ForkRpc {
  pub async fn connect(
    rpc: ConfluxRpcClient,
    epoch: ForkEpoch,
    era_epoch_count: Option<NonZeroU64>,
  ) -> Result<Self, ForkLoadError> {
    let base = load_fork_base(&rpc, epoch, era_epoch_count).await?;
    Ok(Self {
      base: Arc::new(base),
      rpc,
    })
  }

  pub fn base(&self) -> &ForkBase {
    &self.base
  }

  pub(super) fn base_arc(&self) -> Arc<ForkBase> {
    Arc::clone(&self.base)
  }

  #[cfg(test)]
  pub(super) fn from_parts(base: Arc<ForkBase>, rpc: ConfluxRpcClient) -> Self {
    Self { base, rpc }
  }

  pub(super) fn base_epoch(&self) -> EpochNumber {
    EpochNumber::Num(self.base.anchor.epoch_height.into())
  }

  pub(super) async fn validate_base_if_unfinalized(&self) -> Result<(), ForkReadError> {
    validate_base_if_unfinalized(&self.base, &self.rpc).await
  }
}

/// Service-owned remote reader combining a connected `ForkRpc` with the shared
/// in-memory cache and bounded subtask concurrency permits.
pub(super) struct RemoteReader {
  pub(super) base: Arc<ForkBase>,
  pub(super) rpc: ConfluxRpcClient,
  cache: SharedForkCache,
  pub(super) subtask_permits: Arc<Semaphore>,
}

impl RemoteReader {
  pub(super) fn new(
    source: ForkRpc,
    cache: SharedForkCache,
    subtask_permits: Arc<Semaphore>,
  ) -> Self {
    Self {
      base: source.base,
      rpc: source.rpc,
      cache,
      subtask_permits,
    }
  }

  pub(super) async fn validate_base_if_unfinalized(&self) -> Result<(), ForkReadError> {
    validate_base_if_unfinalized(&self.base, &self.rpc).await
  }

  pub(super) async fn block_hashes(&self, epoch: u64) -> Result<Arc<[H256]>, ForkReadError> {
    self.validate_history(epoch).await?;
    let (_, hashes) = self.fetch_epoch_pivot_and_hashes(epoch).await?;
    self.validate_base_if_unfinalized().await?;
    Ok(hashes.into())
  }

  pub(super) async fn receipts(
    &self,
    epoch: u64,
    include_espace: bool,
  ) -> Result<Arc<ForkEpochReceipts>, ForkReadError> {
    self.validate_history(epoch).await?;
    let pivot = self.fetch_historical_pivot(epoch).await?;
    let receipts = self
      .fetch_receipts_at_pivot(epoch, pivot.hash, include_espace)
      .await?;
    self.validate_base_if_unfinalized().await?;
    Ok(Arc::new(receipts))
  }

  pub(super) async fn commitment(&self, epoch: u64) -> Result<ExecutionCommitment, ForkReadError> {
    self.validate_history(epoch).await?;
    // Witness headers can be above the base; their execution position cannot.
    let witness_height = epoch
      .checked_add(DEFERRED_STATE_EPOCH_COUNT)
      .ok_or(ForkReadError::InvalidResponse("commitment witness height"))?;
    let witness = fetch_pivot(&self.rpc, witness_height).await?;
    if !witness.blame.is_zero() {
      return Err(ForkReadError::Unsupported(
        "deferred commitment with nonzero blame",
      ));
    }
    self.validate_base_if_unfinalized().await?;
    Ok(ExecutionCommitment {
      state_root: Some(witness.deferred_state_root),
      receipts_root: witness.deferred_receipts_root,
      logs_bloom_hash: witness.deferred_logs_bloom_hash,
    })
  }

  async fn validate_history(&self, epoch: u64) -> Result<(), ForkReadError> {
    if epoch > self.base.anchor.epoch_height {
      return Err(ForkReadError::Unsupported(
        "remote history epoch exceeds fork base",
      ));
    }
    self.validate_base_if_unfinalized().await
  }

  pub(super) fn base_epoch(&self) -> EpochNumber {
    EpochNumber::Num(self.base.anchor.epoch_height.into())
  }

  pub(super) fn base_espace_block(&self) -> EthereumBlockId {
    EthereumBlockId::Hash {
      hash: self.base.anchor.pivot_hash,
      require_canonical: Some(true),
    }
  }

  pub(super) fn core_address(&self, address: Address) -> RpcAddress {
    RpcAddress::try_from_h160(address, cip37_network(self.base.anchor.network.network_id))
      .expect("a 20-byte address and normalized network must be encodable")
  }

  /// Resolves the pivot identity of an epoch inside the fixed remote prefix.
  ///
  /// The anchor epoch reuses the pinned `ForkBase` identity directly. On PoS-finalized
  /// anchors (where no post-read base revalidation can invalidate the operation),
  /// historical pivots are cached in memory to avoid repeated pivot header RPCs.
  pub(super) async fn fetch_historical_pivot(
    &self,
    epoch: u64,
  ) -> Result<HistoricalPivot, ForkReadError> {
    if epoch == self.base.anchor.epoch_height {
      return Ok(HistoricalPivot {
        hash: self.base.anchor.pivot_hash,
        block_number: self.base.anchor.pivot_block_number,
      });
    }
    let cacheable = self.base.is_finalized();
    if cacheable && let Some(pivot) = lock_cache(&self.cache).historical_pivot(epoch) {
      return Ok(pivot);
    }

    let block = fetch_pivot(&self.rpc, epoch).await?;
    if block.epoch_number != Some(epoch.into()) {
      return Err(ForkReadError::InvalidResponse("historical pivot epoch"));
    }
    let block_number = self.check_block_number(&block)?;
    let pivot = HistoricalPivot {
      hash: block.hash,
      block_number,
    };

    if cacheable {
      lock_cache(&self.cache).insert_historical_pivot(epoch, pivot);
    }
    Ok(pivot)
  }

  /// Fetches a historical epoch's pivot identity and verified ordered block hashes concurrently.
  pub(super) async fn fetch_epoch_pivot_and_hashes(
    &self,
    epoch: u64,
  ) -> Result<(HistoricalPivot, Vec<H256>), ForkReadError> {
    let (pivot, hashes) = tokio::try_join!(self.fetch_historical_pivot(epoch), async {
      self
        .rpc
        .core()
        .cfx_get_blocks_by_epoch(EpochNumber::Num(epoch.into()))
        .await
        .map_err(ForkReadError::from)
    })?;
    validate_block_hashes(&hashes, pivot.hash)?;
    Ok((pivot, hashes))
  }

  // Compound reads own the surrounding base checks; these helpers bind their data
  // to a pivot without starting another independently checked operation.
  pub(super) async fn fetch_block_at_pivot(
    &self,
    epoch: u64,
    pivot_hash: H256,
    hash: H256,
  ) -> Result<Block, ForkReadError> {
    let block = self
      .rpc
      .core()
      .cfx_get_block_by_hash_with_pivot_assumption(hash, pivot_hash, epoch.into())
      .await?;
    if block.hash != hash || block.epoch_number != Some(epoch.into()) {
      return Err(ForkReadError::InvalidResponse("block execution identity"));
    }
    Ok(block)
  }

  pub(super) async fn fetch_receipts_at_pivot(
    &self,
    epoch: u64,
    pivot_hash: H256,
    include_espace: bool,
  ) -> Result<ForkEpochReceipts, ForkReadError> {
    let (block_hashes, receipts) =
      tokio::try_join!(self.fetch_verified_block_hashes(epoch, pivot_hash), async {
        self
          .rpc
          .core()
          .cfx_get_epoch_receipts(EpochOrPivot::pivot(pivot_hash), include_espace)
          .await
          .map_err(ForkReadError::from)?
          .ok_or(ForkReadError::InvalidResponse("epoch receipts"))
      })?;
    if receipts.len() != block_hashes.len()
      || receipts.iter().zip(&block_hashes).any(|(receipts, hash)| {
        receipts
          .iter()
          .any(|receipt| receipt.block_hash != *hash || receipt.epoch_number != Some(epoch.into()))
      })
    {
      return Err(ForkReadError::InvalidResponse("epoch receipt identity"));
    }
    Ok(ForkEpochReceipts {
      block_hashes,
      receipts,
    })
  }

  async fn fetch_verified_block_hashes(
    &self,
    epoch: u64,
    pivot: H256,
  ) -> Result<Vec<H256>, ForkReadError> {
    let hashes = self
      .rpc
      .core()
      .cfx_get_blocks_by_epoch(EpochNumber::Num(epoch.into()))
      .await?;
    validate_block_hashes(&hashes, pivot)?;
    Ok(hashes)
  }

  fn check_block_number(&self, block: &Block) -> Result<BlockNumber, ForkReadError> {
    let number = block
      .block_number
      .ok_or(ForkReadError::InvalidResponse("Core blockNumber"))?;
    if number > self.base.anchor.pivot_block_number.into() {
      return Err(ForkReadError::InvalidResponse(
        "historical block number exceeds fork base",
      ));
    }
    Ok(number.as_u64())
  }
}

/// PoS-finalized anchors are protocol-irreversible, so per-read base checks are skipped.
/// Unfinalized anchors (e.g. `LatestState`) consistently check around both Core and eSpace reads.
async fn validate_base_if_unfinalized(
  base: &ForkBase,
  rpc: &ConfluxRpcClient,
) -> Result<(), ForkReadError> {
  if base.is_finalized() {
    return Ok(());
  }
  let pivot = fetch_pivot(rpc, base.anchor.epoch_height).await?;
  if pivot.hash != base.anchor.pivot_hash
    || pivot.block_number != Some(base.anchor.pivot_block_number.into())
  {
    return Err(ForkReadError::InvalidResponse(
      "fixed pivot or cumulative block number changed",
    ));
  }
  Ok(())
}

async fn fetch_pivot(rpc: &ConfluxRpcClient, epoch: u64) -> Result<Block, ForkReadError> {
  rpc
    .core()
    .cfx_get_block_by_epoch_number(EpochNumber::Num(epoch.into()), false)
    .await?
    .ok_or(ForkReadError::InvalidResponse("pivot header"))
}

fn validate_block_hashes(hashes: &[H256], pivot: H256) -> Result<(), ForkReadError> {
  let mut unique = HashSet::with_capacity(hashes.len());
  if hashes.last() != Some(&pivot) || hashes.iter().any(|hash| !unique.insert(*hash)) {
    return Err(ForkReadError::InvalidResponse("ordered epoch block set"));
  }
  Ok(())
}

pub(super) fn lock_cache(cache: &Mutex<ForkCache>) -> std::sync::MutexGuard<'_, ForkCache> {
  cache.lock().expect("fork cache lock must not be poisoned")
}

/// Propagates subtask panics to the enclosing `ForkService` task instead of masking
/// them as a single request error.
pub(super) fn unwrap_subtask_join<T>(
  joined: Result<Result<T, ForkReadError>, JoinError>,
) -> Result<T, ForkReadError> {
  match joined {
    Ok(result) => result,
    Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
    Err(_) => Err(ForkReadError::Closed),
  }
}
