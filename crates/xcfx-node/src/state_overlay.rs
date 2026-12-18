//! Typed persistent state-control intents and private effective-state preparation.

use std::{collections::BTreeSet, sync::Arc};

use cfx_types::{Address, AddressWithSpace, H256, Space, U256, address_util::AddressUtil};
use thiserror::Error;
use xcfx_state::{
  State,
  balance::{BalanceChangeError, burn_balance, display_address, mint_balance},
};

use crate::state::{
  StateError,
  state_version::{CommittedStateVersion, StateCandidate, StateVersion},
};

/// A Runtime control intent, not a protocol transaction or committed state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum StateControl {
  /// Same-Space balance movement; does not change supply counters.
  Transfer {
    from: AddressWithSpace,
    to: AddressWithSpace,
    amount: U256,
  },

  /// Explicit balance issuance.
  Mint { to: AddressWithSpace, amount: U256 },

  /// Explicit balance destruction.
  Burn {
    from: AddressWithSpace,
    amount: U256,
  },

  /// Adjusts liquid balance and issuance counters to reach an absolute target.
  /// The difference is recalculated whenever the overlay is replayed.
  SetBalance {
    address: AddressWithSpace,
    balance: U256,
  },

  /// Sets a nonce in the account's `u64` range without rewinding committed state.
  SetNonce {
    address: AddressWithSpace,
    nonce: U256,
  },

  /// Replaces eSpace code while preserving account fields and storage.
  SetEspaceCode {
    address: Address,
    code: Arc<Vec<u8>>,
  },

  /// Replaces one eSpace slot; zero hides any inherited value.
  SetEspaceStorage {
    address: Address,
    slot: H256,
    value: U256,
  },
}

impl StateControl {
  /// Checks constraints that do not require reading current state.
  fn validate_input(&self) -> Result<(), StateControlValidationError> {
    match self {
      Self::Transfer { from, to, .. } => {
        if from.space != to.space {
          return Err(StateControlValidationError::TransferSpaceMismatch {
            from: *from,
            to: *to,
          });
        }

        validate_address(*from)?;
        validate_address(*to)
      }
      Self::Mint { to, .. } => validate_address(*to),
      Self::Burn { from, .. } => validate_address(*from),
      Self::SetBalance { address, .. } => validate_address(*address),
      Self::SetNonce { address, nonce } => {
        validate_address(*address)?;

        let maximum = U256::from(u64::MAX);

        if *nonce > maximum {
          return Err(StateControlValidationError::NonceOutOfRange {
            address: *address,
            requested: *nonce,
            maximum,
          });
        }

        Ok(())
      }
      Self::SetEspaceCode { .. } | Self::SetEspaceStorage { .. } => Ok(()),
    }
  }

  /// Returns accounts whose nonce can be changed by this control.
  fn nonce_target(&self) -> Option<AddressWithSpace> {
    match self {
      Self::SetNonce { address, .. } => Some(*address),
      _ => None,
    }
  }
}

fn validate_address(address: AddressWithSpace) -> Result<(), StateControlValidationError> {
  if address.space == Space::Native && !address.address.is_genesis_valid_address() {
    return Err(StateControlValidationError::InvalidNativeAddress { address });
  }

  Ok(())
}

/// Input errors detectable before candidate preparation.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
pub(crate) enum StateControlValidationError {
  #[error(
    "transfer must use the same Space: from {}, to {}",
    display_address(*from),
    display_address(*to)
  )]
  TransferSpaceMismatch {
    from: AddressWithSpace,
    to: AddressWithSpace,
  },

  #[error("invalid Core Space address for state control: {:#x}", .address.address)]
  InvalidNativeAddress { address: AddressWithSpace },

  #[error(
    "nonce exceeds supported range for {}: requested={requested}, maximum={maximum}",
    display_address(*address)
  )]
  NonceOutOfRange {
    address: AddressWithSpace,
    requested: U256,
    maximum: U256,
  },
}

/// Errors discovered while preparing controls against a private candidate.
#[derive(Debug, Error)]
pub(crate) enum StateControlPreparationError {
  #[error(transparent)]
  State(#[from] StateError),

  #[error(transparent)]
  Balance(BalanceChangeError),

  #[error(
    "state control capacity exceeded: retained={retained}, requested={requested}, limit={limit}"
  )]
  Capacity {
    retained: usize,
    requested: usize,
    limit: usize,
  },

  #[error(
    "nonce is below committed state for {}: committed={committed}, requested={requested}",
    display_address(*address)
  )]
  NonceBelowCommitted {
    address: AddressWithSpace,
    committed: U256,
    requested: U256,
  },
}

impl From<cfx_statedb::Error> for StateControlPreparationError {
  fn from(error: cfx_statedb::Error) -> Self {
    Self::State(error.into())
  }
}

impl From<BalanceChangeError> for StateControlPreparationError {
  fn from(error: BalanceChangeError) -> Self {
    match error {
      BalanceChangeError::State(error) => Self::State(error.into()),
      other => Self::Balance(other),
    }
  }
}

