//! Background fork read service owning in-flight coalescing, bounded dispatch, and RPC tasks.

use std::{
  collections::{HashMap, VecDeque, hash_map::Entry},
  hash::Hash,
  sync::{Arc, Mutex},
};

use cfx_types::{Address, AddressSpaceUtil, AddressWithSpace, H256, U256};
use primitives::block::BlockHeight;
use tokio::{
  runtime::Handle,
  sync::{Semaphore, mpsc, watch},
  task::{JoinError, JoinHandle, JoinSet},
};
use xcfx_state::account::Account;

use crate::{
  base::{ExecutionCommitment, ForkBase},
  state::{StateKey, StateValue},
};

use super::{
  ForkEpochReceipts, ForkReadError,
  cache::{ForkCache, ForkCacheConfig, ForkCacheData, SharedForkCache},
  client::{ForkClient, ReadRequest, Reply},
  rpc::{
    FetchedStateValue, FetchedStoragePointsInitialization, ForkRpc, MAX_SUBTASK_CONCURRENCY,
    RemoteReader,
    history::{HistoryQuery, HistoryResult},
    lock_cache,
  },
};

// Saturation makes cache-miss callers wait; cache hits resolve directly on `ForkClient`.
const READ_QUEUE_CAPACITY: usize = 64;
const MAX_PENDING_WAITERS: usize = 256;
const MAX_CONCURRENT_RPC_TASKS: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HiddenWhitelistRead {
  pub epoch: BlockHeight,
  pub contract: Address,
  pub user: Address,
}

pub type HiddenWhitelistReadCallback = Box<dyn Fn(HiddenWhitelistRead) + Send>;

/// Owns service shutdown. Cloned clients cannot stop the service.
pub struct ForkReadTask {
  shutdown_tx: watch::Sender<bool>,
  task: Option<JoinHandle<Result<(), JoinError>>>,
}

impl ForkReadTask {
  pub fn spawn(
    rpc: ForkRpc,
    io: &Handle,
    config: ForkCacheConfig,
    on_hidden_whitelist_read: Option<HiddenWhitelistReadCallback>,
  ) -> (ForkClient, Self) {
    Self::spawn_with_cache(
      rpc,
      io,
      config,
      ForkCacheData::default(),
      on_hidden_whitelist_read,
    )
  }

  pub fn spawn_with_cache(
    rpc: ForkRpc,
    io: &Handle,
    config: ForkCacheConfig,
    cache: ForkCacheData,
    on_hidden_whitelist_read: Option<HiddenWhitelistReadCallback>,
  ) -> (ForkClient, Self) {
    let base = rpc.base_arc();
    Self::spawn_inner(base, Some(rpc), io, config, cache, on_hidden_whitelist_read)
  }

  pub fn spawn_offline(
    base: Arc<ForkBase>,
    io: &Handle,
    config: ForkCacheConfig,
    cache: ForkCacheData,
  ) -> (ForkClient, Self) {
    Self::spawn_inner(base, None, io, config, cache, None)
  }

  fn spawn_inner(
    base: Arc<ForkBase>,
    rpc: Option<ForkRpc>,
    io: &Handle,
    config: ForkCacheConfig,
    cache: ForkCacheData,
    on_hidden_whitelist_read: Option<HiddenWhitelistReadCallback>,
  ) -> (ForkClient, Self) {
    let (requests, receiver) = mpsc::channel(READ_QUEUE_CAPACITY);
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let cache = Arc::new(Mutex::new(ForkCache::with_seeded(config, cache)));
    let remote = rpc.map(|source| {
      Arc::new(RemoteReader::new(
        source,
        Arc::clone(&cache),
        Arc::new(Semaphore::new(MAX_SUBTASK_CONCURRENCY)),
      ))
    });
    let service = ForkService {
      base: Arc::clone(&base),
      remote,
      requests: receiver,
      shutdown_rx: shutdown_rx.clone(),
      cache: Arc::clone(&cache),
      pending: PendingReads::default(),
      queued: VecDeque::new(),
      reads: JoinSet::new(),
      on_hidden_whitelist_read,
    };
    let task = io.spawn(service.run());
    (
      ForkClient::new(base, cache, requests, shutdown_rx),
      Self {
        shutdown_tx,
        task: Some(task),
      },
    )
  }

