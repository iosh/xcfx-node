//! Copy-on-write local changes layered over a fixed, read-only remote state.

use std::{io, mem::size_of, sync::Arc};

use cfx_internal_common::debug::ComputeEpochDebugRecord;
use cfx_parameters::internal_contract_addresses::SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS;
use cfx_statedb::{Result as DbResult, global_params::*};
use cfx_types::{Address, AddressSpaceUtil, AddressWithSpace, BigEndianHash, H256, Space, U256};
use imbl::{HashSet, OrdMap};
use keccak_hash::{KECCAK_EMPTY, keccak};
use primitives::{
  DepositInfo, DepositList, StorageKey, StorageKeyWithSpace, StorageLayout, VoteStakeInfo,
  VoteStakeList,
};
use thiserror::Error;
use xcfx_state::{
  account::Account,
  database::{CodeEntry, Database, StorageEntry, StorageVisitor},
};

use crate::service::{ForkClient, ForkReadError};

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

/// Complete state values shared by the remote cache and local fork versions.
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

  pub(crate) fn account(&self) -> &Account {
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

  pub(crate) fn deposit_list(&self) -> &DepositList {
    let Self::DepositList(list) = self else {
      unreachable!("a deposit-list key must contain a deposit list");
    };
    list
  }

  pub(crate) fn vote_list(&self) -> &VoteStakeList {
    let Self::VoteList(list) = self else {
      unreachable!("a vote-list key must contain a vote list");
    };
    list
  }
}

#[derive(Debug, Error)]
enum ForkStateError {
  #[error("the remote source cannot enumerate this complete state range")]
  IncompleteRange,
}

/// A local lookup can inherit the fixed base, fix absence, or supply a value.
enum LocalLookup<T> {
  Inherit,
  Absent,
  Value(T),
}

#[derive(Clone, Debug, Default)]
pub struct LocalChanges {
  pub entries: OrdMap<Vec<u8>, Option<StateValue>>,
  pub cleared_storage: HashSet<AddressWithSpace>,
  pub cleared_code: HashSet<AddressWithSpace>,
}

impl LocalChanges {
  fn get(&self, key: StorageKeyWithSpace<'_>) -> LocalLookup<&StateValue> {
    if let Some(value) = self.entries.get(&key.to_key_bytes()) {
      return match value {
        Some(value) => LocalLookup::Value(value),
        None => LocalLookup::Absent,
      };
    }
    if self.hides_remote(key) {
      LocalLookup::Absent
    } else {
      LocalLookup::Inherit
    }
  }

  fn account(&self, address: &AddressWithSpace) -> LocalLookup<&Account> {
    let key = StorageKey::new_account_key(&address.address).with_space(address.space);
    match self.get(key) {
      LocalLookup::Value(value) => LocalLookup::Value(value.account()),
      LocalLookup::Absent => LocalLookup::Absent,
      LocalLookup::Inherit => LocalLookup::Inherit,
    }
  }

  fn remove_prefix(&mut self, prefix: &[u8]) {
    let keys = self
      .entries
      .range(prefix.to_vec()..)
      .take_while(|(key, _)| key.starts_with(prefix))
      .map(|(key, _)| key.clone())
      .collect::<Vec<_>>();
    for key in keys {
      self.entries.remove(&key);
    }
  }

  fn hides_remote(&self, key: StorageKeyWithSpace<'_>) -> bool {
    match key.key {
      StorageKey::StorageRootKey(bytes)
      | StorageKey::StorageKey {
        address_bytes: bytes,
        ..
      } => try_account_address(bytes, key.space)
        .is_ok_and(|address| self.cleared_storage.contains(&address)),
      StorageKey::CodeRootKey(bytes)
      | StorageKey::CodeKey {
        address_bytes: bytes,
        ..
      } => try_account_address(bytes, key.space)
        .is_ok_and(|address| self.cleared_code.contains(&address)),
      _ => false,
    }
  }
}

/// A version owns the cumulative local effect, so reads never walk parent chains.
pub struct ForkStateVersion {
  client: ForkClient,
  changes: LocalChanges,
}

impl ForkStateVersion {
  pub fn from_restored(client: ForkClient, changes: LocalChanges) -> Self {
    Self { client, changes }
  }

