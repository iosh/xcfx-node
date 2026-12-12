//! Startup, Runtime ownership, and shutdown for local and fork nodes.

mod event;
mod filter;
mod info;
mod lifecycle;
mod mining;
mod request;
mod service;
mod worker;

pub(crate) use event::{NodeEvent, Observation, ObservationRequest};
pub(crate) use info::NodeMetadata;
pub use info::{ForkInfo, NodeInfo, ProductionInfo};
pub(crate) use lifecycle::NodeStatus;
pub(crate) use mining::{MineRequest, MineTiming, MiningCause, MiningError, MiningOutcome};
pub use request::RequestError;
pub(crate) use request::{BatchResult, CallId, Cancellation, MessageId, NodeTask};
pub(crate) use service::{NodeEvents, NodeHandle, NodeRequest, NodeService};
pub(crate) use worker::{
  AccountAddress, AccountControlError, ChainControlError, CoreBlock, CoreBlockQueryError,
  CoreBlockRewards, CoreBlockRewardsError, CoreDebugTransactions, CoreEpochReceipts,
  CoreEpochReceiptsError, CoreOperationError, CoreReceipt, CoreStateQueryError, CoreTransaction,
  EspaceBlock, EspaceBlockReceipts, EspaceReceipt, EspaceTransaction, NativeNonceError, NodeCall,
  TransactionInput,
};

use std::{
  collections::BTreeMap,
  fmt,
  panic::{AssertUnwindSafe, catch_unwind},
  path::PathBuf,
  sync::Arc,
};

use cfx_parameters::genesis::GENESIS_ACCOUNT_ADDRESS;
use cfx_types::{AddressSpaceUtil, AddressWithSpace, H256, Space, U256};
use thiserror::Error;
use tokio::{
  runtime::Handle,
  sync::{OwnedMutexGuard, mpsc},
  task::{JoinError, JoinHandle},
};

use crate::{
  chain_spec::{ChainIds, ChainSpec},
  config::{ConfigError, ForkOptions, NodeConfig},
  fork::{
    ForkBase, ForkCacheConfig, ForkEpoch, ForkLoadError, ForkReadError, ForkReadTask, ForkRpc,
    HiddenWhitelistReadCallback,
  },
  genesis::{GenesisError, GenesisHeaderInput},
  pos::GenesisPosDefinition,
  production_environment::{
    ProductionDefaults, ProductionTimeError, block_gas_limit_bounds, current_unix_timestamp,
  },
  rpc_client::ConfluxRpcClient,
  runtime::{ChainChange, NodeRuntime, RuntimeConfig},
  signing::AccountConfigError,
  state::balance::BalanceChangeError,
  state_file::{PendingStateFile, StateDumpError, StateLoadError, write_snapshot},
  transaction_pool::TransactionPoolPolicy,
};