/// One atomic set of state controls.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct StateControlBatch {
  controls: Vec<StateControl>,
}

impl StateControlBatch {
  pub(crate) fn new(controls: Vec<StateControl>) -> Result<Self, StateControlValidationError> {
    for control in &controls {
      control.validate_input()?;
    }

    Ok(Self { controls })
  }

  pub(crate) fn set_espace_code(address: Address, code: Vec<u8>) -> Self {
    Self {
      controls: vec![StateControl::SetEspaceCode {
        address,
        code: Arc::new(code),
      }],
    }
  }

  pub(crate) fn set_espace_storage(address: Address, slot: H256, value: U256) -> Self {
    Self {
      controls: vec![StateControl::SetEspaceStorage {
        address,
        slot,
        value,
      }],
    }
  }

  pub(crate) fn is_empty(&self) -> bool {
    self.controls.is_empty()
  }

  pub(crate) fn len(&self) -> usize {
    self.controls.len()
  }

  pub(crate) fn nonce_targets(&self) -> BTreeSet<AddressWithSpace> {
    self
      .controls
      .iter()
      .filter_map(StateControl::nonce_target)
      .collect()
  }
}

/// Persistent, input-validated controls accepted by the Runtime.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct StateOverlay {
  controls: Vec<StateControl>,
}

impl StateOverlay {
  pub(crate) fn empty() -> Self {
    Self::default()
  }

  pub(crate) fn is_empty(&self) -> bool {
    self.controls.is_empty()
  }

  pub(crate) fn len(&self) -> usize {
    self.controls.len()
  }

  pub(crate) fn controls(&self) -> &[StateControl] {
    &self.controls
  }

  pub(crate) fn from_batch(batch: StateControlBatch) -> Self {
    Self {
      controls: batch.controls,
    }
  }

  /// Builds the next overlay. Publication happens outside this type.
  pub(crate) fn with_appended(&self, batch: &StateControlBatch) -> Self {
    let mut controls = self.controls.clone();
    controls.extend(batch.controls.iter().cloned());

    Self { controls }
  }

  /// Prepares an immutable state on a private candidate; publication remains
  /// the Runtime's responsibility.
  pub(crate) fn prepare_effective_state(
    &self,
    committed_base: &CommittedStateVersion,
  ) -> Result<Arc<StateVersion>, StateControlPreparationError> {
    if self.is_empty() {
      return Ok(Arc::clone(&committed_base.version));
    }

    let mut candidate = StateCandidate::new(Arc::clone(&committed_base.version));
    let mut state = candidate.open_state()?;

    // Read every nonce floor before replay changes the candidate. An earlier
    // uncommitted setting must not constrain a later setting for the same account.
    for control in &self.controls {
      let StateControl::SetNonce { address, nonce } = control else {
        continue;
      };
      let committed = state.nonce(address)?;
      if *nonce < committed {
        return Err(StateControlPreparationError::NonceBelowCommitted {
          address: *address,
          committed,
          requested: *nonce,
        });
      }
    }

    for control in &self.controls {
      apply_control(&mut state, control)?;
    }

    state.apply_changes_to_storage(None)?;
    drop(state);

    Ok(Arc::new(candidate.into_version()))
  }
}

fn apply_control(
  state: &mut State<'_>,
  control: &StateControl,
) -> Result<(), StateControlPreparationError> {
  match control {
    StateControl::Transfer { from, to, amount } => {
      if amount.is_zero() {
        return Ok(());
      }

      let from_balance = state.balance(from)?;

      if from_balance < *amount {
        return Err(
          BalanceChangeError::InsufficientBalance {
            address: *from,
            requested: *amount,
            available: from_balance,
          }
          .into(),
        );
      }

      if from == to {
        return Ok(());
      }

      let to_balance = state.balance(to)?;

      if to_balance.checked_add(*amount).is_none() {
        return Err(
          BalanceChangeError::BalanceOverflow {
            address: *to,
            current: to_balance,
            amount: *amount,
          }
          .into(),
        );
      }

      state.transfer_balance(from, to, amount)?;
    }

    StateControl::Mint { to, amount } => {
      mint_balance(state, to, *amount)?;
    }

    StateControl::Burn { from, amount } => {
      burn_balance(state, from, *amount)?;
    }

    StateControl::SetBalance { address, balance } => {
      let current = state.balance(address)?;

      if *balance > current {
        mint_balance(state, address, *balance - current)?;
      } else if *balance < current {
        burn_balance(state, address, current - *balance)?;
      }
    }

    StateControl::SetNonce { address, nonce } => {
      if *nonce == state.nonce(address)? {
        return Ok(());
      }

      state.set_nonce(address, nonce)?;
    }

    StateControl::SetEspaceCode { address, code } => {
      state.set_espace_code(*address, Arc::clone(code))?;
    }

    StateControl::SetEspaceStorage {
      address,
      slot,
      value,
    } => {
      state.set_espace_storage(*address, *slot, *value)?;
    }
  }

  Ok(())
}
