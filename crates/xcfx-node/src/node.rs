//! Startup, Runtime ownership, and shutdown for local and fork nodes.

mod event;
mod filter;
mod info;
mod lifecycle;
mod mining;
mod request;
mod service;
mod worker;

pub use event::{NodeEvent, Observation, ObservationRequest};
pub use info::{ForkInfo, NodeInfo, NodeMetadata, ProductionInfo};
pub use lifecycle::NodeStatus;
pub use mining::{
  InvalidMiningInterval, MineRequest, MineTiming, MiningCause, MiningError, MiningOutcome,
};
pub use request::{BatchResult, CallId, Cancellation, MessageId, NodeTask, RequestError};
pub use service::{NodeEvents, NodeHandle, NodeRequest, NodeService};
pub use worker::{NodeCall, ReorgExecutionError, StateControlError};

use std::{
  collections::BTreeMap,
  fmt,
  num::NonZeroU64,
  panic::{AssertUnwindSafe, catch_unwind},
  path::PathBuf,
  sync::Arc,
};

use cfx_parameters::genesis::GENESIS_ACCOUNT_ADDRESS;
use cfx_statedb::global_params::TOTAL_GLOBAL_PARAMS;
use cfx_types::{AddressWithSpace, H256, U256};
use reqwest::Url;
use thiserror::Error;
use tokio::{
  runtime::Handle,
  sync::{OwnedMutexGuard, mpsc},
  task::{JoinError, JoinHandle},
};

use crate::{
  config::{ConfigError, ForkOptions, NodeConfig, validate_fork_endpoints},
  genesis::{GenesisError, GenesisHeaderInput},
  pos::GenesisPosDefinition,
  production_environment::{
    ProductionDefaults, ProductionTimeError, block_gas_limit_bounds, current_unix_timestamp,
  },
  runtime::{ChainChange, NodeRuntime, RuntimeConfig},
  signing::AccountConfigError,
  state_file::{LoadedStateFile, StateDumpError, StateLoadError, write_snapshot},
  transaction_pool::TransactionPoolPolicy,
};
use xcfx_execution::chain_spec::{ChainIds, ChainSpec};
use xcfx_fork::{
  base::{ForkBase, ForkEpoch, ForkLoadError, NetworkIdentity},
  service::{
    ForkCacheConfig, ForkClient, ForkReadError, ForkReadTask, ForkRpc, HiddenWhitelistReadCallback,
  },
};
use xcfx_rpc_client::{ConfluxRpcClient, HttpRpcConfig};
use xcfx_state::balance::BalanceChangeError;

pub(crate) fn source_chain_ids(network: NetworkIdentity) -> ChainIds {
  ChainIds {
    chain_id: network.chain_id,
    espace_chain_id: network.espace_chain_id,
    network_id: network.network_id,
  }
}

/// Failure to start a node. Display text is safe for public diagnostics.
/// Lower-level causes remain available through [`std::error::Error::source`].
#[derive(Error)]
#[error(transparent)]
pub struct NodeStartError(Box<NodeStartErrorKind>);

impl NodeStartError {
  pub(crate) fn state_file_path(source: std::io::Error) -> Self {
    Self(Box::new(NodeStartErrorKind::StateFilePath(source)))
  }

  pub(crate) fn thread(thread: &'static str, source: std::io::Error) -> Self {
    Self(Box::new(NodeStartErrorKind::Thread { thread, source }))
  }

  pub(crate) fn io_runtime(source: std::io::Error) -> Self {
    Self(Box::new(NodeStartErrorKind::IoRuntime(source)))
  }

  pub(crate) fn service(error: NodeError) -> Self {
    Self(Box::new(NodeStartErrorKind::Service(error)))
  }

  fn with_service_failure(self, service_error: NodeError) -> Self {
    match *self.0 {
      // Close retains the first service failure and can enrich its join details.
      // Use that final diagnosis instead of reporting the same failure twice.
      NodeStartErrorKind::Service(_) => Self::service(service_error),
      source => Self(Box::new(NodeStartErrorKind::WithServiceFailure {
        source: Box::new(source),
        service_error,
      })),
    }
  }
}

impl<T: Into<NodeStartErrorKind>> From<T> for NodeStartError {
  fn from(error: T) -> Self {
    Self(Box::new(error.into()))
  }
}

impl fmt::Debug for NodeStartError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self, formatter)
  }
}