/// Startup stages with safe public text. Sources retain lower-level diagnostics.
#[derive(Error)]
pub(crate) enum NodeStartError {
  #[error("could not resolve the configured state file path")]
  StateFilePath(#[source] std::io::Error),
  #[error("{0}")]
  StateLoad(#[from] StateLoadError),
  #[error("could not start the {thread} thread")]
  Thread {
    thread: &'static str,
    #[source]
    source: std::io::Error,
  },
  #[error("could not construct the node IO runtime")]
  IoRuntime(#[source] std::io::Error),
  #[error("node startup: {0}")]
  Service(#[from] NodeError),
  #[error("{source}; node service also failed: {service_error}")]
  WithServiceFailure {
    #[source]
    source: Box<NodeStartError>,
    service_error: NodeError,
  },
  #[error("configuration: {0}")]
  Configuration(#[from] ConfigError),
  #[error("configuration mining: {0}")]
  MiningInterval(#[from] mining::InvalidMiningInterval),
  #[error("configuration accounts: {0}")]
  Accounts(#[from] AccountConfigError),
  #[error("{0}")]
  Genesis(#[from] GenesisError),
  #[error("fork HTTP client construction failed")]
  HttpClient(#[source] reqwest::Error),
  #[error("fork loading: {0}")]
  ForkLoad(#[from] ForkLoadError),
  #[error("fork initial global parameters: {0}")]
  ForkInitialState(#[from] ForkReadError),
  #[error(
    "fork initial balances (accounts.balance): {source}{cleanup}",
    cleanup = if .cleanup_error.is_some() {
      "; fork read service cleanup also failed"
    } else {
      ""
    }
  )]
  ForkFunding {
    #[source]
    source: BalanceChangeError,
    /// Cleanup is always awaited; retain its failure alongside the funding error.
    cleanup_error: Option<JoinError>,
  },
  #[error("fork block timestamp: {0}")]
  ForkTimestamp(#[from] ProductionTimeError),
  #[error("unsupported fork execution configuration: {0}")]
  UnsupportedConfiguration(&'static str),
}

impl NodeStartError {
  fn with_service_failure(self, service_error: NodeError) -> Self {
    match self {
      // Close retains the first service failure and can enrich its join details.
      // Use that final diagnosis instead of reporting the same failure twice.
      Self::Service(_) => Self::Service(service_error),
      source => Self::WithServiceFailure {
        source: Box::new(source),
        service_error,
      },
    }
  }
}

impl fmt::Debug for NodeStartError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self, formatter)
  }
}

/// Failure or unavailability of a node instance.
/// Display and Debug omit task panic payloads; sources retain join failures.
#[derive(Clone, Error)]
pub enum NodeError {
  #[error("final state save failed: {0}")]
  StateSave(#[source] Arc<StateDumpError>),
  #[error("node is closing or closed")]
  Closed,
  /// The worker detects termination at operation boundaries; `close` can attach a join failure.
  #[error("fork read service stopped unexpectedly")]
  ForkServiceStopped(#[source] Option<Arc<JoinError>>),
  #[error("node execution failed after an internal panic")]
  ExecutionPanicked,
  #[error("node IO supervision failed after an internal panic")]
  IoPanicked,
  #[error("node resource cleanup failed after an internal panic")]
  CleanupPanicked,
  #[error("node mining scheduler stopped unexpectedly")]
  SchedulerStopped(#[source] Option<Arc<JoinError>>),
  #[error("node IO service stopped unexpectedly")]
  IoServiceStopped(#[source] Option<Arc<JoinError>>),
}

impl fmt::Debug for NodeError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self, formatter)
  }
}

/// Owns one Runtime and, in fork mode, its remote read service.
///
/// Runtime calls require a thread that allows blocking. The instance's IO driver
/// stays active until `close` finishes reclaiming the node's resources.
struct Node {
  io: Handle,
  runtime: NodeRuntime,
  read_task: Option<ForkReadTask>,
  instance_id: H256,
}

impl Node {
  /// Resolves typed configuration and starts a local or fork Runtime.
  /// Local configuration constraints have been checked by the service owner.
  ///
  /// Runs synchronously on a thread that allows blocking, outside async tasks.
  /// The supplied IO runtime must remain active to serve remote reads and cleanup.
  ///
  /// # Errors
  /// Returns a stage-specific error without exposing a partially initialized node.
  /// If initial funding fails, the fork read service is closed before returning.
  ///
  /// # Panics
  /// Fork startup panics if called inside an async task.
  fn start(
    io: Handle,
    config: NodeConfig,
    events: &mpsc::UnboundedSender<NodeEvent>,
  ) -> Result<Self, NodeStartError> {
    let loaded = config
      .state_file
      .as_ref()
      .map(PendingStateFile::read)
      .transpose()?
      .flatten();
    let loaded_ids = loaded
      .as_ref()
      .map(|file| file.chain_ids(&config))
      .transpose()?;
    let balance = config.accounts.balance;
    let signing_keys = config.accounts.source.build_signing_keys()?;
    let allocations = if loaded.is_none() {
      [Space::Native, Space::Ethereum]
        .into_iter()
        .flat_map(|space| {
          signing_keys
            .addresses(space)
            .map(move |address| (address.with_space(space), balance))
        })
        .collect()
    } else {
      BTreeMap::new()
    };

    let make_runtime_config = |chain_spec| RuntimeConfig {
      chain_spec: Arc::new(chain_spec),
      signing_keys,
      production_defaults: ProductionDefaults::default(),
      transaction_pool_policy: TransactionPoolPolicy::new(config.max_transactions),
      max_state_controls: config.max_state_controls,
      state_history_limit: config.state_history_limit,
      confirmed_depth: config.confirmed_depth,
      finalized_depth: config.finalized_depth,
    };

    let on_hidden_whitelist_read = config.logging.then(|| -> HiddenWhitelistReadCallback {
      let events = events.downgrade();
      Box::new(move |read| {
        if let Some(events) = events.upgrade() {
          let _ = events.send(NodeEvent::HiddenWhitelistRead(read));
        }
      })
    });
    if let Some((file, ids)) = loaded.zip(loaded_ids) {
      return Self::from_state_file(
        io,
        file,
        ids,
        make_runtime_config,
        config.fork,
        on_hidden_whitelist_read,
      );
    }

    match config.fork {
      None => {
        let defaults = ChainIds::default();
        let chain_id = config.chain_id.unwrap_or(defaults.chain_id);
        let chain_ids = ChainIds {
          chain_id,
          espace_chain_id: config.espace_chain_id.unwrap_or(defaults.espace_chain_id),
          network_id: config.network_id.unwrap_or(u64::from(chain_id)),
        };
        Self::from_genesis(
          io,
          make_runtime_config(ChainSpec::new(chain_ids)),
          allocations,
          GenesisPosDefinition::default(),
        )
      }
      Some(fork) => {
        let client = ConfluxRpcClient::http(fork.core_url, fork.espace_url, &fork.http)
          .map_err(NodeStartError::HttpClient)?;
        let rpc = io.block_on(ForkRpc::connect(client, fork.epoch, fork.era_epoch_count))?;
        let source = rpc.base().network.chain_ids;
        let chain_ids = ChainIds {
          chain_id: config.chain_id.unwrap_or(source.chain_id),
          espace_chain_id: config.espace_chain_id.unwrap_or(source.espace_chain_id),
          network_id: config.network_id.unwrap_or(source.network_id),
        };
        Self::from_fork(
          io,
          rpc,
          make_runtime_config(ChainSpec::for_fork(chain_ids, source)),
          fork.cache,
          allocations,
          on_hidden_whitelist_read,
        )
      }
    }
  }

  fn from_state_file(
    io: Handle,
    mut file: PendingStateFile,
    ids: ChainIds,
    make_runtime_config: impl FnOnce(ChainSpec) -> RuntimeConfig,
    fork: Option<ForkOptions>,
    on_hidden_whitelist_read: Option<HiddenWhitelistReadCallback>,
  ) -> Result<Self, NodeStartError> {
    let Some((base, seed)) = file.fork_base_and_cache()? else {
      let config = make_runtime_config(ChainSpec::new(ids));
      let runtime = file.restore(config, None)?;
      return Ok(Self {
        io,
        runtime,
        read_task: None,
        instance_id: H256::random(),
      });
    };
    let config = make_runtime_config(ChainSpec::for_fork(ids, base.network.chain_ids));
    validate_execution_config(&config, &base)?;
    let (rpc, cache) = match fork {
      Some(fork) => {
        if matches!(fork.epoch, ForkEpoch::Number(height) if height != base.epoch_height) {
          return Err(
            StateLoadError::IncompatibleConfig("Fork epoch differs from the file").into(),
          );
        }
        if fork
          .era_epoch_count
          .is_some_and(|era| era != base.era_epoch_count)
        {
          return Err(
            StateLoadError::IncompatibleConfig("Fork era length differs from the file").into(),
          );
        }
        let client = ConfluxRpcClient::http(fork.core_url, fork.espace_url, &fork.http)
          .map_err(NodeStartError::HttpClient)?;
        let source = io.block_on(ForkRpc::connect(
          client,
          ForkEpoch::Number(base.epoch_height),
          Some(base.era_epoch_count),
        ))?;
        if !base.matches_anchor(source.base()) {
          return Err(
            StateLoadError::IncompatibleConfig("remote Fork origin differs from the file").into(),
          );
        }
        (Some(source), fork.cache)
      }
      None => (None, ForkCacheConfig::default()),
    };
    let (client, mut read_task) = ForkReadTask::spawn_with_cache(
      Arc::new(base),
      rpc,
      &io,
      cache,
      seed,
      on_hidden_whitelist_read,
    );
    let runtime = match file.restore(config, Some(client)) {
      Ok(runtime) => runtime,
      Err(error) => {
        let error = NodeStartError::from(error);
        return Err(match io.block_on(read_task.close()) {
          Ok(()) => error,
          Err(source) => {
            error.with_service_failure(NodeError::ForkServiceStopped(Some(Arc::new(source))))
          }
        });
      }
    };
    Ok(Self {
      io,
      runtime,
      read_task: Some(read_task),
      instance_id: H256::random(),
    })
  }

  /// Executes Genesis on the calling thread and takes ownership of its Runtime.
  ///
  /// # Errors
  /// Returns the Genesis execution error without creating a node.
  fn from_genesis(
    io: Handle,
    config: RuntimeConfig,
    allocations: BTreeMap<AddressWithSpace, U256>,
    pos_definition: GenesisPosDefinition,
  ) -> Result<Self, NodeStartError> {
    let instance_id = H256::random();
    let params = config.chain_spec.machine().params();
    let header = GenesisHeaderInput {
      timestamp: current_unix_timestamp(),
      author: GENESIS_ACCOUNT_ADDRESS,
      difficulty: U256::zero(),
      custom: params
        .custom_prefix(0)
        .expect("local execution rules must define Genesis custom data"),
      base_price: Some(params.init_base_price()),
    };
    let runtime = NodeRuntime::from_genesis(config, allocations, header, pos_definition)?;

    Ok(Self {
      io,
      runtime,
      read_task: None,
      instance_id,
    })
  }

  /// Extends a loaded base with the supplied local rules and startup balances.
  ///
  /// # Errors
  /// Returns an error if remote data cannot be loaded or the local execution
  /// settings cannot extend the selected base. No node is returned on failure.
  fn from_fork(
    io: Handle,
    rpc: ForkRpc,
    runtime_config: RuntimeConfig,
    cache: ForkCacheConfig,
    allocations: BTreeMap<AddressWithSpace, U256>,
    on_hidden_whitelist_read: Option<HiddenWhitelistReadCallback>,
  ) -> Result<Self, NodeStartError> {
    validate_execution_config(&runtime_config, rpc.base())?;
    let instance_id = H256::random();
    let globals = io.block_on(rpc.global_parameters())?;
    let (client, mut read_task) = ForkReadTask::spawn(rpc, &io, cache, on_hidden_whitelist_read);
    let runtime = match NodeRuntime::from_fork(runtime_config, client, globals, allocations) {
      Ok(runtime) => runtime,
      Err(source) => {
        let cleanup_error = io.block_on(read_task.close()).err();
        return Err(NodeStartError::ForkFunding {
          source,
          cleanup_error,
        });
      }
    };

    Ok(Self {
      io,
      runtime,
      read_task: Some(read_task),
      instance_id,
    })
  }

  // The worker checks read-service health at operation boundaries.
  fn runtime(&self) -> &NodeRuntime {
    &self.runtime
  }

  fn runtime_mut(&mut self) -> &mut NodeRuntime {
    &mut self.runtime
  }

  fn spawn_state_save(
    &self,
    path: PathBuf,
    guard: OwnedMutexGuard<()>,
    preserve_historical_states: bool,
  ) -> JoinHandle<Result<PathBuf, StateDumpError>> {
    let (spec, snapshot) = self.runtime.capture_dump_snapshot();
    self.io.spawn_blocking(move || {
      // Cancelling a caller's wait leaves the blocking write running.
      let _guard = guard;
      write_snapshot(&path, &spec, snapshot, preserve_historical_states)
    })
  }

  fn reset(&mut self) -> ChainChange {
    // Prepare the session identity before changing recoverable Runtime state.
    let instance_id = H256::random();
    let change = self.runtime.reset();
    self.instance_id = instance_id;
    change
  }

  fn check_read_service(&self) -> Result<(), NodeError> {
    if self
      .read_task
      .as_ref()
      .is_some_and(ForkReadTask::is_finished)
    {
      Err(NodeError::ForkServiceStopped(None))
    } else {
      Ok(())
    }
  }

  /// Consumes the node on its execution thread. The IO driver must remain active
  /// until the read service has stopped. Service-level waiters do not own cleanup.
  fn close(self) -> Result<(), NodeError> {
    let Self {
      io,
      runtime,
      read_task,
      ..
    } = self;
    let read_result = catch_unwind(AssertUnwindSafe(|| match read_task {
      Some(mut task) => io
        .block_on(task.close())
        .map_err(|source| NodeError::ForkServiceStopped(Some(Arc::new(source)))),
      None => Ok(()),
    }))
    .unwrap_or(Err(NodeError::CleanupPanicked));
    // Runtime ownership stays outside the read-service unwind boundary, so its
    // disposal still runs if stopping or joining the service fails.
    let runtime_result =
      catch_unwind(AssertUnwindSafe(|| drop(runtime))).map_err(|_| NodeError::CleanupPanicked);
    read_result.and(runtime_result)
  }
}

fn validate_execution_config(
  config: &RuntimeConfig,
  base: &ForkBase,
) -> Result<(), NodeStartError> {
  let params = config.chain_spec.machine().params();
  let next_height = base.epoch_height + 1;
  // Fork execution only supports post-CIP-1559 baselines, where both spaces carry parent fees.
  if base.base_price.is_none() || base.epoch_height < params.transition_heights.cip1559 {
    return Err(NodeStartError::UnsupportedConfiguration(
      "fork execution requires a post-CIP-1559 baseline with parent base prices in both spaces",
    ));
  }

  if base.header_gas_limit < params.min_gas_limit {
    return Err(NodeStartError::UnsupportedConfiguration(
      "remote parent gas limit is below the local minimum",
    ));
  }

  block_gas_limit_bounds(base.header_gas_limit, next_height, params).ok_or(
    NodeStartError::UnsupportedConfiguration(
      "remote parent gas limit exceeds the local adjustment range",
    ),
  )?;

  config
    .production_defaults
    .build_environment(base.timestamp)
    .prepare_next_block(base.timestamp, base.header_gas_limit, next_height, params)?;

  Ok(())
}
