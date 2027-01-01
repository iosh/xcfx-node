//! Synchronous access to the fork's fixed-base state and history.

mod history;

use std::sync::Arc;

use cfx_types::{Address, AddressWithSpace, H256, U256};
use primitives::{StorageKeyWithSpace, block::BlockHeight};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{
  base::{ExecutionCommitment, ForkBase},
  state::{StateKey, StateValue},
};

use super::{
  ForkEpochReceipts, ForkReadError,
  cache::{ForkCacheSnapshot, SharedForkCache},
  rpc::{
    history::{HistoryQuery, HistoryResult},
    lock_cache,
  },
};

pub(super) type Reply<T> = oneshot::Sender<Result<T, ForkReadError>>;

/// Reads from one fixed remote base through a shared service.
///
/// Cache hits resolve directly in memory without crossing the async service queue.
/// Cache misses block the current thread; call from a blocking execution thread,
/// such as `spawn_blocking`, while the Tokio runtime serving requests remains active.
#[derive(Clone)]
pub struct ForkClient {
  base: Arc<ForkBase>,
  cache: SharedForkCache,
  requests: mpsc::Sender<ReadRequest>,
  shutdown_rx: watch::Receiver<bool>,
}

impl ForkClient {
  pub(crate) fn new(
    base: Arc<ForkBase>,
    cache: SharedForkCache,
    requests: mpsc::Sender<ReadRequest>,
    shutdown_rx: watch::Receiver<bool>,
  ) -> Self {
    Self {
      base,
      cache,
      requests,
      shutdown_rx,
    }
  }

  pub fn base(&self) -> &ForkBase {
    &self.base
  }

  /// Looks up a state key in the in-memory cache and preloaded entries without issuing RPCs.
  ///
  /// Returns `Ok(Some(value))` on a cache hit (`None` inside means known absent),
  /// or `Ok(None)` on a cache miss.
  pub fn cached_state_value(
    &self,
    key: &StateKey,
  ) -> Result<Option<Option<StateValue>>, ForkReadError> {
    self.check_running()?;
    Ok(lock_cache(&self.cache).state_value(key))
  }

  pub fn balance(&self, address: &AddressWithSpace) -> Result<U256, ForkReadError> {
    self.check_running()?;
    if let Some(value) = lock_cache(&self.cache).balance(address) {
      return Ok(value);
    }
    let (reply, response) = oneshot::channel();
    self.send(ReadRequest::Balance {
      address: *address,
      reply,
    })?;
    self.receive(response)
  }

  pub fn state_value(
    &self,
    key: StorageKeyWithSpace<'_>,
  ) -> Result<Option<StateValue>, ForkReadError> {
    let key = StateKey::try_from(key)?;
    self.check_running()?;
    if let Some(value) = lock_cache(&self.cache).state_value(&key) {
      return Ok(value);
    }
    let (reply, response) = oneshot::channel();
    self.send(ReadRequest::StateValue { key, reply })?;
    self.receive(response)
  }

  pub fn storage_points_initialized(&self, address: &Address) -> Result<bool, ForkReadError> {
    self.check_running()?;
    if let Ok(value) = lock_cache(&self.cache).resolve_storage_points_initialized(address) {
      return Ok(value);
    }
    let (reply, response) = oneshot::channel();
    self.send(ReadRequest::StoragePointsInitialization {
      address: *address,
      reply,
    })?;
    self.receive(response)
  }

  pub fn block_hashes(&self, epoch: BlockHeight) -> Result<Arc<[H256]>, ForkReadError> {
    let (reply, response) = oneshot::channel();
    self.send(ReadRequest::BlockHashes { epoch, reply })?;
    self.receive(response)
  }

  pub fn receipts(
    &self,
    epoch: BlockHeight,
    include_espace: bool,
  ) -> Result<Arc<ForkEpochReceipts>, ForkReadError> {
    let (reply, response) = oneshot::channel();
    self.send(ReadRequest::Receipts {
      epoch,
      include_espace,
      reply,
    })?;
    self.receive(response)
  }

  /// Captures the entries available for persistence without issuing RPCs.
  ///
  /// The service must be running at capture. [`ForkCacheSnapshot::into_data`]
  /// can run after shutdown, independently of subsequent reads and evictions.
  pub fn export_cache(&self) -> Result<ForkCacheSnapshot, ForkReadError> {
    self.check_running()?;
    Ok(lock_cache(&self.cache).snapshot())
  }

  pub fn commitment(&self, epoch: BlockHeight) -> Result<ExecutionCommitment, ForkReadError> {
    self.check_running()?;
    if let Some(value) = lock_cache(&self.cache).commitment(epoch) {
      return Ok(value);
    }
    let (reply, response) = oneshot::channel();
    self.send(ReadRequest::Commitment { epoch, reply })?;
    self.receive(response)
  }

  fn check_running(&self) -> Result<(), ForkReadError> {
    if *self.shutdown_rx.borrow() {
      return Err(ForkReadError::Closed);
    }
    if self.requests.is_closed() {
      return Err(self.closed_or_stopped_error());
    }
    Ok(())
  }

  fn send(&self, request: ReadRequest) -> Result<(), ForkReadError> {
    self.check_running()?;
    self
      .requests
      .blocking_send(request)
      .map_err(|_| self.closed_or_stopped_error())
  }

  fn receive<T>(
    &self,
    response: oneshot::Receiver<Result<T, ForkReadError>>,
  ) -> Result<T, ForkReadError> {
    response
      .blocking_recv()
      .map_err(|_| self.closed_or_stopped_error())?
  }

  fn closed_or_stopped_error(&self) -> ForkReadError {
    if *self.shutdown_rx.borrow() {
      ForkReadError::Closed
    } else {
      ForkReadError::ServiceStopped
    }
  }
}

pub(crate) enum ReadRequest {
  History {
    query: HistoryQuery,
    reply: Reply<HistoryResult>,
  },
  Balance {
    address: AddressWithSpace,
    reply: Reply<U256>,
  },
  StateValue {
    key: StateKey,
    reply: Reply<Option<StateValue>>,
  },
  StoragePointsInitialization {
    address: Address,
    reply: Reply<bool>,
  },
  BlockHashes {
    epoch: BlockHeight,
    reply: Reply<Arc<[H256]>>,
  },
  Receipts {
    epoch: BlockHeight,
    include_espace: bool,
    reply: Reply<Arc<ForkEpochReceipts>>,
  },
  Commitment {
    epoch: BlockHeight,
    reply: Reply<ExecutionCommitment>,
  },
}