/// Startup stages with safe public text. Sources retain lower-level diagnostics.
#[derive(Error)]
enum NodeStartErrorKind {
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
    source: Box<NodeStartErrorKind>,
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

impl fmt::Debug for NodeStartErrorKind {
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

/// Parameters for resetting a running node to a new remote fork baseline.
pub struct ResetForkRequest {
  pub endpoints: Option<(Url, Url)>,
  pub epoch: ForkEpoch,
}

/// Failure while resetting a running node to a new fork baseline.
/// On error, the node's previous Runtime and read service remain active.
#[derive(Debug, Error)]
pub enum ResetError {
  #[error("fork endpoints are required when resetting a non-forked node")]
  MissingForkEndpoints,
  #[error("fork {field} must be an HTTP or HTTPS endpoint with a host")]
  InvalidForkEndpoint { field: &'static str },
  #[error("fork HTTP client construction failed")]
  HttpClient(#[source] reqwest::Error),
  #[error("fork loading: {0}")]
  ForkLoad(#[from] ForkLoadError),
  #[error("fork initial global parameters: {0}")]
  ForkInitialState(#[from] ForkReadError),
  #[error("fork initial balances (accounts.balance): {0}")]
  ForkFunding(#[from] BalanceChangeError),
  #[error("fork block timestamp: {0}")]
  ForkTimestamp(#[from] ProductionTimeError),
  #[error("unsupported fork execution configuration: {0}")]
  UnsupportedConfiguration(&'static str),
}

struct ForkResetConfig {
  endpoints: Option<(Url, Url)>,
  http: HttpRpcConfig,
  cache: ForkCacheConfig,
  era_epoch_count: Option<NonZeroU64>,
  chain_id: Option<u32>,
  espace_chain_id: Option<u32>,
  network_id: Option<u64>,
  initial_balance: U256,
  events: Option<mpsc::WeakUnboundedSender<NodeEvent>>,
}

impl From<ForkPrepareError> for NodeStartErrorKind {
  fn from(error: ForkPrepareError) -> Self {
    match error {
      ForkPrepareError::HttpClient(error) => Self::HttpClient(error),
      ForkPrepareError::ForkLoad(error) => Self::ForkLoad(error),
      ForkPrepareError::ForkInitialState(error) => Self::ForkInitialState(error),
      ForkPrepareError::ForkTimestamp(error) => Self::ForkTimestamp(error),
      ForkPrepareError::UnsupportedConfiguration(reason) => Self::UnsupportedConfiguration(reason),
    }
  }
}

impl From<ForkPrepareError> for ResetError {
  fn from(error: ForkPrepareError) -> Self {
    match error {
      ForkPrepareError::HttpClient(error) => Self::HttpClient(error),
      ForkPrepareError::ForkLoad(error) => Self::ForkLoad(error),
      ForkPrepareError::ForkInitialState(error) => Self::ForkInitialState(error),
      ForkPrepareError::ForkTimestamp(error) => Self::ForkTimestamp(error),
      ForkPrepareError::UnsupportedConfiguration(reason) => Self::UnsupportedConfiguration(reason),
    }
  }
}

enum ForkPrepareError {
  HttpClient(reqwest::Error),
  ForkLoad(ForkLoadError),
  ForkInitialState(ForkReadError),
  ForkTimestamp(ProductionTimeError),
  UnsupportedConfiguration(&'static str),
}

struct PreparedFork {
  chain_spec: ChainSpec,
  client: ForkClient,
  read_task: ForkReadTask,
  globals: [U256; TOTAL_GLOBAL_PARAMS],
}

impl ForkResetConfig {
  fn hidden_whitelist_callback(&self) -> Option<HiddenWhitelistReadCallback> {
    self
      .events
      .clone()
      .map(|events| -> HiddenWhitelistReadCallback {
        Box::new(move |read| {
          if let Some(events) = events.upgrade() {
            let _ = events.send(NodeEvent::HiddenWhitelistRead(read));
          }
        })
      })
  }

  fn prepare_fork(
    &self,
    io: &Handle,
    core_url: Url,
    espace_url: Url,
    epoch: ForkEpoch,
    production_defaults: &ProductionDefaults,
  ) -> Result<PreparedFork, ForkPrepareError> {
    let client = ConfluxRpcClient::http(core_url, espace_url, &self.http)
      .map_err(ForkPrepareError::HttpClient)?;
    let rpc = io
      .block_on(ForkRpc::connect(client, epoch, self.era_epoch_count))
      .map_err(ForkPrepareError::ForkLoad)?;

    let source = source_chain_ids(rpc.base().anchor.network);
    let chain_ids = ChainIds {
      chain_id: self.chain_id.unwrap_or(source.chain_id),
      espace_chain_id: self.espace_chain_id.unwrap_or(source.espace_chain_id),
      network_id: self.network_id.unwrap_or(source.network_id),
    };
    let chain_spec = ChainSpec::for_fork(chain_ids, source);
    validate_fork_execution_config(&chain_spec, production_defaults, rpc.base())?;

    let globals = io
      .block_on(rpc.global_parameters())
      .map_err(ForkPrepareError::ForkInitialState)?;
    let (client, read_task) =
      ForkReadTask::spawn(rpc, io, self.cache, self.hidden_whitelist_callback());

    Ok(PreparedFork {
      chain_spec,
      client,
      read_task,
      globals,
    })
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
  fork_reset: ForkResetConfig,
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
      .map(LoadedStateFile::read)
      .transpose()?
      .flatten();
    let loaded_ids = loaded
      .as_ref()
      .map(|file| file.chain_ids(&config))
      .transpose()?;
    let balance = config.accounts.balance;
    let signing_keys = config.accounts.source.build_signing_keys()?;
    let allocations = if loaded.is_none() {
      signing_keys.allocations(balance)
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

    let fork_reset = ForkResetConfig {
      endpoints: config
        .fork
        .as_ref()
        .map(|fork| (fork.core_url.clone(), fork.espace_url.clone())),
      http: config
        .fork
        .as_ref()
        .map(|fork| fork.http)
        .unwrap_or_default(),
      cache: config
        .fork
        .as_ref()
        .map(|fork| fork.cache)
        .unwrap_or_default(),
      era_epoch_count: config.fork.as_ref().and_then(|fork| fork.era_epoch_count),
      chain_id: config.chain_id,
      espace_chain_id: config.espace_chain_id,
      network_id: config.network_id,
      initial_balance: balance,
      events: config.logging.then(|| events.downgrade()),
    };
    let on_hidden_whitelist_read = fork_reset.hidden_whitelist_callback();
    if let Some((file, ids)) = loaded.zip(loaded_ids) {
      return Self::from_state_file(
        io,
        file,
        ids,
        make_runtime_config,
        config.fork,
        on_hidden_whitelist_read,
        fork_reset,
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
          fork_reset,
        )
      }
      Some(fork) => {
        let mut prepared = fork_reset.prepare_fork(
          &io,
          fork.core_url,
          fork.espace_url,
          fork.epoch,
          &ProductionDefaults::default(),
        )?;
        let runtime = match NodeRuntime::from_fork(
          make_runtime_config(prepared.chain_spec),
          prepared.client,
          prepared.globals,
          allocations,
        ) {
          Ok(runtime) => runtime,
          Err(source) => {
            let cleanup_error = io.block_on(prepared.read_task.shutdown()).err();
            return Err(
              NodeStartErrorKind::ForkFunding {
                source,
                cleanup_error,
              }
              .into(),
            );
          }
        };
        Ok(Self {
          io,
          runtime,
          read_task: Some(prepared.read_task),
          instance_id: H256::random(),
          fork_reset,
        })
      }
    }
  }

  fn from_state_file(
    io: Handle,
    file: LoadedStateFile,
    ids: ChainIds,
    make_runtime_config: impl FnOnce(ChainSpec) -> RuntimeConfig,
    fork: Option<ForkOptions>,
    on_hidden_whitelist_read: Option<HiddenWhitelistReadCallback>,
    fork_reset: ForkResetConfig,
  ) -> Result<Self, NodeStartError> {
    let fork_state = match file {
      LoadedStateFile::Local(local) => {
        let config = make_runtime_config(ChainSpec::new(ids));
        let runtime = local.restore(config)?;
        return Ok(Self {
          io,
          runtime,
          read_task: None,
          instance_id: H256::random(),
          fork_reset,
        });
      }
      LoadedStateFile::Fork(fork_state) => fork_state,
    };
    let (base, seed, pending_restore) = fork_state.into_parts();
    let config = make_runtime_config(ChainSpec::for_fork(
      ids,
      source_chain_ids(base.anchor.network),
    ));
    validate_execution_config(&config, &base)?;
    let (client, mut read_task) = match fork {
      Some(fork) => {
        if matches!(fork.epoch, ForkEpoch::Number(height) if height != base.anchor.epoch_height) {
          return Err(
            StateLoadError::IncompatibleConfig("Fork epoch differs from the file").into(),
          );
        }
        if fork
          .era_epoch_count
          .is_some_and(|era| era != base.anchor.era_epoch_count)
        {
          return Err(
            StateLoadError::IncompatibleConfig("Fork era length differs from the file").into(),
          );
        }
        let client = ConfluxRpcClient::http(fork.core_url, fork.espace_url, &fork.http)
          .map_err(NodeStartErrorKind::HttpClient)?;
        let source = io.block_on(ForkRpc::connect(
          client,
          ForkEpoch::Number(base.anchor.epoch_height),
          Some(base.anchor.era_epoch_count),
        ))?;
        if !base.matches_anchor(source.base()) {
          return Err(
            StateLoadError::IncompatibleConfig("remote Fork origin differs from the file").into(),
          );
        }
        // Uses `source`'s verified live `ForkBase` so client and reader share one baseline.
        ForkReadTask::spawn_with_cache(source, &io, fork.cache, seed, on_hidden_whitelist_read)
      }
      None => ForkReadTask::spawn_offline(Arc::new(base), &io, ForkCacheConfig::default(), seed),
    };
    let runtime = match pending_restore.restore(config, client) {
      Ok(runtime) => runtime,
      Err(error) => {
        let error = NodeStartError::from(error);
        return Err(match io.block_on(read_task.shutdown()) {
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
      fork_reset,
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
    fork_reset: ForkResetConfig,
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
      fork_reset,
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

  fn reset_to_fork(&mut self, request: ResetForkRequest) -> Result<ChainChange, ResetError> {
    let (core_url, espace_url) = match request.endpoints {
      Some((core_url, espace_url)) => {
        validate_fork_endpoints(&core_url, &espace_url)
          .map_err(|field| ResetError::InvalidForkEndpoint { field })?;
        (core_url, espace_url)
      }
      None => self
        .fork_reset
        .endpoints
        .clone()
        .ok_or(ResetError::MissingForkEndpoints)?,
    };

    let mut prepared = self.fork_reset.prepare_fork(
      &self.io,
      core_url.clone(),
      espace_url.clone(),
      request.epoch,
      self.runtime.production_defaults(),
    )?;

    let instance_id = H256::random();
    let change = match self.runtime.reset_to_fork(
      Arc::new(prepared.chain_spec),
      prepared.client,
      prepared.globals,
      self.fork_reset.initial_balance,
    ) {
      Ok(change) => change,
      Err(source) => {
        let _ = self.io.block_on(prepared.read_task.shutdown());
        return Err(ResetError::ForkFunding(source));
      }
    };

    self.instance_id = instance_id;
    self.fork_reset.endpoints = Some((core_url, espace_url));
    if let Some(mut old_read_task) = self.read_task.replace(prepared.read_task) {
      let _ = self.io.block_on(old_read_task.shutdown());
    }

    Ok(change)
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
        .block_on(task.shutdown())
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

fn validate_fork_execution_config(
  chain_spec: &ChainSpec,
  production_defaults: &ProductionDefaults,
  base: &ForkBase,
) -> Result<(), ForkPrepareError> {
  let params = chain_spec.machine().params();
  let anchor = &base.anchor;
  let next_height = anchor.epoch_height + 1;
  // Fork execution only supports post-CIP-1559 baselines, where both spaces carry parent fees.
  if anchor.base_price.is_none() || anchor.epoch_height < params.transition_heights.cip1559 {
    return Err(ForkPrepareError::UnsupportedConfiguration(
      "fork execution requires a post-CIP-1559 baseline with parent base prices in both spaces",
    ));
  }

  if anchor.header_gas_limit < params.min_gas_limit {
    return Err(ForkPrepareError::UnsupportedConfiguration(
      "remote parent gas limit is below the local minimum",
    ));
  }

  block_gas_limit_bounds(anchor.header_gas_limit, next_height, params).ok_or(
    ForkPrepareError::UnsupportedConfiguration(
      "remote parent gas limit exceeds the local adjustment range",
    ),
  )?;

  production_defaults
    .build_environment(anchor.timestamp)
    .prepare_next_block(
      anchor.timestamp,
      anchor.header_gas_limit,
      next_height,
      params,
    )
    .map_err(ForkPrepareError::ForkTimestamp)?;

  Ok(())
}

fn validate_execution_config(
  config: &RuntimeConfig,
  base: &ForkBase,
) -> Result<(), NodeStartError> {
  validate_fork_execution_config(&config.chain_spec, &config.production_defaults, base)
    .map_err(Into::into)
}
