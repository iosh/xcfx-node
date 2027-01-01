//! State files and the typed boundary between persisted data and the Runtime.

mod fork_codec;
mod io;
mod mpt_codec;
mod restore;
mod schema;

use std::{
  collections::HashSet,
  fmt,
  path::{Path, PathBuf},
  sync::Arc,
  time::{Duration, Instant},
};

use cfx_types::{H256, Space};
use imbl::OrdMap;
use thiserror::Error;

use crate::{
  ChainIds, NodeConfig,
  block_producer::RuntimeBlock,
  chain::{EpochExecutionView, latest_state_height},
  runtime::{EpochPositions, NodeRuntime, RuntimeConfig, RuntimeSnapshot},
};
use xcfx_execution::chain_spec::ChainSpec;
use xcfx_fork::{
  base::ForkBase,
  service::{ForkCacheData, ForkCacheSnapshot, ForkClient},
};

use fork_codec::{StoredForkBase, StoredForkCache, StoredForkEpoch};
use mpt_codec::StoredMptEntry;
use restore::RestorableStates;
use schema::{
  FORMAT_VERSION, StateFile, StateMode, StoredBlock, StoredControl, StoredEnvironment, StoredEpoch,
  StoredExecutedEpoch, StoredPool, StoredPositions, StoredStates,
};

/// File loading and saving options for a node instance.
///
/// Relative paths are resolved at startup.
#[derive(Clone, Debug, Default)]
pub struct StateFileConfig {
  /// Read this file before starting execution.
  pub load_path: Option<PathBuf>,
  /// Save to this file periodically and at shutdown.
  pub dump_path: Option<PathBuf>,
  /// Start with a fresh chain if the configured input file is missing.
  pub load_if_exists: bool,
  /// Omit for 60 seconds, or use zero to save only at shutdown.
  pub dump_interval: Option<Duration>,
  /// Save every retained state version, including ordinary historical states.
  pub preserve_historical_states: bool,
}

impl StateFileConfig {
  pub(crate) fn validate(&self) -> Result<(), &'static str> {
    if [&self.load_path, &self.dump_path]
      .into_iter()
      .flatten()
      .any(|path| path.as_os_str().is_empty())
    {
      return Err("state paths must be nonempty");
    }
    if self.dump_interval.is_some() && self.dump_path.is_none() {
      return Err("a state interval requires a dump path");
    }
    if self
      .periodic_interval()
      .is_some_and(|period| Instant::now().checked_add(period).is_none())
    {
      return Err("state interval is too large");
    }
    Ok(())
  }

  pub(crate) fn make_paths_absolute(&mut self) -> std::io::Result<()> {
    let same_path = self.load_path.as_deref().map(Path::as_os_str)
      == self.dump_path.as_deref().map(Path::as_os_str);
    if let Some(path) = &mut self.load_path {
      *path = std::path::absolute(path.as_path())?;
    }
    if same_path {
      self.dump_path.clone_from(&self.load_path);
    } else if let Some(path) = &mut self.dump_path {
      *path = std::path::absolute(path.as_path())?;
    }
    Ok(())
  }

  pub(crate) fn periodic_interval(&self) -> Option<Duration> {
    self.dump_path.as_ref()?;
    let interval = self.dump_interval.unwrap_or(Duration::from_secs(60));
    (!interval.is_zero()).then_some(interval)
  }
}

