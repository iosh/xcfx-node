//! Balance changes that keep the global issuance counters consistent.
//!
//! Mint and burn operate on a private state candidate. Callers must discard that
//! candidate on error; these helpers do not roll back changes.

use std::fmt;

use cfx_types::{AddressWithSpace, Space, U256};
use thiserror::Error;

use crate::State;

/// Global issuance counter that can overflow during balance minting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SupplyCounter {
  TotalIssued,
  TotalEvmToken,
}

impl fmt::Display for SupplyCounter {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::TotalIssued => formatter.write_str("total issued supply"),
      Self::TotalEvmToken => formatter.write_str("eSpace total supply"),
    }
  }
}

/// Formats an address with its Conflux space label for diagnostics and errors.
pub fn display_address(address: AddressWithSpace) -> impl fmt::Display {
  struct DisplayAddress(AddressWithSpace);

  impl fmt::Display for DisplayAddress {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      match self.0.space {
        Space::Native => write!(formatter, "Core Space address {:#x}", self.0.address),
        Space::Ethereum => write!(formatter, "eSpace address {:#x}", self.0.address),
      }
    }
  }

  DisplayAddress(address)
}

/// Display and Debug omit backend diagnostics; sources retain the original cause.
#[derive(Error)]
pub enum BalanceChangeError {
  #[error("balance state access failed")]
  State(#[from] cfx_statedb::Error),

  #[error(
    "insufficient balance for {}: requested={requested}, available={available}",
    display_address(*address)
  )]
  InsufficientBalance {
    address: AddressWithSpace,
    requested: U256,
    available: U256,
  },

  #[error(
    "balance overflow for {}: current={current}, amount={amount}",
    display_address(*address)
  )]
  BalanceOverflow {
    address: AddressWithSpace,
    current: U256,
    amount: U256,
  },

  #[error("supply overflow for {counter}: current={current}, amount={amount}")]
  SupplyOverflow {
    counter: SupplyCounter,
    current: U256,
    amount: U256,
  },
}

impl fmt::Debug for BalanceChangeError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self, formatter)
  }
}

/// Issues a balance in a private candidate after checking both account and supply ranges.
/// The caller supplies an address already validated for its Space.
pub fn mint_balance(
  state: &mut State<'_>,
  to: &AddressWithSpace,
  amount: U256,
) -> Result<(), BalanceChangeError> {
  if amount.is_zero() {
    return Ok(());
  }

  let balance = state.balance(to)?;
  if balance.checked_add(amount).is_none() {
    return Err(BalanceChangeError::BalanceOverflow {
      address: *to,
      current: balance,
      amount,
    });
  }

  let total_issued = state.total_issued_tokens();
  if total_issued.checked_add(amount).is_none() {
    return Err(BalanceChangeError::SupplyOverflow {
      counter: SupplyCounter::TotalIssued,
      current: total_issued,
      amount,
    });
  }

  if to.space == Space::Ethereum {
    let total_evm_tokens = state.total_espace_tokens();
    if total_evm_tokens.checked_add(amount).is_none() {
      return Err(BalanceChangeError::SupplyOverflow {
        counter: SupplyCounter::TotalEvmToken,
        current: total_evm_tokens,
        amount,
      });
    }
  }

  state.add_balance(to, &amount)?;
  state.add_total_issued(amount);
  if to.space == Space::Ethereum {
    state.add_total_evm_tokens(amount);
  }
  Ok(())
}

