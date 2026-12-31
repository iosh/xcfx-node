//! Deterministic in-memory mock fork baseline for unit and integration tests.

use std::{
  collections::HashMap,
  num::NonZeroU64,
  sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
  },
  thread::JoinHandle,
};

use cfx_rpc_eth_types::Log as EspaceLog;
use cfx_types::{Address, H256, Space, U256};
use diem_types::block_info::PivotBlockDecision;
use primitives::{SkipInputCheck, StorageKeyWithSpace};
use tokio::sync::{mpsc, watch};

use crate::{
  base::{ForkAnchor, ForkBase, NetworkIdentity, SourceStatus},
  service::{ForkCacheConfig, ForkClient, ForkReadError, HistoryQuery, HistoryResult, ReadRequest},
  state::{StateKey, StateValue},
};

/// Returns a PoS-finalized test fork baseline (`epoch_height == latest_finalized`).
pub fn base() -> ForkBase {
  ForkBase {
    status: SourceStatus {
      latest_confirmed: 7,
      latest_finalized: 7,
      latest_checkpoint: 0,
    },
    anchor: ForkAnchor {
      network: NetworkIdentity {
        chain_id: 2029,
        espace_chain_id: 2030,
        network_id: 2029,
        genesis_hash: H256::zero(),
      },
      era_epoch_count: NonZeroU64::new(100).unwrap(),
      epoch_height: 7,
      pivot_hash: H256::from_low_u64_be(0xabc),
      pivot_block_number: 12,
      timestamp: 100,
      author: Address::zero(),
      header_gas_limit: 30_000_000.into(),
      base_price: None,
      pos_reference: Default::default(),
      pos_view: 0,
      pivot_decision: PivotBlockDecision {
        height: 0,
        block_hash: H256::zero(),
      },
    },
  }
}

/// Returns an unfinalized test fork baseline (`epoch_height > latest_finalized`).
pub fn unfinalized_base() -> ForkBase {
  let mut fork_base = base();
  fork_base.status.latest_finalized = fork_base.anchor.epoch_height - 1;
  fork_base
}

/// A fixed remote dataset for state/version tests; it performs no HTTP requests.
pub struct MockFork {
  pub client: ForkClient,
  pub initialization_reads: Arc<AtomicUsize>,
  reads: Arc<Mutex<HashMap<StateKey, usize>>>,
  stop: watch::Sender<bool>,
  task: Option<JoinHandle<()>>,
}

impl MockFork {
  pub fn new(
    values: Vec<(Vec<u8>, Option<StateValue>)>,
    initialization: Option<(Address, Result<bool, ForkReadError>)>,
  ) -> Self {
    Self::spawn(base(), values, initialization, None)
  }

  /// Serves the eSpace logs of a fixed fork origin without a live RPC endpoint.
  pub fn with_espace_logs(origin: ForkBase, logs: Vec<EspaceLog>) -> Self {
    Self::spawn(origin, Vec::new(), None, Some(logs.into()))
  }

  fn spawn(
    origin: ForkBase,
    values: Vec<(Vec<u8>, Option<StateValue>)>,
    initialization: Option<(Address, Result<bool, ForkReadError>)>,
    espace_logs: Option<Arc<[EspaceLog]>>,
  ) -> Self {
    let values = values
      .into_iter()
      .map(|(key, value)| {
        (
          StateKey::try_from(StorageKeyWithSpace::from_key_bytes::<SkipInputCheck>(&key)).unwrap(),
          value,
        )
      })
      .collect::<HashMap<_, _>>();
    let (requests, mut receiver) = mpsc::channel(64);
    let (stop, mut stopping) = watch::channel(false);
    let shared_cache = Arc::new(Mutex::new(crate::service::cache_for_test(
      ForkCacheConfig::new(0, 0),
    )));
    let origin_height = origin.anchor.epoch_height;
    let client = ForkClient::new(Arc::new(origin), shared_cache, requests, stopping.clone());
    let initialization_reads = Arc::new(AtomicUsize::new(0));
    let counts = Arc::clone(&initialization_reads);
    let reads = Arc::new(Mutex::new(HashMap::new()));
    let seen = Arc::clone(&reads);
    let task = std::thread::spawn(move || {
      let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
      runtime.block_on(async move {
        loop {
          tokio::select! {
            biased;
            _ = stopping.wait_for(|stopped| *stopped) => break,
            request = receiver.recv() => {
              let Some(request) = request else { break };
              match request {
                ReadRequest::History {
                  query: HistoryQuery::Logs { space: Space::Ethereum, epoch_height },
                  reply,
                } => {
                  assert_eq!(epoch_height, origin_height);
                  let logs = espace_logs.as_ref().expect("unexpected eSpace log request");
                  let _ = reply.send(Ok(HistoryResult::EspaceLogs(Arc::clone(logs))));
                }
                ReadRequest::StateValue { key, reply } => {
                  *seen.lock().unwrap().entry(key).or_default() += 1;
                  let _ = reply.send(Ok(values.get(&key).cloned().unwrap_or(None)));
                }
                ReadRequest::Balance { address, reply } => {
                  let value = values.get(&StateKey::Account(address))
                    .and_then(|entry| entry.as_ref())
                    .map_or(U256::zero(), |entry| entry.account().balance);
                  let _ = reply.send(Ok(value));
                }
                ReadRequest::StoragePointsInitialization { address, reply } => {
                  let (expected, result) = initialization
                    .as_ref()
                    .expect("unexpected storage-point initialization read");
                  assert_eq!(
                    &address, expected,
                    "initialization read must target the configured account"
                  );
                  counts.fetch_add(1, Ordering::SeqCst);
                  let _ = reply.send(result.clone());
                }
                _ => panic!("unexpected history request in a state test"),
              }
            }
          }
        }
      });
    });
    Self {
      client,
      initialization_reads,
      reads,
      stop,
      task: Some(task),
    }
  }

  pub fn state_reads(&self, key: StorageKeyWithSpace<'_>) -> usize {
    self
      .reads
      .lock()
      .unwrap()
      .get(&StateKey::try_from(key).unwrap())
      .copied()
      .unwrap_or(0)
  }
}

impl Drop for MockFork {
  fn drop(&mut self) {
    self.stop.send_replace(true);
    if let Some(task) = self.task.take() {
      let result = task.join();
      if !std::thread::panicking() {
        result.expect("mock fork worker panicked");
      }
    }
  }
}