  pub fn is_finished(&self) -> bool {
    self.task.as_ref().is_none_or(JoinHandle::is_finished)
  }

  pub fn request_shutdown(&self) {
    self.shutdown_tx.send_replace(true);
  }

  /// Retains the join handle if this wait is cancelled.
  pub async fn shutdown(&mut self) -> Result<(), JoinError> {
    self.request_shutdown();
    let Some(task) = self.task.as_mut() else {
      return Ok(());
    };
    let result = match task.await {
      Ok(result) => result,
      Err(error) => Err(error),
    };
    self.task = None;
    result
  }
}

impl Drop for ForkReadTask {
  fn drop(&mut self) {
    self.request_shutdown();
  }
}

enum PendingRpc {
  History(HistoryQuery),
  Balance(AddressWithSpace),
  StateValue(StateKey),
  StoragePointsInitialization {
    address: Address,
    account: Option<Arc<Account>>,
  },
  BlockHashes(BlockHeight),
  Receipts {
    epoch: BlockHeight,
    include_espace: bool,
  },
  Commitment(BlockHeight),
}

struct ForkService {
  base: Arc<ForkBase>,
  remote: Option<Arc<RemoteReader>>,
  requests: mpsc::Receiver<ReadRequest>,
  shutdown_rx: watch::Receiver<bool>,
  cache: SharedForkCache,
  pending: PendingReads,
  queued: VecDeque<PendingRpc>,
  reads: JoinSet<CompletedRead>,
  on_hidden_whitelist_read: Option<HiddenWhitelistReadCallback>,
}

impl ForkService {
  async fn run(mut self) -> Result<(), JoinError> {
    let outcome = loop {
      let accepting = self.pending.waiter_count < MAX_PENDING_WAITERS;
      tokio::select! {
        biased;
        // Keep the select output from borrowing the watch receiver.
        _ = async {
          drop(self.shutdown_rx.wait_for(|stopped| *stopped).await);
        } => break Ok(()),
        completed = self.reads.join_next(), if !self.reads.is_empty() => {
          let completed = match completed.expect("a nonempty read set must yield a task") {
            Ok(completed) => completed,
            Err(error) => break Err(error),
          };
          self.complete_read(completed);
        }
        request = self.requests.recv(), if accepting => {
          let Some(request) = request else {
            break Ok(());
          };
          self.start_read(request);
        }
      }
    };

    // Release blocked senders and reply receivers before waiting for RPC cleanup.
    drop(self.requests);
    drop(self.queued);
    drop(self.pending);
    self.reads.shutdown().await;
    outcome
  }

