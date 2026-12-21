//! Immutable execution state backed by a local MPT or a fixed remote base.

use std::sync::Arc;

use cfx_internal_common::StateRootWithAuxInfo;
use cfx_parameters::consensus::SNAPSHOT_EPOCHS_CAPACITY;
use cfx_statedb::global_params::TOTAL_GLOBAL_PARAMS;
use cfx_types::U256;
use primitives::{EpochId, block::BlockHeight};
use xcfx_fork::{
  service::ForkClient,
  state::{ForkStateCandidate, ForkStateVersion},
};
use xcfx_state::database::MptDatabase;
use xcfx_state::{State, database::Database};

use super::{
  StateResult,
  mpt_state::{MptStateCandidate, MptStateVersion},
};

pub(crate) enum StateVersion {
  Mpt(Arc<MptStateVersion>),
  Fork(Arc<ForkStateVersion>),
}

impl StateVersion {
  pub(crate) fn genesis_parent() -> Self {
    Self::Mpt(Arc::new(MptStateVersion::genesis_parent()))
  }

  /// Retains required initial data independently of the remote read cache.
  pub(crate) fn from_fork(client: ForkClient, globals: [U256; TOTAL_GLOBAL_PARAMS]) -> Self {
    Self::Fork(Arc::new(ForkStateVersion::new(client, globals)))
  }

  /// Opens a private candidate for a read or temporary execution.
  pub(crate) fn open_database(self: &Arc<Self>) -> Box<dyn Database> {
    match self.as_ref() {
      Self::Mpt(version) => Box::new(version.open_database()),
      Self::Fork(version) => Box::new(ForkStateCandidate::new(Arc::clone(version))),
    }
  }

  /// Only a complete local MPT can supply these storage commitments.
  pub(crate) fn root_with_aux_info(&self) -> Option<StateRootWithAuxInfo> {
    match self {
      Self::Mpt(version) => Some(version.root_with_aux_info()),
      Self::Fork(_) => None,
    }
  }
}

/// One immutable state version bound to its committed epoch identity.
#[derive(Clone)]
pub(crate) struct CommittedStateVersion {
  pub(crate) epoch_id: EpochId,
  pub(crate) version: Arc<StateVersion>,
}

/// Unpublished changes whose backend kind is fixed by their parent.
pub(crate) enum StateCandidate {
  Mpt(MptStateCandidate),
  Fork(Box<ForkStateCandidate>),
}

impl StateCandidate {
  pub(crate) fn new(parent: Arc<StateVersion>) -> Self {
    match parent.as_ref() {
      StateVersion::Mpt(version) => Self::Mpt(MptStateCandidate::new(Arc::clone(version))),
      StateVersion::Fork(version) => {
        Self::Fork(Box::new(ForkStateCandidate::new(Arc::clone(version))))
      }
    }
  }

  /// Opens the next epoch's candidate, rotating local MPT layers when due.
  ///
  /// The identity and height refer to the committed parent. The execution state
  /// may include local controls applied at that position.
  pub(crate) fn for_next_epoch(
    execution_state: Arc<StateVersion>,
    parent_epoch_id: EpochId,
    parent_epoch_height: BlockHeight,
  ) -> Self {
    match execution_state.as_ref() {
      StateVersion::Mpt(version)
        if parent_epoch_height != 0
          && parent_epoch_height.is_multiple_of(u64::from(SNAPSHOT_EPOCHS_CAPACITY)) =>
      {
        Self::Mpt(MptStateCandidate::new(Arc::new(
          version.rotate_snapshot(parent_epoch_id),
        )))
      }
      _ => Self::new(execution_state),
    }
  }

  pub(crate) fn into_version(self) -> StateVersion {
    match self {
      Self::Mpt(candidate) => StateVersion::Mpt(Arc::new(candidate.into_version())),
      Self::Fork(candidate) => StateVersion::Fork(Arc::new(candidate.into_version())),
    }
  }

  /// Borrows this private candidate for execution and subsequent writeback.
  pub(super) fn open_state_db(&mut self) -> cfx_statedb::Result<State<'_>> {
    match self {
      Self::Mpt(candidate) => State::from_database(Box::new(MptDatabase::new(candidate))),
      Self::Fork(candidate) => State::borrow_database(candidate.as_mut()),
    }
  }

  /// Borrows this private candidate for execution and subsequent writeback.
  pub(crate) fn open_state(&mut self) -> StateResult<State<'_>> {
    self.open_state_db().map_err(Into::into)
  }
}
