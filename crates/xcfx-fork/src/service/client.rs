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
  cache::ForkReadCacheSnapshot,
  history::{HistoryQuery, HistoryResult},
};

pub(super) type Reply<T> = oneshot::Sender<Result<T, ForkReadError>>;

/// Reads from one fixed remote base through a shared service.
///
/// Calls block the current thread. Use a blocking execution thread, such as
/// `spawn_blocking`, while the Tokio runtime serving requests remains active.
#[derive(Clone)]
pub struct ForkClient {
  base: Arc<ForkBase>,
  requests: mpsc::Sender<ReadRequest>,
  stopping: watch::Receiver<bool>,
}

impl ForkClient {
  pub(crate) fn new(
    base: Arc<ForkBase>,
    requests: mpsc::Sender<ReadRequest>,
    stopping: watch::Receiver<bool>,
  ) -> Self {
    Self {
      base,
      requests,
      stopping,
    }
  }

  pub fn base(&self) -> &ForkBase {
    &self.base
  }

  pub fn balance(&self, address: &AddressWithSpace) -> Result<U256, ForkReadError> {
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
    let (reply, response) = oneshot::channel();
    self.send(ReadRequest::StateValue { key, reply })?;
    self.receive(response)
  }

  pub fn storage_points_initialized(&self, address: &Address) -> Result<bool, ForkReadError> {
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

  pub fn cache_snapshot(&self) -> Result<ForkReadCacheSnapshot, ForkReadError> {
    let (reply, response) = oneshot::channel();
    self.send(ReadRequest::CacheSnapshot { reply })?;
    self.receive(response)
  }

  pub fn commitment(&self, epoch: BlockHeight) -> Result<ExecutionCommitment, ForkReadError> {
    let (reply, response) = oneshot::channel();
    self.send(ReadRequest::Commitment { epoch, reply })?;
    self.receive(response)
  }

  fn send(&self, request: ReadRequest) -> Result<(), ForkReadError> {
    if *self.stopping.borrow() {
      return Err(ForkReadError::Closed);
    }
    self
      .requests
      .blocking_send(request)
      .map_err(|_| self.disconnected_error())
  }

  fn receive<T>(
    &self,
    response: oneshot::Receiver<Result<T, ForkReadError>>,
  ) -> Result<T, ForkReadError> {
    response
      .blocking_recv()
      .map_err(|_| self.disconnected_error())?
  }

  fn disconnected_error(&self) -> ForkReadError {
    if *self.stopping.borrow() {
      ForkReadError::Closed
    } else {
      ForkReadError::ServiceStopped
    }
  }
}

pub(crate) enum ReadRequest {
  CacheSnapshot {
    reply: Reply<ForkReadCacheSnapshot>,
  },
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