  pub fn changes(&self) -> &LocalChanges {
    &self.changes
  }

  pub fn base_client(&self) -> &ForkClient {
    &self.client
  }

  fn query_value(&self, key: StorageKeyWithSpace<'_>) -> Result<Option<StateValue>, ForkReadError> {
    match self.changes.get(key) {
      LocalLookup::Value(value) => Ok(Some(value.clone())),
      LocalLookup::Absent => Ok(None),
      LocalLookup::Inherit => self.client.state_value(key),
    }
  }

  pub fn native_account(&self, address: Address) -> Result<Option<Account>, ForkReadError> {
    Ok(
      self
        .query_value(StorageKey::new_account_key(&address).with_native_space())?
        .map(|record| record.account().clone()),
    )
  }

  pub fn global_parameter<K: GlobalParamKey>(&self) -> Result<U256, ForkReadError> {
    Ok(
      self
        .query_value(K::STORAGE_KEY)?
        .map(|record| record.storage().value())
        .unwrap_or_default(),
    )
  }

  pub fn native_storage_value(&self, address: Address, key: &[u8]) -> Result<U256, ForkReadError> {
    let key = StorageKey::new_storage_key(&address, key).with_native_space();
    Ok(match self.query_value(key)? {
      None | Some(StateValue::HiddenWhitelistEntry) => U256::zero(),
      Some(record) => record.storage().value(),
    })
  }

  pub fn deposit_list(&self, address: Address) -> Result<Option<DepositList>, ForkReadError> {
    Ok(
      self
        .query_value(StorageKey::new_deposit_list_key(&address).with_native_space())?
        .map(|record| record.deposit_list().clone()),
    )
  }

  pub fn vote_list(&self, address: Address) -> Result<Option<VoteStakeList>, ForkReadError> {
    Ok(
      self
        .query_value(StorageKey::new_vote_list_key(&address).with_native_space())?
        .map(|record| record.vote_list().clone()),
    )
  }

  pub fn inherits_native_account(&self, address: Address) -> bool {
    matches!(
      self.changes.account(&address.with_native_space()),
      LocalLookup::Inherit
    )
  }

  pub fn new(client: ForkClient, globals: [U256; TOTAL_GLOBAL_PARAMS]) -> Self {
    let mut changes = LocalChanges::default();
    for (key, index) in [
      (InterestRate::STORAGE_KEY, InterestRate::ID),
      (
        AccumulateInterestRate::STORAGE_KEY,
        AccumulateInterestRate::ID,
      ),
      (TotalIssued::STORAGE_KEY, TotalIssued::ID),
      (TotalStaking::STORAGE_KEY, TotalStaking::ID),
      (TotalStorage::STORAGE_KEY, TotalStorage::ID),
      (TotalEvmToken::STORAGE_KEY, TotalEvmToken::ID),
      (UsedStoragePoints::STORAGE_KEY, UsedStoragePoints::ID),
      (
        ConvertedStoragePoints::STORAGE_KEY,
        ConvertedStoragePoints::ID,
      ),
      (TotalPosStaking::STORAGE_KEY, TotalPosStaking::ID),
      (
        DistributablePoSInterest::STORAGE_KEY,
        DistributablePoSInterest::ID,
      ),
      (LastDistributeBlock::STORAGE_KEY, LastDistributeBlock::ID),
      (PowBaseReward::STORAGE_KEY, PowBaseReward::ID),
      (TotalBurnt1559::STORAGE_KEY, TotalBurnt1559::ID),
      (BaseFeeProp::STORAGE_KEY, BaseFeeProp::ID),
    ] {
      changes.entries.insert(
        key.to_key_bytes(),
        (!globals[index].is_zero())
          .then_some(StateValue::Storage(StorageEntry::new(globals[index], None))),
      );
    }
    Self { client, changes }
  }

  pub fn balance(&self, address: &AddressWithSpace) -> Result<U256, ForkReadError> {
    match self.changes.account(address) {
      LocalLookup::Value(account) => Ok(account.balance),
      LocalLookup::Absent => Ok(U256::zero()),
      LocalLookup::Inherit => self.client.balance(address),
    }
  }

