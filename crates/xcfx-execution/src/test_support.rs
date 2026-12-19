use std::collections::BTreeMap;

use cfx_internal_common::debug::ComputeEpochDebugRecord;
use cfx_statedb::Result as DbResult;
use cfx_types::{AddressWithSpace, H256, U256};
use primitives::{DepositList, StorageKeyWithSpace, StorageLayout, VoteStakeList};
use xcfx_state::{
  account::Account,
  database::{CodeEntry, Database, StorageEntry, StorageVisitor},
};

/// Cloneable pure-memory `Database` for zero-node unit tests.
#[derive(Clone, Default)]
pub(crate) struct MemoryDatabase {
  accounts: BTreeMap<AddressWithSpace, Account>,
  codes: BTreeMap<(AddressWithSpace, H256), CodeEntry>,
  storage: BTreeMap<(AddressWithSpace, Vec<u8>), StorageEntry>,
  deposits: BTreeMap<AddressWithSpace, DepositList>,
  votes: BTreeMap<AddressWithSpace, VoteStakeList>,
  globals: BTreeMap<Vec<u8>, U256>,
}

impl Database for MemoryDatabase {
  fn is_initialized(&self) -> DbResult<bool> {
    Ok(!self.globals.is_empty())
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

  fn get_code(&self, address: &AddressWithSpace, hash: &H256) -> DbResult<Option<CodeEntry>> {
    Ok(self.codes.get(&(*address, *hash)).cloned())
  }

  fn get_storage_entry(
    &self,
    address: &AddressWithSpace,
    key: &[u8],
  ) -> DbResult<Option<StorageEntry>> {
    Ok(self.storage.get(&(*address, key.to_vec())).cloned())
  }

  fn get_deposit_list(&self, address: &AddressWithSpace) -> DbResult<Option<DepositList>> {
    Ok(self.deposits.get(address).cloned())
  }

  fn get_vote_list(&self, address: &AddressWithSpace) -> DbResult<Option<VoteStakeList>> {
    Ok(self.votes.get(address).cloned())
  }

  fn get_global_param(&self, key: StorageKeyWithSpace<'_>) -> DbResult<Option<U256>> {
    Ok(self.globals.get(&key.to_key_bytes()).copied())
  }

  fn visit_storage(
    &mut self,
    address: &AddressWithSpace,
    prefix: &[u8],
    visitor: &mut StorageVisitor<'_>,
  ) -> DbResult<()> {
    for ((entry_addr, key), entry) in &self.storage {
      if entry_addr == address && key.starts_with(prefix) {
        visitor(key, &|| Ok(*entry))?;
      }
    }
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
    address: &AddressWithSpace,
    hash: &H256,
    code: &CodeEntry,
    _debug: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    self.codes.insert((*address, *hash), code.clone());
    Ok(())
  }

  fn set_storage_entry(
    &mut self,
    address: &AddressWithSpace,
    key: &[u8],
    entry: &StorageEntry,
    _debug: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    if entry.value().is_zero() {
      self.storage.remove(&(*address, key.to_vec()));
    } else {
      self.storage.insert((*address, key.to_vec()), *entry);
    }
    Ok(())
  }

  fn set_deposit_list(
    &mut self,
    address: &AddressWithSpace,
    list: &DepositList,
    _debug: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    self.deposits.insert(*address, list.clone());
    Ok(())
  }

  fn set_vote_list(
    &mut self,
    address: &AddressWithSpace,
    list: &VoteStakeList,
    _debug: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    self.votes.insert(*address, list.clone());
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
    self
      .codes
      .retain(|(entry_addr, _), _| entry_addr != address);
    self
      .storage
      .retain(|(entry_addr, _), _| entry_addr != address);
    self.deposits.remove(address);
    self.votes.remove(address);
    Ok(())
  }

  fn flush(&mut self, _debug: Option<&mut ComputeEpochDebugRecord>) -> DbResult<()> {
    Ok(())
  }
}
