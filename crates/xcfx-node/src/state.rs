//! Immutable execution states, unpublished candidates, startup balance allocation, and access errors.

pub(crate) mod mpt;
pub(crate) mod mpt_layers;
mod query;

#[cfg(test)]
pub(crate) mod execution_tests;
#[cfg(test)]
mod fork_state_tests;

use std::{collections::BTreeMap, sync::Arc};

use cfx_internal_common::StateRootWithAuxInfo;
use cfx_parameters::consensus::SNAPSHOT_EPOCHS_CAPACITY;
use cfx_statedb::global_params::TOTAL_GLOBAL_PARAMS;
use cfx_types::{AddressWithSpace, U256};
use primitives::{EpochId, block::BlockHeight};
use thiserror::Error;
use xcfx_fork::{
  service::{ForkClient, ForkReadError},
  state::{ForkStateCandidate, ForkStateVersion},
};
use xcfx_state::{
  State,
  balance::{BalanceChangeError, burn_balance, mint_balance},
  database::{Database, MptDatabase},
};

use mpt::{MptStateCandidate, MptStateVersion};

/// State access failures across both local MPT and remote Fork backends.
///
/// Unwraps `ForkReadError` values carried through `cfx_statedb::Error` so
/// callers observe one consistent remote-error path regardless of whether
/// a read went through `xcfx_state::State` or a direct version query.
#[derive(Debug, Error)]
pub enum StateError {
  #[error(transparent)]
  Fork(#[from] ForkReadError),
  #[error(transparent)]
  Backend(cfx_statedb::Error),
}

pub type StateResult<T> = Result<T, StateError>;

impl From<cfx_statedb::Error> for StateError {
  fn from(error: cfx_statedb::Error) -> Self {
    match error {
      cfx_statedb::Error::Storage(cfx_storage_types::Error::Io(io_err))
        if io_err.get_ref().is_some_and(|e| e.is::<ForkReadError>()) =>
      {
        let fork = io_err
          .into_inner()
          .expect("checked ForkReadError payload")
          .downcast::<ForkReadError>()
          .expect("checked ForkReadError payload");
        Self::Fork(*fork)
      }
      other => Self::Backend(other),
    }
  }
}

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

  /// Borrows this private candidate with raw `cfx_statedb::Error` for `BalanceChangeError` callers.
  fn open_state_db(&mut self) -> cfx_statedb::Result<State<'_>> {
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

/// Sets startup balances without retaining control intents or changing other account fields.
/// Addresses are supplied by the signing-key registry; each address occurs once.
/// Failures discard the candidate and leave the parent version unchanged.
pub(crate) fn prepare_initial_balances(
  parent: Arc<StateVersion>,
  allocations: BTreeMap<AddressWithSpace, U256>,
) -> Result<Arc<StateVersion>, BalanceChangeError> {
  if allocations.is_empty() {
    return Ok(parent);
  }

  let mut candidate = StateCandidate::new(parent);
  let mut state = candidate.open_state_db()?;
  let mut balances = Vec::with_capacity(allocations.len());
  for (address, target) in allocations {
    balances.push((address, state.balance(&address)?, target));
  }

  // Burn first so a valid final supply cannot fail due to a temporary issuance peak.
  for (address, current, target) in &balances {
    if current > target {
      burn_balance(&mut state, address, *current - *target)?;
    }
  }
  for (address, current, target) in &balances {
    if target > current {
      mint_balance(&mut state, address, *target - *current)?;
    }
  }

  state.apply_changes_to_storage(None)?;
  drop(state);
  Ok(Arc::new(candidate.into_version()))
}

#[cfg(test)]
mod tests {
  use std::io;

  use xcfx_fork::service::ForkReadError;

  use super::StateError;

  #[test]
  fn unwraps_fork_read_error_from_statedb_io_wrapper() {
    let wrapped: cfx_statedb::Error =
      cfx_storage_types::Error::Io(io::Error::other(ForkReadError::OfflineUnavailable)).into();
    assert!(matches!(
      StateError::from(wrapped),
      StateError::Fork(ForkReadError::OfflineUnavailable)
    ));
  }

  #[test]
  fn preserves_non_fork_statedb_errors_as_backend() {
    let other_io: cfx_statedb::Error =
      cfx_storage_types::Error::Io(io::Error::other("disk corruption")).into();
    assert!(matches!(StateError::from(other_io), StateError::Backend(_)));

    let decode_err = cfx_statedb::Error::Msg("corrupt account".into());
    assert!(matches!(
      StateError::from(decode_err),
      StateError::Backend(cfx_statedb::Error::Msg(_))
    ));
  }
}