  pub fn native_nonce(&self, address: Address) -> Result<U256, ForkReadError> {
    match self.changes.account(&address.with_native_space()) {
      LocalLookup::Value(account) => Ok(account.nonce),
      LocalLookup::Absent => Ok(U256::zero()),
      LocalLookup::Inherit => self
        .client
        .core_nonce_at(address, self.client.base().epoch_height),
    }
  }

  pub fn native_code(&self, address: Address) -> Result<Arc<Vec<u8>>, ForkReadError> {
    let expected_hash = match self.changes.account(&address.with_native_space()) {
      LocalLookup::Absent => return Ok(Arc::default()),
      LocalLookup::Value(account) => {
        let key = StorageKey::new_code_key(&address, &account.code_hash).with_native_space();
        match self.changes.get(key) {
          LocalLookup::Value(value) => return Ok(Arc::clone(value.code().code())),
          LocalLookup::Absent => return Ok(Arc::default()),
          LocalLookup::Inherit => {}
        }
        if account.code_hash == KECCAK_EMPTY {
          return Ok(Arc::default());
        }
        Some(account.code_hash)
      }
      LocalLookup::Inherit => {
        let key = StorageKey::new_code_root_key(&address).with_native_space();
        if self.changes.hides_remote(key) {
          return Ok(Arc::default());
        }
        None
      }
    };

    let code = self
      .client
      .core_code_at(address, self.client.base().epoch_height)?;
    if expected_hash.is_some_and(|expected| keccak(code.as_slice()) != expected) {
      return Err(ForkReadError::InvalidResponse(
        "Core code hash does not match the local account",
      ));
    }
    Ok(code)
  }

  pub fn native_storage(
    &self,
    address: Address,
    position: H256,
  ) -> Result<Option<H256>, ForkReadError> {
    let key = StorageKey::new_storage_key(&address, position.as_bytes()).with_native_space();
    match self.changes.get(key) {
      LocalLookup::Value(value) => Ok(Some(H256::from_uint(&value.storage().value()))),
      LocalLookup::Absent => Ok(None),
      LocalLookup::Inherit => {
        self
          .client
          .core_storage_at(address, position, self.client.base().epoch_height)
      }
    }
  }
}

/// Copy-on-write changes remain private until the caller publishes a version.
pub struct ForkStateCandidate {
  client: ForkClient,
  changes: LocalChanges,
}

impl ForkStateCandidate {
  pub fn new(parent: Arc<ForkStateVersion>) -> Self {
    Self {
      client: parent.client.clone(),
      changes: parent.changes.clone(),
    }
  }

  pub fn into_version(self) -> ForkStateVersion {
    ForkStateVersion {
      client: self.client,
      changes: self.changes,
    }
  }

  fn write_entry(&mut self, key: StorageKeyWithSpace<'_>, value: Option<StateValue>) {
    self.changes.entries.insert(key.to_key_bytes(), value);
  }

  fn value(&self, key: StorageKeyWithSpace<'_>) -> DbResult<Option<StateValue>> {
    match self.changes.get(key) {
      LocalLookup::Value(value) => Ok(Some(value.clone())),
      LocalLookup::Absent => Ok(None),
      LocalLookup::Inherit => self.client.state_value(key).map_err(state_error),
    }
  }

  fn clear_account(&mut self, address: &AddressWithSpace) {
    for key in [
      StorageKey::new_storage_root_key(&address.address),
      StorageKey::new_code_root_key(&address.address),
    ] {
      self
        .changes
        .remove_prefix(&key.with_space(address.space).to_key_bytes());
    }
    self.changes.cleared_storage.insert(*address);
    self.changes.cleared_code.insert(*address);
    for key in [
      StorageKey::new_account_key(&address.address),
      StorageKey::new_deposit_list_key(&address.address),
      StorageKey::new_vote_list_key(&address.address),
    ] {
      self.write_entry(key.with_space(address.space), None);
    }
  }
}

impl Database for ForkStateCandidate {
  fn is_initialized(&self) -> DbResult<bool> {
    // Construction requires all base globals, including any zero values.
    Ok(true)
  }

