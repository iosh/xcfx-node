//! Typed remote state keys and values shared by the read cache and persistence boundary.

use std::{mem::size_of, sync::Arc};

use cfx_parameters::internal_contract_addresses::SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS;
use cfx_types::{Address, AddressWithSpace, H256, Space};
use keccak_hash::keccak;
use primitives::{
  DepositInfo, DepositList, StorageKey, StorageKeyWithSpace, VoteStakeInfo, VoteStakeList,
};
use xcfx_state::{
  account::Account,
  database::{CodeEntry, StorageEntry},
};

use crate::service::ForkReadError;

/// Owned keys for state entries exposed by the remote RPC methods.
/// Every key selects one corresponding state-value variant.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum StateKey {
  Account(AddressWithSpace),
  Code {
    address: AddressWithSpace,
    hash: H256,
  },
  Storage {
    address: AddressWithSpace,
    slot: H256,
  },
  SponsorWhitelist {
    contract: Address,
    user: Address,
  },
  DepositList(Address),
  VoteList(Address),
}

impl TryFrom<StorageKeyWithSpace<'_>> for StateKey {
  type Error = ForkReadError;

  fn try_from(key: StorageKeyWithSpace<'_>) -> Result<Self, Self::Error> {
    let key = match key.key {
      StorageKey::AccountKey(bytes) => Self::Account(try_account_address(bytes, key.space)?),
      StorageKey::StorageKey {
        address_bytes,
        storage_key,
      } => {
        if key.space == Space::Native
          && address_bytes == SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS.as_bytes()
          && storage_key.len() == 40
        {
          return Ok(Self::SponsorWhitelist {
            contract: Address::from_slice(&storage_key[..20]),
            user: Address::from_slice(&storage_key[20..]),
          });
        }
        if storage_key.len() != 32 {
          return Err(ForkReadError::Unsupported(
            "state key is not exposed by a slot RPC",
          ));
        }
        Self::Storage {
          address: try_account_address(address_bytes, key.space)?,
          slot: H256::from_slice(storage_key),
        }
      }
      StorageKey::CodeKey {
        address_bytes,
        code_hash_bytes,
      } => {
        if code_hash_bytes.len() != 32 {
          return Err(ForkReadError::Unsupported(
            "state key code hash length is invalid",
          ));
        }
        Self::Code {
          address: try_account_address(address_bytes, key.space)?,
          hash: H256::from_slice(code_hash_bytes),
        }
      }
      StorageKey::DepositListKey(bytes) if key.space == Space::Native => {
        Self::DepositList(try_account_address(bytes, key.space)?.address)
      }
      StorageKey::VoteListKey(bytes) if key.space == Space::Native => {
        Self::VoteList(try_account_address(bytes, key.space)?.address)
      }
      _ => {
        return Err(ForkReadError::Unsupported(
          "point read of a state namespace",
        ));
      }
    };
    Ok(key)
  }
}

/// Complete state values shared by the remote cache and persistence snapshots.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StateValue {
  Account(Arc<Account>),
  Code(CodeEntry),
  Storage(StorageEntry),
  /// The base's all-address setting hides this individual whitelist entry.
  HiddenWhitelistEntry,
  DepositList(Arc<DepositList>),
  VoteList(Arc<VoteStakeList>),
}

impl StateValue {
  /// Payload size for cache retention, excluding keys and collection overhead.
  pub(crate) fn data_bytes(&self) -> usize {
    match self {
      Self::Account(_) => size_of::<Account>(),
      Self::Code(code) => size_of::<CodeEntry>() + code.code().len(),
      Self::Storage(_) => size_of::<StorageEntry>(),
      Self::HiddenWhitelistEntry => 0,
      Self::DepositList(list) => list.0.len() * size_of::<DepositInfo>(),
      Self::VoteList(list) => list.0.len() * size_of::<VoteStakeInfo>(),
    }
  }

  /// Checks that this value belongs to the specified remote state key.
  pub fn matches_key(&self, key: StateKey) -> bool {
    match (self, key) {
      (Self::Account(account), StateKey::Account(address)) => *account.address() == address,
      (Self::Code(code), StateKey::Code { hash, .. }) => keccak(code.code().as_slice()) == hash,
      (Self::Storage(_), StateKey::Storage { .. } | StateKey::SponsorWhitelist { .. })
      | (Self::HiddenWhitelistEntry, StateKey::SponsorWhitelist { .. })
      | (Self::DepositList(_), StateKey::DepositList(_))
      | (Self::VoteList(_), StateKey::VoteList(_)) => true,
      _ => false,
    }
  }

  pub(crate) fn account(&self) -> &Arc<Account> {
    let Self::Account(account) = self else {
      unreachable!("an account key must contain account data");
    };
    account
  }

  pub(crate) fn code(&self) -> &CodeEntry {
    let Self::Code(code) = self else {
      unreachable!("a code key must contain code data");
    };
    code
  }

  pub(crate) fn storage(&self) -> StorageEntry {
    let Self::Storage(entry) = self else {
      unreachable!("a storage key must contain a storage record");
    };
    *entry
  }

  pub(crate) fn deposit_list(&self) -> &Arc<DepositList> {
    let Self::DepositList(list) = self else {
      unreachable!("a deposit-list key must contain a deposit list");
    };
    list
  }

  pub(crate) fn vote_list(&self) -> &Arc<VoteStakeList> {
    let Self::VoteList(list) = self else {
      unreachable!("a vote-list key must contain a vote list");
    };
    list
  }
}

pub(super) fn try_account_address(
  bytes: &[u8],
  space: Space,
) -> Result<AddressWithSpace, ForkReadError> {
  if bytes.len() != 20 {
    return Err(ForkReadError::Unsupported(
      "state key account address length is invalid",
    ));
  }
  Ok(AddressWithSpace {
    address: Address::from_slice(bytes),
    space,
  })
}