  fn start_read(&mut self, request: ReadRequest) {
    match request {
      ReadRequest::History { query, reply } => {
        if self.remote.is_none() {
          let _ = reply.send(Err(ForkReadError::OfflineUnavailable));
          return;
        }
        if register_waiter(
          &mut self.pending.history,
          &mut self.pending.waiter_count,
          query.clone(),
          reply,
        ) {
          self.enqueue_rpc(PendingRpc::History(query));
        }
      }
      ReadRequest::Balance { address, reply } => {
        if let Some(value) = lock_cache(&self.cache).balance(&address) {
          let _ = reply.send(Ok(value));
          return;
        }
        if self.remote.is_none() {
          let _ = reply.send(Err(ForkReadError::OfflineUnavailable));
          return;
        }
        if register_waiter(
          &mut self.pending.balances,
          &mut self.pending.waiter_count,
          address,
          reply,
        ) {
          self.enqueue_rpc(PendingRpc::Balance(address));
        }
      }
      ReadRequest::StateValue { key, reply } => {
        if let Some(value) = lock_cache(&self.cache).state_value(&key) {
          let _ = reply.send(Ok(value));
          return;
        }
        if self.remote.is_none() {
          let _ = reply.send(Err(ForkReadError::OfflineUnavailable));
          return;
        }
        if register_waiter(
          &mut self.pending.state_values,
          &mut self.pending.waiter_count,
          key,
          reply,
        ) {
          self.enqueue_rpc(PendingRpc::StateValue(key));
        }
      }
      ReadRequest::StoragePointsInitialization { address, reply } => {
        let account = match lock_cache(&self.cache).resolve_storage_points_initialized(&address) {
          Ok(value) => {
            let _ = reply.send(Ok(value));
            return;
          }
          Err(account) => account,
        };
        if self.remote.is_none() {
          let _ = reply.send(Err(ForkReadError::OfflineUnavailable));
          return;
        }
        if register_waiter(
          &mut self.pending.storage_points_initializations,
          &mut self.pending.waiter_count,
          address,
          reply,
        ) {
          self.enqueue_rpc(PendingRpc::StoragePointsInitialization { address, account });
        }
      }
      ReadRequest::BlockHashes { epoch, reply } => {
        if self.remote.is_none() {
          let _ = reply.send(Err(ForkReadError::OfflineUnavailable));
          return;
        }
        if register_waiter(
          &mut self.pending.block_hashes,
          &mut self.pending.waiter_count,
          epoch,
          reply,
        ) {
          self.enqueue_rpc(PendingRpc::BlockHashes(epoch));
        }
      }
      ReadRequest::Receipts {
        epoch,
        include_espace,
        reply,
      } => {
        if self.remote.is_none() {
          let _ = reply.send(Err(ForkReadError::OfflineUnavailable));
          return;
        }
        if register_waiter(
          &mut self.pending.receipts,
          &mut self.pending.waiter_count,
          (epoch, include_espace),
          reply,
        ) {
          self.enqueue_rpc(PendingRpc::Receipts {
            epoch,
            include_espace,
          });
        }
      }
      ReadRequest::Commitment { epoch, reply } => {
        if let Some(value) = lock_cache(&self.cache).commitment(epoch) {
          let _ = reply.send(Ok(value));
          return;
        }
        if self.remote.is_none() {
          let _ = reply.send(Err(ForkReadError::OfflineUnavailable));
          return;
        }
        if register_waiter(
          &mut self.pending.commitments,
          &mut self.pending.waiter_count,
          epoch,
          reply,
        ) {
          self.enqueue_rpc(PendingRpc::Commitment(epoch));
        }
      }
    }
  }

  fn enqueue_rpc(&mut self, task: PendingRpc) {
    self.queued.push_back(task);
    self.dispatch_queued();
  }

  /// Dispatches queued RPCs up to `MAX_CONCURRENT_RPC_TASKS`, discarding any queued
  /// key whose waiters have all been cancelled so no remote RPC is wasted.
  fn dispatch_queued(&mut self) {
    let Some(remote) = self.remote.clone() else {
      return;
    };
    while self.reads.len() < MAX_CONCURRENT_RPC_TASKS {
      let Some(task) = self.queued.pop_front() else {
        break;
      };
      if self.prune_if_cancelled(&task) {
        continue;
      }
      let remote = Arc::clone(&remote);
      match task {
        PendingRpc::History(query) => {
          self.reads.spawn(async move {
            let result = remote.history(query.clone()).await;
            CompletedRead::History { query, result }
          });
        }
        PendingRpc::Balance(address) => {
          self.reads.spawn(async move {
            let result = remote.balance(address).await;
            CompletedRead::Balance { address, result }
          });
        }
        PendingRpc::StateValue(key) => {
          self.reads.spawn(async move {
            let result = remote.state_value(key).await;
            CompletedRead::StateValue { key, result }
          });
        }
        PendingRpc::StoragePointsInitialization { address, account } => {
          self.reads.spawn(async move {
            let result = remote.storage_points_initialized(address, account).await;
            CompletedRead::StoragePointsInitialization { address, result }
          });
        }
        PendingRpc::BlockHashes(epoch) => {
          self.reads.spawn(async move {
            let result = remote.block_hashes(epoch).await;
            CompletedRead::BlockHashes { epoch, result }
          });
        }
        PendingRpc::Receipts {
          epoch,
          include_espace,
        } => {
          self.reads.spawn(async move {
            let result = remote.receipts(epoch, include_espace).await;
            CompletedRead::Receipts {
              epoch,
              include_espace,
              result,
            }
          });
        }
        PendingRpc::Commitment(epoch) => {
          self.reads.spawn(async move {
            let result = remote.commitment(epoch).await;
            CompletedRead::Commitment { epoch, result }
          });
        }
      }
    }
  }