  fn get_account(&self, address: &AddressWithSpace) -> DbResult<Option<Account>> {
    let key = StorageKey::new_account_key(&address.address).with_space(address.space);
    Ok(self.value(key)?.map(|value| value.account().clone()))
  }

  fn get_account_balance(&self, address: &AddressWithSpace) -> DbResult<U256> {
    match self.changes.account(address) {
      LocalLookup::Value(account) => Ok(account.balance),
      LocalLookup::Absent => Ok(U256::zero()),
      LocalLookup::Inherit => self.client.balance(address).map_err(state_error),
    }
  }

  fn get_code(&self, address: &AddressWithSpace, hash: &H256) -> DbResult<Option<CodeEntry>> {
    let key = StorageKey::new_code_key(&address.address, hash).with_space(address.space);
    Ok(self.value(key)?.map(|value| value.code().clone()))
  }

  fn get_storage_entry(
    &self,
    address: &AddressWithSpace,
    key: &[u8],
  ) -> DbResult<Option<StorageEntry>> {
    let key = StorageKey::new_storage_key(&address.address, key).with_space(address.space);
    Ok(match self.value(key)? {
      // The read boundary reports this approximation. Local writes always
      // retain concrete values and take precedence over the hidden base entry.
      Some(StateValue::HiddenWhitelistEntry) | None => None,
      Some(value) => Some(value.storage()),
    })
  }

  fn storage_points_initialized(&self, address: &Address) -> DbResult<bool> {
    // This resolves a fact of the fixed base. The caller keeps local amounts
    // and stores the resolved flag in its own account/checkpoint/version.
    self
      .client
      .storage_points_initialized(address)
      .map_err(state_error)
  }

  fn get_deposit_list(&self, address: &AddressWithSpace) -> DbResult<Option<DepositList>> {
    address.assert_native();
    let key = StorageKey::new_deposit_list_key(&address.address).with_native_space();
    Ok(self.value(key)?.map(|value| value.deposit_list().clone()))
  }

  fn get_vote_list(&self, address: &AddressWithSpace) -> DbResult<Option<VoteStakeList>> {
    address.assert_native();
    let key = StorageKey::new_vote_list_key(&address.address).with_native_space();
    Ok(self.value(key)?.map(|value| value.vote_list().clone()))
  }

  fn get_global_param(&self, key: StorageKeyWithSpace<'_>) -> DbResult<Option<U256>> {
    Ok(self.value(key)?.map(|value| value.storage().value()))
  }

  fn visit_storage(
    &mut self,
    address: &AddressWithSpace,
    prefix: &[u8],
    visitor: &mut StorageVisitor<'_>,
  ) -> DbResult<()> {
    if !self.changes.cleared_storage.contains(address) {
      return Err(state_error(ForkStateError::IncompleteRange));
    }
    let prefix = if prefix.is_empty() {
      StorageKey::new_storage_root_key(&address.address)
    } else {
      StorageKey::new_storage_key(&address.address, prefix)
    }
    .with_space(address.space)
    .to_key_bytes();
    for (key, value) in self.changes.entries.range(prefix.clone()..) {
      if !key.starts_with(&prefix) {
        break;
      }
      let Some(value) = value else {
        continue;
      };
      let key = StorageKeyWithSpace::from_key_bytes::<primitives::SkipInputCheck>(key);
      if let StorageKey::StorageKey { storage_key, .. } = key.key {
        visitor(storage_key, &|| Ok(value.storage()))?;
      }
    }
    Ok(())
  }

  fn set_account(
    &mut self,
    account: &Account,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    let address = account.address();
    let key = StorageKey::new_account_key(&address.address).with_space(address.space);
    let value = (!account.is_default()).then(|| StateValue::Account(Arc::new(account.clone())));
    self.write_entry(key, value);
    Ok(())
  }

  fn set_code(
    &mut self,
    address: &AddressWithSpace,
    hash: &H256,
    code: &CodeEntry,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    let key = StorageKey::new_code_key(&address.address, hash).with_space(address.space);
    self.write_entry(
      key,
      (!code.is_default()).then(|| StateValue::Code(code.clone())),
    );
    Ok(())
  }