/// Destroys a balance in a private candidate. Existing supply must cover that balance.
/// The caller supplies an address already validated for its Space.
pub fn burn_balance(
  state: &mut State<'_>,
  from: &AddressWithSpace,
  amount: U256,
) -> Result<(), BalanceChangeError> {
  if amount.is_zero() {
    return Ok(());
  }

  let balance = state.balance(from)?;
  if balance < amount {
    return Err(BalanceChangeError::InsufficientBalance {
      address: *from,
      requested: amount,
      available: balance,
    });
  }

  assert!(
    state.total_issued_tokens() >= amount,
    "total issued supply must cover every burn",
  );
  if from.space == Space::Ethereum {
    assert!(
      state.total_espace_tokens() >= amount,
      "total eSpace supply must cover every eSpace burn",
    );
  }

  state.sub_balance(from, &amount)?;
  state.sub_total_issued(amount);
  if from.space == Space::Ethereum {
    state.sub_total_evm_tokens(amount);
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;

  use cfx_internal_common::debug::ComputeEpochDebugRecord;
  use cfx_statedb::Result as DbResult;
  use cfx_types::{Address, AddressSpaceUtil, AddressWithSpace, H256, U256};
  use primitives::{DepositList, StorageKeyWithSpace, StorageLayout, VoteStakeList};

  use crate::{
    account::Account,
    database::{CodeEntry, Database, StorageEntry, StorageVisitor},
    State,
  };

  use super::{burn_balance, mint_balance, BalanceChangeError, SupplyCounter};

  #[derive(Default)]
  struct MemoryDatabase {
    accounts: HashMap<AddressWithSpace, Account>,
    globals: HashMap<Vec<u8>, U256>,
  }

  impl Database for MemoryDatabase {
    fn is_initialized(&self) -> DbResult<bool> {
      Ok(true)
    }
    fn get_account(&self, address: &AddressWithSpace) -> DbResult<Option<Account>> {
      Ok(self.accounts.get(address).cloned())
    }
    fn get_account_balance(&self, address: &AddressWithSpace) -> DbResult<U256> {
      Ok(
        self
          .accounts
          .get(address)
          .map_or(U256::zero(), |account| account.balance),
      )
    }
    fn get_code(&self, _address: &AddressWithSpace, _hash: &H256) -> DbResult<Option<CodeEntry>> {
      Ok(None)
    }
    fn get_storage_entry(
      &self,
      _address: &AddressWithSpace,
      _key: &[u8],
    ) -> DbResult<Option<StorageEntry>> {
      Ok(None)
    }
    fn get_deposit_list(&self, _address: &AddressWithSpace) -> DbResult<Option<DepositList>> {
      Ok(None)
    }
    fn get_vote_list(&self, _address: &AddressWithSpace) -> DbResult<Option<VoteStakeList>> {
      Ok(None)
    }
    fn get_global_param(&self, key: StorageKeyWithSpace<'_>) -> DbResult<Option<U256>> {
      Ok(self.globals.get(&key.to_key_bytes()).copied())
    }
    fn visit_storage(
      &mut self,
      _address: &AddressWithSpace,
      _prefix: &[u8],
      _visitor: &mut StorageVisitor<'_>,
    ) -> DbResult<()> {
      Ok(())
    }
    fn set_account(
      &mut self,
      account: &Account,
      _debug: Option<&mut ComputeEpochDebugRecord>,
    ) -> DbResult<()> {
      self.accounts.insert(*account.address(), account.clone());
      Ok(())
    }
    fn set_code(
      &mut self,
      _address: &AddressWithSpace,
      _hash: &H256,
      _code: &CodeEntry,
      _debug: Option<&mut ComputeEpochDebugRecord>,
    ) -> DbResult<()> {
      Ok(())
    }
    fn set_storage_entry(
      &mut self,
      _address: &AddressWithSpace,
      _key: &[u8],
      _entry: &StorageEntry,
      _debug: Option<&mut ComputeEpochDebugRecord>,
    ) -> DbResult<()> {
      Ok(())
    }
    fn set_deposit_list(
      &mut self,
      _address: &AddressWithSpace,
      _list: &DepositList,
      _debug: Option<&mut ComputeEpochDebugRecord>,
    ) -> DbResult<()> {
      Ok(())
    }
    fn set_vote_list(
      &mut self,
      _address: &AddressWithSpace,
      _list: &VoteStakeList,
      _debug: Option<&mut ComputeEpochDebugRecord>,
    ) -> DbResult<()> {
      Ok(())
    }
    fn set_global_param(
      &mut self,
      key: StorageKeyWithSpace<'_>,
      value: &U256,
      _debug: Option<&mut ComputeEpochDebugRecord>,
    ) -> DbResult<()> {
      self.globals.insert(key.to_key_bytes(), *value);
      Ok(())
    }
    fn set_storage_layout(
      &mut self,
      _address: &AddressWithSpace,
      _layout: StorageLayout,
      _debug: Option<&mut ComputeEpochDebugRecord>,
    ) -> DbResult<()> {
      Ok(())
    }
    fn delete_account(
      &mut self,
      address: &AddressWithSpace,
      _debug: Option<&mut ComputeEpochDebugRecord>,
    ) -> DbResult<()> {
      self.accounts.remove(address);
      Ok(())
    }
    fn flush(&mut self, _debug: Option<&mut ComputeEpochDebugRecord>) -> DbResult<()> {
      Ok(())
    }
  }

  #[test]
  fn mint_and_burn_maintain_account_and_supply_invariants() {
    let mut state = State::from_database(Box::new(MemoryDatabase::default())).unwrap();
    let core = Address::repeat_byte(0x11).with_native_space();
    let espace = Address::repeat_byte(0x22).with_evm_space();

    mint_balance(&mut state, &core, U256::from(100)).unwrap();
    mint_balance(&mut state, &espace, U256::from(40)).unwrap();
    assert_eq!(state.balance(&core).unwrap(), U256::from(100));
    assert_eq!(state.balance(&espace).unwrap(), U256::from(40));
    assert_eq!(state.total_issued_tokens(), U256::from(140));
    assert_eq!(state.total_espace_tokens(), U256::from(40));

    burn_balance(&mut state, &espace, U256::from(15)).unwrap();
    burn_balance(&mut state, &core, U256::from(100)).unwrap();
    assert_eq!(state.balance(&core).unwrap(), U256::zero());
    assert_eq!(state.balance(&espace).unwrap(), U256::from(25));
    assert_eq!(state.total_issued_tokens(), U256::from(25));
    assert_eq!(state.total_espace_tokens(), U256::from(25));
  }

  #[test]
  fn mint_and_burn_reject_overflow_and_insufficient_balance() {
    let mut state = State::from_database(Box::new(MemoryDatabase::default())).unwrap();
    let core = Address::repeat_byte(0x11).with_native_space();
    let other_core = Address::repeat_byte(0x12).with_native_space();
    let espace = Address::repeat_byte(0x22).with_evm_space();

    mint_balance(&mut state, &core, U256::MAX - U256::from(10)).unwrap();
    assert!(matches!(
      mint_balance(&mut state, &core, U256::from(11)),
      Err(BalanceChangeError::BalanceOverflow { address, .. }) if address == core
    ));
    assert!(matches!(
      mint_balance(&mut state, &other_core, U256::from(11)),
      Err(BalanceChangeError::SupplyOverflow {
        counter: SupplyCounter::TotalIssued,
        ..
      })
    ));
    assert!(matches!(
      burn_balance(&mut state, &espace, U256::from(1)),
      Err(BalanceChangeError::InsufficientBalance {
        address,
        requested,
        available,
      }) if address == espace && requested == U256::from(1) && available.is_zero()
    ));

    // Failed checks leave existing balances and global counters intact.
    assert_eq!(state.balance(&core).unwrap(), U256::MAX - U256::from(10));
    assert_eq!(state.balance(&other_core).unwrap(), U256::zero());
    assert_eq!(state.total_issued_tokens(), U256::MAX - U256::from(10));
    assert_eq!(state.total_espace_tokens(), U256::zero());
  }
}