  fn prune_if_cancelled(&mut self, task: &PendingRpc) -> bool {
    match task {
      PendingRpc::History(query) => prune_cancelled(
        &mut self.pending.history,
        &mut self.pending.waiter_count,
        query,
      ),
      PendingRpc::Balance(address) => prune_cancelled(
        &mut self.pending.balances,
        &mut self.pending.waiter_count,
        address,
      ),
      PendingRpc::StateValue(key) => prune_cancelled(
        &mut self.pending.state_values,
        &mut self.pending.waiter_count,
        key,
      ),
      PendingRpc::StoragePointsInitialization { address, .. } => prune_cancelled(
        &mut self.pending.storage_points_initializations,
        &mut self.pending.waiter_count,
        address,
      ),
      PendingRpc::BlockHashes(epoch) => prune_cancelled(
        &mut self.pending.block_hashes,
        &mut self.pending.waiter_count,
        epoch,
      ),
      PendingRpc::Receipts {
        epoch,
        include_espace,
      } => prune_cancelled(
        &mut self.pending.receipts,
        &mut self.pending.waiter_count,
        &(*epoch, *include_espace),
      ),
      PendingRpc::Commitment(epoch) => prune_cancelled(
        &mut self.pending.commitments,
        &mut self.pending.waiter_count,
        epoch,
      ),
    }
  }

  fn complete_read(&mut self, completed: CompletedRead) {
    match completed {
      CompletedRead::History { query, result } => {
        reply_to_waiters(
          &mut self.pending.history,
          &mut self.pending.waiter_count,
          &query,
          result,
        );
      }
      CompletedRead::Balance { address, result } => {
        if let Ok(value) = &result {
          lock_cache(&self.cache).insert_balance(address, *value);
        }
        reply_to_waiters(
          &mut self.pending.balances,
          &mut self.pending.waiter_count,
          &address,
          result,
        );
      }
      CompletedRead::StateValue { key, result } => {
        let reply_result = match result {
          Ok(fetched) => {
            {
              let mut cache = lock_cache(&self.cache);
              cache.insert_state_value(key, fetched.value.clone());
              if let Some((code_key, code_value)) = fetched.backfill_code {
                cache.insert_state_value(code_key, Some(code_value));
              }
            }
            if let (
              Some(on_hidden_whitelist_read),
              StateKey::SponsorWhitelist { contract, user },
              Some(StateValue::HiddenWhitelistEntry),
            ) = (&self.on_hidden_whitelist_read, key, &fetched.value)
            {
              on_hidden_whitelist_read(HiddenWhitelistRead {
                epoch: self.base.anchor.epoch_height,
                contract,
                user,
              });
            }
            Ok(fetched.value)
          }
          Err(error) => Err(error),
        };
        reply_to_waiters(
          &mut self.pending.state_values,
          &mut self.pending.waiter_count,
          &key,
          reply_result,
        );
      }
      CompletedRead::StoragePointsInitialization { address, result } => {
        let reply_result = match result {
          Ok(fetched) => {
            let mut cache = lock_cache(&self.cache);
            cache.insert_storage_points_initialized(address, fetched.initialized);
            if let Some(account_value) = fetched.fetched_account {
              cache.insert_state_value(
                StateKey::Account(address.with_native_space()),
                account_value,
              );
            }
            Ok(fetched.initialized)
          }
          Err(error) => Err(error),
        };
        reply_to_waiters(
          &mut self.pending.storage_points_initializations,
          &mut self.pending.waiter_count,
          &address,
          reply_result,
        );
      }
      CompletedRead::BlockHashes { epoch, result } => {
        reply_to_waiters(
          &mut self.pending.block_hashes,
          &mut self.pending.waiter_count,
          &epoch,
          result,
        );
      }
      CompletedRead::Receipts {
        epoch,
        include_espace,
        result,
      } => {
        reply_to_waiters(
          &mut self.pending.receipts,
          &mut self.pending.waiter_count,
          &(epoch, include_espace),
          result,
        );
      }
      CompletedRead::Commitment { epoch, result } => {
        if let Ok(value) = &result {
          lock_cache(&self.cache).insert_commitment(epoch, value.clone());
        }
        reply_to_waiters(
          &mut self.pending.commitments,
          &mut self.pending.waiter_count,
          &epoch,
          result,
        );
      }
    }
    self.dispatch_queued();
  }
}