  fn set_storage_entry(
    &mut self,
    address: &AddressWithSpace,
    key: &[u8],
    entry: &StorageEntry,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    let key = StorageKey::new_storage_key(&address.address, key).with_space(address.space);
    self.write_entry(
      key,
      (!entry.value().is_zero()).then_some(StateValue::Storage(*entry)),
    );
    Ok(())
  }

  fn set_deposit_list(
    &mut self,
    address: &AddressWithSpace,
    list: &DepositList,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    address.assert_native();
    let key = StorageKey::new_deposit_list_key(&address.address).with_native_space();
    self.write_entry(
      key,
      (!list.0.is_empty()).then(|| StateValue::DepositList(Arc::new(list.clone()))),
    );
    Ok(())
  }

  fn set_vote_list(
    &mut self,
    address: &AddressWithSpace,
    list: &VoteStakeList,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    address.assert_native();
    let key = StorageKey::new_vote_list_key(&address.address).with_native_space();
    self.write_entry(
      key,
      (!list.0.is_empty()).then(|| StateValue::VoteList(Arc::new(list.clone()))),
    );
    Ok(())
  }

  fn set_global_param(
    &mut self,
    key: StorageKeyWithSpace<'_>,
    value: &U256,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    self.write_entry(
      key,
      (!value.is_zero()).then_some(StateValue::Storage(StorageEntry::new(*value, None))),
    );
    Ok(())
  }

  fn set_storage_layout(
    &mut self,
    _address: &AddressWithSpace,
    _layout: StorageLayout,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    Ok(())
  }

  fn delete_account(
    &mut self,
    address: &AddressWithSpace,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    self.clear_account(address);
    Ok(())
  }

  fn flush(&mut self, _debug_record: Option<&mut ComputeEpochDebugRecord>) -> DbResult<()> {
    Ok(())
  }
}

fn try_account_address(bytes: &[u8], space: Space) -> Result<AddressWithSpace, ForkReadError> {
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

fn state_error(error: impl std::error::Error + Send + Sync + 'static) -> cfx_statedb::Error {
  cfx_storage_types::Error::Io(io::Error::other(error)).into()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_support::MockFork;

  #[test]
  fn cow_overlay_hides_deleted_remote_storage_and_gates_range_visits() {
    let contract = Address::from([0x80; 20]).with_native_space();
    let slot = [0x01; 32];
    let key = StorageKey::new_storage_key(&contract.address, &slot)
      .with_native_space()
      .to_key_bytes();
    let remote = MockFork::new(
      vec![(
        key,
        Some(StateValue::Storage(StorageEntry::with_unknown_owner(
          U256::from(42),
        ))),
      )],
      None,
    );
    let parent = Arc::new(ForkStateVersion::new(
      remote.client.clone(),
      [U256::zero(); TOTAL_GLOBAL_PARAMS],
    ));
    let mut candidate = ForkStateCandidate::new(Arc::clone(&parent));

    // Inherited contract cannot be range-visited before its remote storage is cleared.
    assert!(
      candidate
        .visit_storage(&contract, &[], &mut |_, _| Ok(()))
        .is_err()
    );
    assert_eq!(
      candidate
        .get_storage_entry(&contract, &slot)
        .unwrap()
        .unwrap()
        .value(),
      U256::from(42)
    );

    // Deleting the account tombstones remote storage, enables visit_storage, and isolates parent.
    candidate.delete_account(&contract, None).unwrap();
    assert_eq!(candidate.get_storage_entry(&contract, &slot).unwrap(), None);

    let local_slot = [0x02; 32];
    candidate
      .set_storage_entry(
        &contract,
        &local_slot,
        &StorageEntry::new(U256::from(99), Some(contract.address)),
        None,
      )
      .unwrap();
    let mut visited = Vec::new();
    candidate
      .visit_storage(&contract, &[], &mut |k, v| {
        visited.push((k.to_vec(), v()?.value()));
        Ok(())
      })
      .unwrap();
    assert_eq!(visited, vec![(local_slot.to_vec(), U256::from(99))]);

    // Parent snapshot stays unaffected by candidate mutations.
    let sibling = ForkStateCandidate::new(Arc::clone(&parent));
    assert_eq!(
      sibling
        .get_storage_entry(&contract, &slot)
        .unwrap()
        .unwrap()
        .value(),
      U256::from(42)
    );
  }
}
