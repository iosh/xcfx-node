//! State files and the boundary between persisted data and the Runtime.

mod fork_codec;
mod io;
mod mpt_codec;
mod restore;
mod schema;

use std::{
  collections::HashSet,
  fmt,
  path::{Path, PathBuf},
  time::{Duration, Instant},
};

use cfx_types::Space;
use thiserror::Error;

use crate::{
  ChainIds, NodeConfig,
  block_producer::RuntimeBlock,
  runtime::{NodeRuntime, RuntimeConfig, RuntimeSnapshot},
};
use xcfx_execution::chain_spec::ChainSpec;
use xcfx_fork::{
  base::ForkBase,
  service::{ForkClient, ForkReadCacheSnapshot},
};

use schema::{
  BlockFile, EpochFile, ExecutedEpochFile, FORMAT_VERSION, Mode, PoolFile, StateFile, StatesFile,
  Version,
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

pub(crate) struct PendingStateFile(StateFile);

impl PendingStateFile {
  pub(crate) fn read(config: &StateFileConfig) -> Result<Option<Self>, StateLoadError> {
    let Some(path) = &config.load_path else {
      return Ok(None);
    };
    let Some(raw) = io::read_file(path, config.load_if_exists)? else {
      return Ok(None);
    };
    let version: Version = serde_json::from_slice(&raw).map_err(StateLoadError::Decode)?;
    if version.format_version != FORMAT_VERSION {
      return Err(StateLoadError::UnsupportedVersion(version.format_version));
    }
    let file = serde_json::from_slice(&raw).map_err(StateLoadError::Decode)?;
    Ok(Some(Self(file)))
  }

  pub(crate) fn chain_ids(&self, config: &NodeConfig) -> Result<ChainIds, StateLoadError> {
    let ids = ChainIds::from(&self.0.chain_identity);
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
    if self.0.mode == Mode::Local && config.fork.is_some() {
      return Err(StateLoadError::IncompatibleConfig(
        "a Local state file cannot be loaded with a Fork endpoint",
      ));
    }
    Ok(ids)
  }

  pub(crate) fn fork_base_and_cache(
    &mut self,
  ) -> Result<Option<(ForkBase, ForkReadCacheSnapshot)>, StateLoadError> {
    if self.0.mode == Mode::Local {
      if self.0.fork_base.is_some() || self.0.fork_read_cache.is_some() {
        return Err(StateLoadError::Integrity(
          "Local state file contains Fork data",
        ));
      }
      return Ok(None);
    }
    let base = self
      .0
      .fork_base
      .take()
      .ok_or(StateLoadError::Integrity("Fork origin is missing"))?
      .restore()?;
    let cache = self
      .0
      .fork_read_cache
      .take()
      .map(|cache| cache.restore(base.epoch_height))
      .transpose()?
      .unwrap_or_default();
    Ok(Some((base, cache)))
  }

  pub(crate) fn restore(
    self,
    config: RuntimeConfig,
    fork: Option<ForkClient>,
  ) -> Result<NodeRuntime, StateLoadError> {
    restore::load(self.0, config, fork)
  }
}

pub(crate) fn write_snapshot(
  path: &Path,
  spec: &ChainSpec,
  snapshot: RuntimeSnapshot,
  preserve_historical_states: bool,
) -> Result<PathBuf, StateDumpError> {
  let origin = snapshot
    .epochs
    .first()
    .ok_or(StateDumpError::Capture("chain history has no origin"))?;
  let head = snapshot.epochs.last().unwrap_or(origin);
  let positions = snapshot.epoch_positions;
  let fork = origin.fork_client();
  let lower =
    restore::earliest_required_state(origin.epoch_height(), head.epoch_height(), positions);
  let pinned = [
    origin.epoch_height(),
    positions.confirmed.height,
    positions.finalized.height,
    positions.checkpoint.height,
  ];
  let versions = snapshot.states.iter().filter_map(|(height, view)| {
    let height = *height;
    (preserve_historical_states || height >= lower || pinned.contains(&height))
      .then_some((height, view.state().version.as_ref()))
  });
  let mut active_hashes = HashSet::new();
  let epochs = snapshot
    .epochs
    .iter()
    .map(|epoch| {
      let Some(artifacts) = epoch.artifacts() else {
        return Ok(EpochFile::ForkBase {
          height: epoch.epoch_height(),
        });
      };
      active_hashes.extend(artifacts.all_blocks().map(RuntimeBlock::hash));
      Ok(EpochFile::Executed(ExecutedEpochFile::capture(
        artifacts,
        epoch.deferred_state_validity(),
      )?))
    })
    .collect::<Result<_, StateDumpError>>()?;
  let detached_blocks = snapshot
    .graph
    .blocks()
    .filter(|block| !active_hashes.contains(&block.hash()))
    .map(BlockFile::capture)
    .collect::<Result<_, _>>()?;
  let params = spec.machine().params();
  let chain_identity = ChainIds {
    chain_id: params.chain_id(0, Space::Native),
    espace_chain_id: params.chain_id(0, Space::Ethereum),
    network_id: params.network_id,
  }
  .into();
  let (mode, fork_base, fork_read_cache, states) = match fork {
    Some(client) => (
      Mode::Fork,
      Some(client.base().into()),
      Some(
        client
          .cache_snapshot()
          .map_err(|_| StateDumpError::Capture("Fork read cache is unavailable"))?
          .into(),
      ),
      StatesFile::Fork {
        entries: fork_codec::capture(versions)?,
      },
    ),
    None => (
      Mode::Local,
      None,
      None,
      StatesFile::Mpt {
        entries: mpt_codec::capture(versions)?,
      },
    ),
  };
  let file = StateFile {
    format_version: FORMAT_VERSION,
    spec_fingerprint: schema::fingerprint(spec),
    mode,
    chain_identity,
    fork_base,
    epoch_positions: positions.into(),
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
    transaction_pool: PoolFile::capture(&snapshot.transaction_pool)?,
    fork_read_cache,
  };
  io::write_file(path, &file)
}
