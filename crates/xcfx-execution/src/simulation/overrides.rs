//! Temporary state and block overrides for one simulation.

use std::collections::BTreeMap;

use cfx_rpc_eth_types::{
  AccountOverride as RpcAccountOverride, AccountStateOverrideMode, StateOverride,
};
use cfx_types::{Address, H256, Space, U64, U256, address_util::AddressUtil};
use cfx_vm_types::Env;

use super::SimulationError;

/// Per-call storage visibility for an overridden account.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StorageOverride {
  /// Replaces the visible storage; omitted slots read as zero.
  Replace(BTreeMap<H256, H256>),
  /// Overrides the listed slots and preserves all other visible storage.
  Diff(BTreeMap<H256, H256>),
}

/// Per-account temporary state override applied to a simulation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AccountOverride {
  pub balance: Option<U256>,
  pub nonce: Option<u64>,
  pub code: Option<Vec<u8>>,
  pub storage: Option<StorageOverride>,
}

/// State overrides for the single Space selected by the transaction.
///
/// Keeps product input independent from the override representation accepted
/// by `xcfx_state::State`.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StateOverrides {
  accounts: BTreeMap<Address, AccountOverride>,
}

impl StateOverrides {
  pub fn new(accounts: BTreeMap<Address, AccountOverride>) -> Self {
    Self { accounts }
  }

  pub(super) fn into_state_overrides(self, space: Space) -> Result<StateOverride, SimulationError> {
    let mut overrides = StateOverride::with_capacity(self.accounts.len());

    for (address, account) in self.accounts {
      if space == Space::Native && !address.is_genesis_valid_address() {
        return Err(SimulationError::InvalidInput(format!(
          "invalid Core address type bits in state override: {address:?}"
        )));
      }

      let state = match account.storage {
        None => AccountStateOverrideMode::None,
        Some(StorageOverride::Replace(storage)) => {
          AccountStateOverrideMode::State(storage.into_iter().collect())
        }
        Some(StorageOverride::Diff(storage)) => {
          AccountStateOverrideMode::Diff(storage.into_iter().collect())
        }
      };

      overrides.insert(
        address,
        RpcAccountOverride {
          balance: account.balance,
          nonce: account.nonce.map(U64::from),
          code: account.code,
          state,
          move_precompile_to: None,
        },
      );
    }

    Ok(overrides)
  }
}

/// Per-call block environment values; omitted fields keep their derived value.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct EnvironmentOverrides {
  /// Block number exposed by NUMBER in the request's Space.
  pub number: Option<u64>,
  pub timestamp: Option<u64>,
  pub author: Option<Address>,
  pub difficulty: Option<U256>,
  pub gas_limit: Option<U256>,
}

impl EnvironmentOverrides {
  pub(super) fn apply(self, env: &mut Env, space: Space) {
    if let Some(number) = self.number {
      match space {
        Space::Native => env.number = number,
        Space::Ethereum => env.epoch_height = number,
      }
    }
    if let Some(timestamp) = self.timestamp {
      env.timestamp = timestamp;
    }
    if let Some(author) = self.author {
      env.author = author;
    }
    if let Some(difficulty) = self.difficulty {
      env.difficulty = difficulty;
    }
    if let Some(gas_limit) = self.gas_limit {
      env.gas_limit = gas_limit;
    }
  }
}

/// Temporary state and environment changes visible to one simulation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SimulationOverrides {
  pub state: StateOverrides,
  pub environment: EnvironmentOverrides,
}