enum CompletedRead {
  History {
    query: HistoryQuery,
    result: Result<HistoryResult, ForkReadError>,
  },
  Balance {
    address: AddressWithSpace,
    result: Result<U256, ForkReadError>,
  },
  StateValue {
    key: StateKey,
    result: Result<FetchedStateValue, ForkReadError>,
  },
  StoragePointsInitialization {
    address: Address,
    result: Result<FetchedStoragePointsInitialization, ForkReadError>,
  },
  BlockHashes {
    epoch: BlockHeight,
    result: Result<Arc<[H256]>, ForkReadError>,
  },
  Receipts {
    epoch: BlockHeight,
    include_espace: bool,
    result: Result<Arc<ForkEpochReceipts>, ForkReadError>,
  },
  Commitment {
    epoch: BlockHeight,
    result: Result<ExecutionCommitment, ForkReadError>,
  },
}

#[derive(Default)]
struct PendingReads {
  waiter_count: usize,
  history: HashMap<HistoryQuery, Vec<Reply<HistoryResult>>>,
  balances: HashMap<AddressWithSpace, Vec<Reply<U256>>>,
  state_values: HashMap<StateKey, Vec<Reply<Option<StateValue>>>>,
  storage_points_initializations: HashMap<Address, Vec<Reply<bool>>>,
  block_hashes: HashMap<BlockHeight, Vec<Reply<Arc<[H256]>>>>,
  receipts: HashMap<(BlockHeight, bool), Vec<Reply<Arc<ForkEpochReceipts>>>>,
  commitments: HashMap<BlockHeight, Vec<Reply<ExecutionCommitment>>>,
}

// Only the first waiter for a key starts RPC; every waiter occupies capacity.
fn register_waiter<K: Eq + Hash, T>(
  pending: &mut HashMap<K, Vec<Reply<T>>>,
  waiter_count: &mut usize,
  key: K,
  reply: Reply<T>,
) -> bool {
  if reply.is_closed() {
    return false;
  }
  *waiter_count += 1;
  match pending.entry(key) {
    Entry::Occupied(mut entry) => {
      entry.get_mut().push(reply);
      false
    }
    Entry::Vacant(entry) => {
      entry.insert(vec![reply]);
      true
    }
  }
}