/// Failure to load a state file before the node is started.
#[derive(Error)]
pub enum StateLoadError {
  #[error("could not read the state file")]
  Io(#[source] std::io::Error),
  #[error("state file could not be decoded")]
  Decode(#[source] serde_json::Error),
  #[error("unsupported state file version {0}")]
  UnsupportedVersion(u32),
  #[error("state file execution rules differ from this node")]
  SpecMismatch,
  #[error("state file conflicts with startup configuration: {0}")]
  IncompatibleConfig(&'static str),
  #[error("invalid state file: {0}")]
  Integrity(&'static str),
}

impl fmt::Debug for StateLoadError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self, formatter)
  }
}

/// Failure to capture or write a state file.
#[derive(Error)]
pub enum StateDumpError {
  #[error("no state dump path is configured")]
  NotConfigured,
  #[error("state dump path must be nonempty")]
  EmptyPath,
  #[error("state capture failed: {0}")]
  Node(#[from] crate::RequestError),
  #[error("could not write the state file")]
  Io(#[source] std::io::Error),
  #[error("state file could not be encoded")]
  Encode(#[source] serde_json::Error),
  #[error("the state writer stopped unexpectedly")]
  WriterStopped(#[source] tokio::task::JoinError),
  #[error("state capture failed: {0}")]
  Capture(&'static str),
}

impl fmt::Debug for StateDumpError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self, formatter)
  }
}

/// Minimum contiguous state window and fixed anchors shared by export and restore validation.
struct StateRetentionWindow {
  origin: u64,
  head: u64,
  lower: u64,
  pinned: [u64; 4],
}

impl StateRetentionWindow {
  fn new(origin: u64, head: u64, positions: EpochPositions) -> Self {
    let latest = latest_state_height(origin, head);
    let lower = origin.max(
      latest
        .min(positions.confirmed.height)
        .min(positions.reorg_boundary()),
    );
    Self {
      origin,
      head,
      lower,
      pinned: positions.pinned_heights(origin),
    }
  }

  fn retains(&self, height: u64, preserve_historical_states: bool) -> bool {
    preserve_historical_states || height >= self.lower || self.pinned.contains(&height)
  }

  fn validate_complete(
    &self,
    states: &OrdMap<u64, Arc<EpochExecutionView>>,
  ) -> Result<(), StateLoadError> {
    let required = self
      .head
      .checked_sub(self.lower)
      .and_then(|count| count.checked_add(1))
      .ok_or(StateLoadError::Integrity("invalid state window bounds"))?;
    if !states.contains_key(&self.origin)
      || states.range(self.lower..=self.head).count() as u64 != required
    {
      return Err(StateLoadError::Integrity(
        "state versions are missing from the safe history window",
      ));
    }
    Ok(())
  }
}

/// Mode-independent persisted payload kept intact until `restore` consumes it.
struct StateFileBody {
  spec_fingerprint: H256,
  epoch_positions: StoredPositions,
  production_environment: StoredEnvironment,
  epochs: Vec<StoredEpoch>,
  detached_blocks: Vec<StoredBlock>,
  state_overlay: Vec<StoredControl>,
  transaction_pool: StoredPool,
}

/// A validated Local state file ready to restore a `NodeRuntime`.
pub(crate) struct PendingLocalState {
  chain_ids: ChainIds,
  body: StateFileBody,
  states: Vec<StoredMptEntry>,
}

impl PendingLocalState {
  pub(crate) fn restore(self, config: RuntimeConfig) -> Result<NodeRuntime, StateLoadError> {
    restore::load(self.body, RestorableStates::Local(self.states), config)
  }
}

/// A validated Fork state file with its restored origin and seed cache extracted once.
pub(crate) struct PendingForkState {
  chain_ids: ChainIds,
  base: ForkBase,
  seed: ForkCacheData,
  body: StateFileBody,
  states: Vec<StoredForkEpoch>,
}

impl PendingForkState {
  pub(crate) fn into_parts(self) -> (ForkBase, ForkCacheData, PendingForkRestore) {
    (
      self.base,
      self.seed,
      PendingForkRestore {
        body: self.body,
        states: self.states,
      },
    )
  }
}

/// Consuming handle that restores a Fork `NodeRuntime` once its read task is live.
pub(crate) struct PendingForkRestore {
  body: StateFileBody,
  states: Vec<StoredForkEpoch>,
}

impl PendingForkRestore {
  pub(crate) fn restore(
    self,
    config: RuntimeConfig,
    client: ForkClient,
  ) -> Result<NodeRuntime, StateLoadError> {
    restore::load(
      self.body,
      RestorableStates::Fork {
        client,
        entries: self.states,
      },
      config,
    )
  }
}

/// A decoded state file partitioned by mode so mode/payload mismatches cannot occur downstream.
pub(crate) enum LoadedStateFile {
  Local(Box<PendingLocalState>),
  Fork(Box<PendingForkState>),
}

impl LoadedStateFile {
  pub(crate) fn read(config: &StateFileConfig) -> Result<Option<Self>, StateLoadError> {
    let Some(path) = &config.load_path else {
      return Ok(None);
    };
    let Some(file) = io::read_state_file(path, config.load_if_exists)? else {
      return Ok(None);
    };
    Ok(Some(Self::from_file(file)?))
  }

  fn from_file(file: StateFile) -> Result<Self, StateLoadError> {
    let chain_ids = ChainIds::from(&file.chain_identity);
    let body = StateFileBody {
      spec_fingerprint: file.spec_fingerprint,
      epoch_positions: file.epoch_positions,
      production_environment: file.production_environment,
      epochs: file.epochs,
      detached_blocks: file.detached_blocks,
      state_overlay: file.state_overlay,
      transaction_pool: file.transaction_pool,
    };

    match (file.mode, file.states) {
      (StateMode::Local, StoredStates::Mpt { entries }) => {
        if file.fork_base.is_some() || file.fork_read_cache.is_some() {
          return Err(StateLoadError::Integrity(
            "Local state file contains Fork data",
          ));
        }
        Ok(Self::Local(Box::new(PendingLocalState {
          chain_ids,
          body,
          states: entries,
        })))
      }
      (StateMode::Fork, StoredStates::Fork { entries }) => {
        let base = file
          .fork_base
          .ok_or(StateLoadError::Integrity("Fork origin is missing"))?
          .restore()?;
        let seed = file
          .fork_read_cache
          .map(|cache| cache.restore(base.anchor.epoch_height))
          .transpose()?
          .unwrap_or_default();
        Ok(Self::Fork(Box::new(PendingForkState {
          chain_ids,
          base,
          seed,
          body,
          states: entries,
        })))
      }
      _ => Err(StateLoadError::Integrity(
        "state versions do not match the file mode",
      )),
    }
  }

  pub(crate) fn chain_ids(&self, config: &NodeConfig) -> Result<ChainIds, StateLoadError> {
    let ids = match self {
      Self::Local(local) => local.chain_ids,
      Self::Fork(fork) => fork.chain_ids,
    };
    if config.chain_id.is_some_and(|id| id != ids.chain_id)
      || config
        .espace_chain_id
        .is_some_and(|id| id != ids.espace_chain_id)
      || config.network_id.is_some_and(|id| id != ids.network_id)
    {
      return Err(StateLoadError::IncompatibleConfig(
        "chain identity differs from the file",
      ));
    }
    if matches!(self, Self::Local(_)) && config.fork.is_some() {
      return Err(StateLoadError::IncompatibleConfig(
        "a Local state file cannot be loaded with a Fork endpoint",
      ));
    }
    Ok(ids)
  }
}

/// Everything the writer needs from one worker operation.
pub(crate) struct StateDump {
  spec: Arc<ChainSpec>,
  snapshot: RuntimeSnapshot,
  window: StateRetentionWindow,
  fork: Option<(StoredForkBase, ForkCacheSnapshot)>,
}

impl StateDump {
  pub(crate) fn capture(runtime: &NodeRuntime) -> Result<Self, StateDumpError> {
    let (spec, snapshot) = runtime.capture_snapshot();
    let (origin, rest) = snapshot
      .epochs
      .split_first()
      .expect("committed history must have an origin");
    let head = rest.last().unwrap_or(origin);
    let window = StateRetentionWindow::new(
      origin.epoch_height(),
      head.epoch_height(),
      snapshot.epoch_positions,
    );
    // The origin pins the client, but later reads can evict entries and a reset
    // can stop the service before the writer runs.
    let fork = if let Some(client) = origin.fork_client() {
      let cache = client
        .export_cache()
        .map_err(|_| StateDumpError::Capture("Fork read cache is unavailable"))?;
      Some((client.base().into(), cache))
    } else {
      None
    };
    Ok(Self {
      spec,
      snapshot,
      window,
      fork,
    })
  }

  pub(crate) fn write(
    self,
    path: &Path,
    preserve_historical_states: bool,
  ) -> Result<PathBuf, StateDumpError> {
    // Release the history and its fork client before compression and disk I/O.
    let file = build_state_file(self, preserve_historical_states)?;
    io::write_file(path, &file)
  }
}

fn build_state_file(
  dump: StateDump,
  preserve_historical_states: bool,
) -> Result<StateFile, StateDumpError> {
  let StateDump {
    spec,
    snapshot,
    window,
    fork,
  } = dump;
  let versions = snapshot.states.iter().filter_map(|(height, view)| {
    let height = *height;
    window
      .retains(height, preserve_historical_states)
      .then_some((height, view.state().version.as_ref()))
  });
  let mut active_hashes = HashSet::new();
  let epochs = snapshot
    .epochs
    .iter()
    .map(|epoch| {
      let Some(artifacts) = epoch.artifacts() else {
        return Ok(StoredEpoch::ForkBase {
          height: epoch.epoch_height(),
        });
      };
      active_hashes.extend(artifacts.all_blocks().map(RuntimeBlock::hash));
      Ok(StoredEpoch::Executed(StoredExecutedEpoch::capture(
        artifacts,
        epoch.deferred_state_validity(),
      )?))
    })
    .collect::<Result<_, StateDumpError>>()?;
  let detached_blocks = snapshot
    .graph
    .blocks()
    .filter(|block| !active_hashes.contains(&block.hash()))
    .map(StoredBlock::capture)
    .collect::<Result<_, _>>()?;
  let params = spec.machine().params();
  let chain_identity = ChainIds {
    chain_id: params.chain_id(0, Space::Native),
    espace_chain_id: params.chain_id(0, Space::Ethereum),
    network_id: params.network_id,
  }
  .into();
  let (mode, fork_base, fork_read_cache, states) = match fork {
    Some((base, cache)) => (
      StateMode::Fork,
      Some(base),
      Some(StoredForkCache::from(cache.into_data())),
      StoredStates::Fork {
        entries: fork_codec::capture(versions)?,
      },
    ),
    None => (
      StateMode::Local,
      None,
      None,
      StoredStates::Mpt {
        entries: mpt_codec::capture(versions)?,
      },
    ),
  };
  Ok(StateFile {
    format_version: FORMAT_VERSION,
    spec_fingerprint: schema::fingerprint(&spec),
    mode,
    chain_identity,
    fork_base,
    epoch_positions: snapshot.epoch_positions.into(),
    production_environment: snapshot.production_environment.into(),
    epochs,
    detached_blocks,
    states,
    state_overlay: snapshot
      .state_overlay
      .controls()
      .iter()
      .map(Into::into)
      .collect(),
    transaction_pool: StoredPool::capture(&snapshot.transaction_pool)?,
    fork_read_cache,
  })
}

#[cfg(test)]
mod tests {
  use std::{collections::BTreeMap, fs, sync::Arc};

  use cfx_types::{Address, AddressSpaceUtil, U256};
  use cfxkey::{KeyPair, Secret};
  use primitives::Action;
  use xcfx_execution::{
    chain_spec::{ChainIds, ChainSpec},
    transaction_request::{RequestSpace, TransactionRequest},
  };

  use super::*;
  use crate::{
    genesis::GenesisHeaderInput,
    pos::GenesisPosDefinition,
    production_environment::{BlockTimestamp, ProductionDefaults},
    runtime::{EpochPosition, EpochPositionSource, RuntimeTraceError},
    signing::SigningKeys,
    state_overlay::{StateControl, StateControlBatch},
    transaction_pool::TransactionPoolPolicy,
  };

  fn test_runtime_config(signing_keys: SigningKeys) -> RuntimeConfig {
    RuntimeConfig {
      chain_spec: Arc::new(ChainSpec::new(ChainIds::default())),
      signing_keys,
      production_defaults: ProductionDefaults::default(),
      transaction_pool_policy: TransactionPoolPolicy::new(1024),
      max_state_controls: 64,
      state_history_limit: None,
      confirmed_depth: 10,
      finalized_depth: 20,
    }
  }

  fn test_signing_keys() -> (SigningKeys, Address) {
    let key = KeyPair::from_secret(Secret::from_slice(&[0x22; 32]).expect("valid secret"))
      .expect("valid key pair");
    let sender = key.evm_address();
    let mut signing_keys = SigningKeys::default();
    signing_keys.add(key).expect("register test key");
    (signing_keys, sender)
  }

  fn funded_runtime_without_initial_sender_balance() -> (NodeRuntime, Address, Address) {
    let (signing_keys, sender) = test_signing_keys();
    let recipient = Address::from_low_u64_be(0xCAFE);

    let config = test_runtime_config(signing_keys);
    let params = config.chain_spec.machine().params();
    let header = GenesisHeaderInput {
      timestamp: 1_700_000_000,
      author: Address::zero(),
      difficulty: U256::zero(),
      custom: params.custom_prefix(0).expect("genesis custom prefix"),
      base_price: Some(params.init_base_price()),
    };
    let runtime = NodeRuntime::from_genesis(
      config,
      BTreeMap::new(),
      header,
      GenesisPosDefinition::default(),
    )
    .expect("genesis runtime");
    (runtime, sender, recipient)
  }

  #[tokio::test]
  async fn fork_dumps_keep_their_origin_and_cached_balance_across_reset() {
    use crate::node::source_chain_ids;
    use cfx_statedb::global_params::TOTAL_GLOBAL_PARAMS;
    use xcfx_fork::{service::ForkReadTask, test_support::base};

    let address = Address::from([0x11; 20]).with_evm_space();
    let ids = source_chain_ids(base().anchor.network);
    let spec = Arc::new(ChainSpec::for_fork(ids, ids));
    let start_fork = |pivot: u64, balance: u64| {
      let mut origin = base();
      origin.anchor.pivot_hash = H256::from_low_u64_be(pivot);
      origin.anchor.base_price = Some(spec.machine().params().init_base_price());
      let mut seed = ForkCacheData::default();
      seed.balances.insert(address, balance.into());
      ForkReadTask::spawn_offline(
        Arc::new(origin),
        &tokio::runtime::Handle::current(),
        Default::default(),
        seed,
      )
    };

    let (client, mut old) = start_fork(1, 11);
    let config = RuntimeConfig {
      chain_spec: Arc::clone(&spec),
      ..test_runtime_config(SigningKeys::default())
    };
    let globals = [U256::zero(); TOTAL_GLOBAL_PARAMS];
    let mut runtime =
      NodeRuntime::from_fork(config, client, globals, BTreeMap::new()).expect("start");
    let before = StateDump::capture(&runtime).expect("capture old fork");

    let (client, mut current) = start_fork(2, 22);
    runtime
      .reset_to_fork(spec, client, globals, U256::zero())
      .expect("reset");
    old.shutdown().await.expect("stop old reader");
    let after = StateDump::capture(&runtime).expect("capture new fork");
    current.shutdown().await.expect("stop new reader");

    // Both writers can run after their respective read services have stopped.
    for (dump, pivot, balance) in [(before, 1, 11), (after, 2, 22)] {
      let file = build_state_file(dump, false).expect("encode captured fork");
      let LoadedStateFile::Fork(fork) = LoadedStateFile::from_file(file).expect("decode") else {
        panic!("expected a fork state file");
      };
      assert_eq!(fork.base.anchor.pivot_hash, H256::from_low_u64_be(pivot));
      assert_eq!(fork.seed.balances[&address], U256::from(balance));
    }
  }

  #[test]
  fn reloads_applied_state_controls_for_trace_and_guards_legacy_files() {
    let (mut runtime, sender, recipient) = funded_runtime_without_initial_sender_balance();

    // Advance to epoch 4 so epoch 5 (multiple of evm_transaction_block_ratio = 5)
    // absorbs the StateOverlay and executes the eSpace transfer in the same epoch.
    for offset in 1..=4 {
      runtime
        .produce_and_commit_block(BlockTimestamp::Exact(1_700_000_000 + offset))
        .expect("advance to pre-eSpace epoch");
    }

    // Fund sender solely through a persistent StateOverlay absorbed by epoch 5.
    let batch = StateControlBatch::new(vec![StateControl::SetBalance {
      address: sender.with_evm_space(),
      balance: U256::from(5_000_000_000_000_000_000u128),
    }])
    .expect("valid state control");
    runtime
      .apply_state_control_batch(&batch)
      .expect("apply state control");

    let tx_hash = runtime
      .submit_transaction_request(TransactionRequest {
        from: Some(sender),
        nonce: None,
        gas: Some(U256::from(21_000u64)),
        action: Action::Call(recipient),
        value: U256::from(1_000_000u64),
        data: Vec::new(),
        chain_id: None,
        gas_price: None,
        max_fee_per_gas: None,
        max_priority_fee_per_gas: None,
        access_list: None,
        space: RequestSpace::Ethereum {
          authorization_list: None,
        },
      })
      .expect("submit transfer");
    runtime
      .produce_and_commit_block(BlockTimestamp::Exact(1_700_000_010))
      .expect("mine eSpace epoch 5 with controls");
    // Advance past Conflux's deferred state lag so epoch 5 becomes visible in latest_state.
    for offset in 1..=4 {
      runtime
        .produce_and_commit_block(BlockTimestamp::Exact(1_700_000_010 + offset))
        .expect("advance deferred state");
    }

    let live_trace = runtime
      .espace_trace_transaction(tx_hash)
      .expect("live trace succeeds")
      .expect("trace present");
    assert!(!live_trace.is_empty());

    let dir = tempfile::tempdir().expect("tempdir");
    let gz_path = dir.path().join("state.json.gz");
    StateDump::capture(&runtime)
      .expect("capture")
      .write(&gz_path, true)
      .expect("write gzip state file");

    let load_config = StateFileConfig {
      load_path: Some(gz_path),
      ..Default::default()
    };
    let LoadedStateFile::Local(local) = LoadedStateFile::read(&load_config)
      .expect("read gzip state file")
      .expect("file exists")
    else {
      panic!("expected Local state file");
    };
    let restored = local
      .restore(test_runtime_config(test_signing_keys().0))
      .expect("restore runtime");
    let restored_trace = restored
      .espace_trace_transaction(tx_hash)
      .expect("restored trace replays applied state controls")
      .expect("trace present");
    assert_eq!(restored_trace.len(), live_trace.len());

    // Simulate a legacy v1 file that only recorded `hasStateControls: true`.
    let json_path = dir.path().join("legacy.json");
    StateDump::capture(&runtime)
      .expect("capture")
      .write(&json_path, true)
      .expect("write json state file");
    let mut raw: serde_json::Value =
      serde_json::from_slice(&fs::read(&json_path).expect("read json")).expect("valid json");
    let removed = raw["epochs"][5]
      .as_object_mut()
      .expect("epoch 5 object")
      .remove("appliedStateControls");
    assert!(removed.is_some(), "epoch 5 must carry appliedStateControls");
    fs::write(
      &json_path,
      serde_json::to_vec(&raw).expect("serialize legacy json"),
    )
    .expect("write legacy json");

    let LoadedStateFile::Local(legacy) = LoadedStateFile::read(&StateFileConfig {
      load_path: Some(json_path),
      ..Default::default()
    })
    .expect("read legacy state file")
    .expect("file exists") else {
      panic!("expected Local state file");
    };
    let legacy_runtime = legacy
      .restore(test_runtime_config(test_signing_keys().0))
      .expect("restore legacy runtime");
    assert!(matches!(
      legacy_runtime.espace_trace_transaction(tx_hash),
      Err(RuntimeTraceError::Unavailable(_))
    ));
  }

  #[test]
  fn streaming_decode_and_boundary_validation_reject_invalid_inputs() {
    let dir = tempfile::tempdir().expect("tempdir");

    // Future version with unknown fields still reports UnsupportedVersion via seek fallback.
    let future_path = dir.path().join("future.json");
    fs::write(
      &future_path,
      br#"{"formatVersion": 99, "futureOnlyField": true}"#,
    )
    .expect("write future file");
    assert!(matches!(
      LoadedStateFile::read(&StateFileConfig {
        load_path: Some(future_path),
        ..Default::default()
      }),
      Err(StateLoadError::UnsupportedVersion(99))
    ));

    // Malformed JSON reports Decode.
    let bad_path = dir.path().join("bad.json");
    fs::write(&bad_path, b"{not valid json").expect("write bad file");
    assert!(matches!(
      LoadedStateFile::read(&StateFileConfig {
        load_path: Some(bad_path),
        ..Default::default()
      }),
      Err(StateLoadError::Decode(_))
    ));

    // Non-canonical 21-byte key (trailing byte != 0x81) is rejected by canonical key validator.
    let mut bad_espace_key = vec![0x11; 21];
    bad_espace_key[20] = 0x00;
    assert!(matches!(
      mpt_codec::validate_snapshot_key(&bad_espace_key),
      Err(StateLoadError::Integrity(_))
    ));

    // A receipt whose burnt fee exceeds its charged gas fee is rejected at load time.
    let bad_receipts = primitives::BlockReceipts {
      receipts: vec![primitives::Receipt {
        accumulated_gas_used: U256::from(21_000u64),
        gas_fee: U256::from(100u64),
        burnt_gas_fee: Some(U256::from(101u64)),
        ..Default::default()
      }],
      block_number: 1,
      secondary_reward: U256::zero(),
      tx_execution_error_messages: vec![String::new()],
    };
    assert!(matches!(
      restore::validate_receipts(&bad_receipts, 1, 1, U256::from(30_000_000u64)),
      Err(StateLoadError::Integrity(_))
    ));

    // Local mode rejects checkpoint ahead of finalized and Local source at height 0.
    let empty_states = OrdMap::new();
    let bad_local = EpochPositions {
      confirmed: EpochPosition {
        height: 5,
        source: EpochPositionSource::Local,
      },
      finalized: EpochPosition {
        height: 2,
        source: EpochPositionSource::Local,
      },
      checkpoint: EpochPosition {
        height: 4,
        source: EpochPositionSource::Local,
      },
    };
    assert!(matches!(
      restore::validate_state_window(&empty_states, bad_local, 0, 10, false),
      Err(StateLoadError::Integrity(_))
    ));

    // Fork mode rejects Fork source beyond origin, while allowing Local positions <= origin
    // produced when local confirmation depth advances past an older remote baseline.
    let bad_fork = EpochPositions {
      confirmed: EpochPosition {
        height: 101,
        source: EpochPositionSource::Fork,
      },
      finalized: EpochPosition {
        height: 100,
        source: EpochPositionSource::Fork,
      },
      checkpoint: EpochPosition {
        height: 100,
        source: EpochPositionSource::Fork,
      },
    };
    assert!(matches!(
      restore::validate_state_window(&empty_states, bad_fork, 100, 105, true),
      Err(StateLoadError::Integrity(_))
    ));

    let (runtime, _, _) = funded_runtime_without_initial_sender_balance();
    let (_, snapshot) = runtime.capture_snapshot();
    let view = Arc::clone(snapshot.states.get(&0).expect("genesis view"));
    let fork_states: OrdMap<u64, Arc<EpochExecutionView>> = (100u64..=105)
      .map(|height| (height, Arc::clone(&view)))
      .collect();
    for confirmed_height in [99, 100] {
      let valid_fork = EpochPositions {
        confirmed: EpochPosition {
          height: confirmed_height,
          source: EpochPositionSource::Local,
        },
        finalized: EpochPosition {
          height: 95,
          source: EpochPositionSource::Fork,
        },
        checkpoint: EpochPosition {
          height: 90,
          source: EpochPositionSource::Fork,
        },
      };
      restore::validate_state_window(&fork_states, valid_fork, 100, 105, true)
        .expect("Fork Local position advanced past remote baseline <= origin must be accepted");
    }

    // Overflowing collateral + used storage points in a persisted Fork account is rejected.
    let overflowing_cache: fork_codec::StoredForkCache = serde_json::from_value(serde_json::json!({
      "balances": [],
      "stateValues": [[
        { "kind": "account", "address": { "address": "0x1111111111111111111111111111111111111111", "space": "native" } },
        {
          "kind": "account",
          "address": { "address": "0x1111111111111111111111111111111111111111", "space": "native" },
          "balance": "0x0",
          "nonce": "0x0",
          "codeHash": "0xc5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470",
          "stakingBalance": "0x0",
          "collateralForStorage": "0xffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
          "accumulatedInterestReturn": "0x0",
          "admin": "0x0000000000000000000000000000000000000000",
          "sponsor": {
            "sponsorForGas": "0x0000000000000000000000000000000000000000",
            "sponsorForCollateral": "0x0000000000000000000000000000000000000000",
            "sponsorGasBound": "0x0",
            "sponsorBalanceForGas": "0x0",
            "sponsorBalanceForCollateral": "0x0",
            "storagePoints": { "kind": "initialized", "unused": "0x0", "used": "0x1" }
          }
        }
      ]],
      "storagePointsInitializations": [],
      "commitments": []
    }))
    .expect("valid cache DTO");
    assert!(matches!(
      overflowing_cache.restore(100),
      Err(StateLoadError::Integrity(_))
    ));
  }
}