fn prune_cancelled<K: Eq + Hash, T>(
  pending: &mut HashMap<K, Vec<Reply<T>>>,
  waiter_count: &mut usize,
  key: &K,
) -> bool {
  let Some(waiters) = pending.get(key) else {
    return true;
  };
  if waiters.iter().all(Reply::is_closed) {
    let removed = pending
      .remove(key)
      .expect("present pending entry must be removable");
    *waiter_count -= removed.len();
    true
  } else {
    false
  }
}

fn reply_to_waiters<K: Eq + Hash, T: Clone>(
  pending: &mut HashMap<K, Vec<Reply<T>>>,
  waiter_count: &mut usize,
  key: &K,
  result: Result<T, ForkReadError>,
) {
  let replies = pending
    .remove(key)
    .expect("a completed fork read must have registered waiters");
  *waiter_count -= replies.len();
  for reply in replies {
    let _ = reply.send(result.clone());
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::service::tests::rpc;
  use alloy_transport::mock::Asserter;
  use cfx_rpc_cfx_types::RpcAddress;
  use cfx_types::AddressSpaceUtil;
  use tokio::sync::oneshot;
  use xcfx_state::account::{Account, StoragePointsState};

  fn service(responses: &Asserter) -> ForkService {
    let (_, requests) = mpsc::channel(READ_QUEUE_CAPACITY);
    let (_, shutdown_rx) = watch::channel(false);
    let cache = Arc::new(Mutex::new(ForkCache::new(ForkCacheConfig::default())));
    let source = rpc(responses);
    let base = source.base_arc();
    let remote = RemoteReader::new(
      source,
      Arc::clone(&cache),
      Arc::new(Semaphore::new(MAX_SUBTASK_CONCURRENCY)),
    );
    ForkService {
      base,
      remote: Some(Arc::new(remote)),
      requests,
      shutdown_rx,
      cache,
      pending: PendingReads::default(),
      queued: VecDeque::new(),
      reads: JoinSet::new(),
      on_hidden_whitelist_read: None,
    }
  }

  fn read_flag(
    service: &mut ForkService,
    address: Address,
  ) -> oneshot::Receiver<Result<bool, ForkReadError>> {
    let (reply, response) = oneshot::channel();
    service.start_read(ReadRequest::StoragePointsInitialization { address, reply });
    response
  }

  fn absent_account(responses: &Asserter) {
    // Finalized test base skips surrounding pivot revalidation; only cfx_getAdmin runs.
    responses.push_success(&Option::<RpcAddress>::None);
  }

  async fn complete(service: &mut ForkService) {
    let completed = service.reads.join_next().await.unwrap().unwrap();
    service.complete_read(completed);
  }

  #[tokio::test]
  async fn initialization_requests_coalesce_cache_false_and_backfill_account() {
    let responses = Asserter::new();
    let mut service = service(&responses);
    let address = Address::from([0x80; 20]);
    absent_account(&responses);
    // Register before yielding so the two calls overlap deterministically.
    let first = read_flag(&mut service, address);
    let second = read_flag(&mut service, address);
    assert_eq!(service.reads.len(), 1);
    complete(&mut service).await;
    assert!(!first.await.unwrap().unwrap());
    assert!(!second.await.unwrap().unwrap());
    // The fetched absent account must also be backfilled into the state cache.
    assert_eq!(
      lock_cache(&service.cache).state_value(&StateKey::Account(address.with_native_space())),
      Some(None)
    );
    assert!(!read_flag(&mut service, address).await.unwrap().unwrap());
    assert!(service.reads.is_empty());
    assert_eq!(service.pending.waiter_count, 0);
    assert!(responses.read_q().is_empty());
  }

  #[tokio::test]
  async fn initialization_errors_are_shared_but_not_cached() {
    let responses = Asserter::new();
    let mut service = service(&responses);
    let address = Address::from([0x80; 20]);
    responses.push_failure_msg("state temporarily unavailable");
    let first = read_flag(&mut service, address);
    let second = read_flag(&mut service, address);
    complete(&mut service).await;
    assert!(matches!(first.await.unwrap(), Err(ForkReadError::Rpc(_))));
    assert!(matches!(second.await.unwrap(), Err(ForkReadError::Rpc(_))));

    absent_account(&responses);
    let retry = read_flag(&mut service, address);
    complete(&mut service).await;
    assert!(!retry.await.unwrap().unwrap());
    assert!(!read_flag(&mut service, address).await.unwrap().unwrap());
    assert!(service.reads.is_empty());
    assert!(responses.read_q().is_empty());
  }

  #[tokio::test]
  async fn known_cached_accounts_resolve_without_a_probe() {
    for initialized in [false, true] {
      let responses = Asserter::new();
      let mut service = service(&responses);
      let address = Address::from([0x80; 20]);
      let mut account = Account::new_empty(&address.with_native_space());
      account.sponsor_info.storage_points = if initialized {
        StoragePointsState::Initialized(Default::default())
      } else {
        StoragePointsState::Uninitialized
      };
      lock_cache(&service.cache).insert_state_value(
        StateKey::Account(address.with_native_space()),
        Some(StateValue::Account(Arc::new(account))),
      );
      assert_eq!(
        read_flag(&mut service, address).await.unwrap().unwrap(),
        initialized
      );
      assert!(service.reads.is_empty());
      assert!(responses.read_q().is_empty());
    }
  }

  #[tokio::test]
  async fn bounded_dispatch_caps_in_flight_rpcs_and_prunes_cancelled_queued_keys() {
    let responses = Asserter::new();
    let mut service = service(&responses);

    // Enqueue MAX_CONCURRENT_RPC_TASKS active reads + 2 queued reads (one cancelled, one live).
    let mut active_receivers = Vec::new();
    for i in 0..MAX_CONCURRENT_RPC_TASKS {
      let mut bytes = [0u8; 20];
      bytes[19] = (i + 1) as u8;
      responses.push_success(&U256::from(i as u64 + 1));
      let (reply, rx) = oneshot::channel();
      service.start_read(ReadRequest::Balance {
        address: Address::from(bytes).with_native_space(),
        reply,
      });
      active_receivers.push(rx);
    }
    assert_eq!(service.reads.len(), MAX_CONCURRENT_RPC_TASKS);

    // Queue one request and drop its receiver before dispatch; no mock response is pushed for it.
    let (cancelled_reply, cancelled_rx) = oneshot::channel();
    service.start_read(ReadRequest::Balance {
      address: Address::from([0xee; 20]).with_native_space(),
      reply: cancelled_reply,
    });
    drop(cancelled_rx);

    // Queue one live request; push a response only for this live request.
    responses.push_success(&U256::from(999u64));
    let (live_reply, live_rx) = oneshot::channel();
    service.start_read(ReadRequest::Balance {
      address: Address::from([0xff; 20]).with_native_space(),
      reply: live_reply,
    });
    assert_eq!(service.reads.len(), MAX_CONCURRENT_RPC_TASKS);
    assert_eq!(service.queued.len(), 2);

    while !service.reads.is_empty() {
      complete(&mut service).await;
    }

    assert!(service.queued.is_empty());
    assert_eq!(service.pending.waiter_count, 0);
    for (i, rx) in active_receivers.into_iter().enumerate() {
      assert_eq!(rx.await.unwrap().unwrap(), U256::from(i as u64 + 1));
    }
    assert_eq!(live_rx.await.unwrap().unwrap(), U256::from(999u64));
    assert!(responses.read_q().is_empty());
  }

  #[tokio::test]
  async fn stopped_service_rejects_initialization_reads() {
    let responses = Asserter::new();
    let (client, mut task) = ForkReadTask::spawn(
      rpc(&responses),
      &Handle::current(),
      ForkCacheConfig::default(),
      None,
    );
    task.shutdown().await.unwrap();
    let result = tokio::task::spawn_blocking(move || {
      client.storage_points_initialized(&Address::from([0x80; 20]))
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(ForkReadError::Closed)));
  }
}
