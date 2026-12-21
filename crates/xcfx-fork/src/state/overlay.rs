//! Typed, copy-on-write local state changes layered over a fixed remote base.

use std::{io, sync::Arc};

use cfx_internal_common::debug::ComputeEpochDebugRecord;
use cfx_statedb::{Result as DbResult, global_params::*};
use cfx_types::{Address, AddressSpaceUtil, AddressWithSpace, BigEndianHash, H256, Space, U256};
use imbl::{HashMap, HashSet, OrdMap};
use keccak_hash::{KECCAK_EMPTY, keccak};
use primitives::{DepositList, StorageKey, StorageKeyWithSpace, StorageLayout, VoteStakeList};
use thiserror::Error;
use xcfx_state::{
  account::Account,
  database::{CodeEntry, Database, StorageEntry, StorageVisitor},
};

use crate::service::{ForkClient, ForkReadError};

use super::key::{StateKey, StateValue, try_account_address};

const GLOBAL_PARAM_KEYS: [(StorageKeyWithSpace<'static>, usize); TOTAL_GLOBAL_PARAMS] = [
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
];

// Compile-time check that GLOBAL_PARAM_KEYS maps every global parameter ID exactly once.
const _: () = {
  let mut seen = [false; TOTAL_GLOBAL_PARAMS];
  let mut i = 0;
  while i < GLOBAL_PARAM_KEYS.len() {
    let (key, index) = GLOBAL_PARAM_KEYS[i];
    assert!(
      matches!(key.key, StorageKey::StorageKey { .. }),
      "global parameter key must be a storage key"
    );
    assert!(
      index < TOTAL_GLOBAL_PARAMS,
      "global parameter ID out of range"
    );
    assert!(!seen[index], "duplicate global parameter mapping");
    seen[index] = true;
    i += 1;
  }
  let mut j = 0;
  while j < seen.len() {
    assert!(seen[j], "missing global parameter mapping");
    j += 1;
  }
};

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

/// Incremental canonical-key diff between two consecutive `LocalChanges` versions.
pub struct LocalChangesDiff {
  pub writes: Vec<(Vec<u8>, Option<StateValue>)>,
  pub removals: Vec<Vec<u8>>,
}

/// Cumulative, strongly typed local modifications layered over a fixed remote base.
///
/// All maps are persistent CoW structures so branching and publishing versions are O(1),
/// point reads avoid key-byte heap allocations, and per-account clears are O(1).
#[derive(Clone, Debug, Default)]
pub struct LocalChanges {
  accounts: HashMap<AddressWithSpace, Option<Arc<Account>>>,
  codes: HashMap<AddressWithSpace, HashMap<H256, Option<CodeEntry>>>,
  storage: HashMap<AddressWithSpace, OrdMap<Box<[u8]>, Option<StorageEntry>>>,
  deposit_lists: HashMap<Address, Option<Arc<DepositList>>>,
  vote_lists: HashMap<Address, Option<Arc<VoteStakeList>>>,
  cleared_storage: HashSet<AddressWithSpace>,
  cleared_code: HashSet<AddressWithSpace>,
}

impl LocalChanges {
  pub fn cleared_storage(&self) -> &HashSet<AddressWithSpace> {
    &self.cleared_storage
  }

  pub fn cleared_code(&self) -> &HashSet<AddressWithSpace> {
    &self.cleared_code
  }

  pub fn cleared_storage_mut(&mut self) -> &mut HashSet<AddressWithSpace> {
    &mut self.cleared_storage
  }

  pub fn cleared_code_mut(&mut self) -> &mut HashSet<AddressWithSpace> {
    &mut self.cleared_code
  }

  fn account(&self, address: &AddressWithSpace) -> LocalLookup<&Arc<Account>> {
    match self.accounts.get(address) {
      Some(Some(account)) => LocalLookup::Value(account),
      Some(None) => LocalLookup::Absent,
      None => LocalLookup::Inherit,
    }
  }

  fn code(&self, address: &AddressWithSpace, hash: &H256) -> LocalLookup<&CodeEntry> {
    if let Some(entry) = self.codes.get(address).and_then(|codes| codes.get(hash)) {
      return match entry {
        Some(code) => LocalLookup::Value(code),
        None => LocalLookup::Absent,
      };
    }
    if self.cleared_code.contains(address) {
      LocalLookup::Absent
    } else {
      LocalLookup::Inherit
    }
  }

  fn storage(&self, address: &AddressWithSpace, key: &[u8]) -> LocalLookup<StorageEntry> {
    if let Some(entry) = self
      .storage
      .get(address)
      .and_then(|entries| entries.get(key))
    {
      return match entry {
        Some(entry) => LocalLookup::Value(*entry),
        None => LocalLookup::Absent,
      };
    }
    if self.cleared_storage.contains(address) {
      LocalLookup::Absent
    } else {
      LocalLookup::Inherit
    }
  }

  fn deposit_list(&self, address: &Address) -> LocalLookup<&Arc<DepositList>> {
    match self.deposit_lists.get(address) {
      Some(Some(list)) => LocalLookup::Value(list),
      Some(None) => LocalLookup::Absent,
      None => LocalLookup::Inherit,
    }
  }

  fn vote_list(&self, address: &Address) -> LocalLookup<&Arc<VoteStakeList>> {
    match self.vote_lists.get(address) {
      Some(Some(list)) => LocalLookup::Value(list),
      Some(None) => LocalLookup::Absent,
      None => LocalLookup::Inherit,
    }
  }

  fn set_account_entry(&mut self, address: AddressWithSpace, value: Option<Arc<Account>>) {
    self.accounts.insert(address, value);
  }

  fn insert_raw_code_entry(
    &mut self,
    address: AddressWithSpace,
    hash: H256,
    value: Option<CodeEntry>,
  ) {
    self.codes.entry(address).or_default().insert(hash, value);
  }

  fn write_code_entry(&mut self, address: AddressWithSpace, hash: H256, value: Option<CodeEntry>) {
    if value.is_none() && self.cleared_code.contains(&address) {
      if let Some(codes) = self.codes.get_mut(&address) {
        codes.remove(&hash);
        if codes.is_empty() {
          self.codes.remove(&address);
        }
      }
      return;
    }
    self.insert_raw_code_entry(address, hash, value);
  }

  fn insert_raw_storage_entry(
    &mut self,
    address: AddressWithSpace,
    key: &[u8],
    value: Option<StorageEntry>,
  ) {
    self
      .storage
      .entry(address)
      .or_default()
      .insert(key.into(), value);
  }

  fn write_storage_entry(
    &mut self,
    address: AddressWithSpace,
    key: &[u8],
    value: Option<StorageEntry>,
  ) {
    if value.is_none() && self.cleared_storage.contains(&address) {
      if let Some(slots) = self.storage.get_mut(&address) {
        slots.remove(key);
        if slots.is_empty() {
          self.storage.remove(&address);
        }
      }
      return;
    }
    self.insert_raw_storage_entry(address, key, value);
  }

  fn set_deposit_list_entry(&mut self, address: Address, value: Option<Arc<DepositList>>) {
    self.deposit_lists.insert(address, value);
  }

  fn set_vote_list_entry(&mut self, address: Address, value: Option<Arc<VoteStakeList>>) {
    self.vote_lists.insert(address, value);
  }

  fn clear_account(&mut self, address: &AddressWithSpace) {
    self.storage.remove(address);
    self.codes.remove(address);
    self.cleared_storage.insert(*address);
    self.cleared_code.insert(*address);
    self.accounts.insert(*address, None);
    if address.space == Space::Native {
      self.deposit_lists.insert(address.address, None);
      self.vote_lists.insert(address.address, None);
    }
  }

  /// Computes only the canonical storage-key entries that changed between `previous` and `next`,
  /// skipping structurally shared `imbl` subtrees in O(1).
  pub fn diff_raw_entries(previous: &Self, next: &Self) -> LocalChangesDiff {
    let mut writes = Vec::new();
    let mut removals = Vec::new();

    if !previous.accounts.ptr_eq(&next.accounts) {
      for (address, value) in &next.accounts {
        if previous.accounts.get(address) != Some(value) {
          let key = StorageKey::new_account_key(&address.address)
            .with_space(address.space)
            .to_key_bytes();
          writes.push((
            key,
            value.as_ref().map(|a| StateValue::Account(Arc::clone(a))),
          ));
        }
      }
      for address in previous.accounts.keys() {
        if !next.accounts.contains_key(address) {
          removals.push(
            StorageKey::new_account_key(&address.address)
              .with_space(address.space)
              .to_key_bytes(),
          );
        }
      }
    }

    if !previous.codes.ptr_eq(&next.codes) {
      for (address, next_codes) in &next.codes {
        let prev_codes = previous.codes.get(address);
        if prev_codes.is_some_and(|prev| prev.ptr_eq(next_codes)) {
          continue;
        }
        for (hash, value) in next_codes {
          if prev_codes.and_then(|prev| prev.get(hash)) != Some(value) {
            let key = StorageKey::new_code_key(&address.address, hash)
              .with_space(address.space)
              .to_key_bytes();
            writes.push((key, value.clone().map(StateValue::Code)));
          }
        }
        if let Some(prev_codes) = prev_codes {
          for hash in prev_codes.keys() {
            if !next_codes.contains_key(hash) {
              removals.push(
                StorageKey::new_code_key(&address.address, hash)
                  .with_space(address.space)
                  .to_key_bytes(),
              );
            }
          }
        }
      }
      for (address, prev_codes) in &previous.codes {
        if !next.codes.contains_key(address) {
          for hash in prev_codes.keys() {
            removals.push(
              StorageKey::new_code_key(&address.address, hash)
                .with_space(address.space)
                .to_key_bytes(),
            );
          }
        }
      }
    }

    if !previous.storage.ptr_eq(&next.storage) {
      for (address, next_slots) in &next.storage {
        let prev_slots = previous.storage.get(address);
        if prev_slots.is_some_and(|prev| prev.ptr_eq(next_slots)) {
          continue;
        }
        for (slot_key, value) in next_slots {
          if prev_slots.and_then(|prev| prev.get(slot_key.as_ref())) != Some(value) {
            let key = StorageKey::new_storage_key(&address.address, slot_key)
              .with_space(address.space)
              .to_key_bytes();
            writes.push((key, value.map(StateValue::Storage)));
          }
        }
        if let Some(prev_slots) = prev_slots {
          for slot_key in prev_slots.keys() {
            if !next_slots.contains_key(slot_key.as_ref()) {
              removals.push(
                StorageKey::new_storage_key(&address.address, slot_key)
                  .with_space(address.space)
                  .to_key_bytes(),
              );
            }
          }
        }
      }
      for (address, prev_slots) in &previous.storage {
        if !next.storage.contains_key(address) {
          for slot_key in prev_slots.keys() {
            removals.push(
              StorageKey::new_storage_key(&address.address, slot_key)
                .with_space(address.space)
                .to_key_bytes(),
            );
          }
        }
      }
    }

    if !previous.deposit_lists.ptr_eq(&next.deposit_lists) {
      for (address, value) in &next.deposit_lists {
        if previous.deposit_lists.get(address) != Some(value) {
          let key = StorageKey::new_deposit_list_key(address)
            .with_native_space()
            .to_key_bytes();
          writes.push((
            key,
            value
              .as_ref()
              .map(|l| StateValue::DepositList(Arc::clone(l))),
          ));
        }
      }
      for address in previous.deposit_lists.keys() {
        if !next.deposit_lists.contains_key(address) {
          removals.push(
            StorageKey::new_deposit_list_key(address)
              .with_native_space()
              .to_key_bytes(),
          );
        }
      }
    }

    if !previous.vote_lists.ptr_eq(&next.vote_lists) {
      for (address, value) in &next.vote_lists {
        if previous.vote_lists.get(address) != Some(value) {
          let key = StorageKey::new_vote_list_key(address)
            .with_native_space()
            .to_key_bytes();
          writes.push((
            key,
            value.as_ref().map(|l| StateValue::VoteList(Arc::clone(l))),
          ));
        }
      }
      for address in previous.vote_lists.keys() {
        if !next.vote_lists.contains_key(address) {
          removals.push(
            StorageKey::new_vote_list_key(address)
              .with_native_space()
              .to_key_bytes(),
          );
        }
      }
    }

    LocalChangesDiff { writes, removals }
  }

  /// Inserts one decoded state-file entry after validating key/value type consistency.
  pub fn apply_raw_entry(
    &mut self,
    key: StorageKeyWithSpace<'_>,
    value: Option<StateValue>,
  ) -> Result<(), &'static str> {
    match key.key {
      StorageKey::AccountKey(bytes) => {
        let address =
          try_account_address(bytes, key.space).map_err(|_| "invalid Fork account key")?;
        let account = match value {
          None => None,
          Some(StateValue::Account(account)) if *account.address() == address => Some(account),
          Some(_) => return Err("Fork local key and value disagree"),
        };
        self.set_account_entry(address, account);
      }
      StorageKey::CodeKey {
        address_bytes,
        code_hash_bytes,
      } => {
        let address =
          try_account_address(address_bytes, key.space).map_err(|_| "invalid Fork code key")?;
        if code_hash_bytes.len() != 32 {
          return Err("invalid Fork code hash length");
        }
        let hash = H256::from_slice(code_hash_bytes);
        let code = match value {
          None => None,
          Some(StateValue::Code(code)) if keccak(code.code().as_slice()) == hash => Some(code),
          Some(_) => return Err("Fork local key and value disagree"),
        };
        self.insert_raw_code_entry(address, hash, code);
      }
      StorageKey::StorageKey {
        address_bytes,
        storage_key,
      } => {
        let address =
          try_account_address(address_bytes, key.space).map_err(|_| "invalid Fork storage key")?;
        let entry = match value {
          None => None,
          Some(StateValue::Storage(entry)) => Some(entry),
          Some(_) => return Err("Fork local key and value disagree"),
        };
        self.insert_raw_storage_entry(address, storage_key, entry);
      }
      StorageKey::DepositListKey(bytes) if key.space == Space::Native => {
        let address = try_account_address(bytes, key.space)
          .map_err(|_| "invalid Fork deposit-list key")?
          .address;
        let list = match value {
          None => None,
          Some(StateValue::DepositList(list)) => Some(list),
          Some(_) => return Err("Fork local key and value disagree"),
        };
        self.set_deposit_list_entry(address, list);
      }
      StorageKey::VoteListKey(bytes) if key.space == Space::Native => {
        let address = try_account_address(bytes, key.space)
          .map_err(|_| "invalid Fork vote-list key")?
          .address;
        let list = match value {
          None => None,
          Some(StateValue::VoteList(list)) => Some(list),
          Some(_) => return Err("Fork local key and value disagree"),
        };
        self.set_vote_list_entry(address, list);
      }
      _ => return Err("invalid Fork state key"),
    }
    Ok(())
  }

  /// Removes a previously written local entry; returns `false` if the key was absent.
  pub fn remove_raw_entry(&mut self, key: StorageKeyWithSpace<'_>) -> bool {
    match key.key {
      StorageKey::AccountKey(bytes) => try_account_address(bytes, key.space)
        .ok()
        .and_then(|address| self.accounts.remove(&address))
        .is_some(),
      StorageKey::CodeKey {
        address_bytes,
        code_hash_bytes,
      } => {
        if code_hash_bytes.len() != 32 {
          return false;
        }
        let Ok(address) = try_account_address(address_bytes, key.space) else {
          return false;
        };
        let hash = H256::from_slice(code_hash_bytes);
        let removed = self
          .codes
          .get_mut(&address)
          .and_then(|codes| codes.remove(&hash))
          .is_some();
        if self.codes.get(&address).is_some_and(HashMap::is_empty) {
          self.codes.remove(&address);
        }
        removed
      }
      StorageKey::StorageKey {
        address_bytes,
        storage_key,
      } => {
        let Ok(address) = try_account_address(address_bytes, key.space) else {
          return false;
        };
        let removed = self
          .storage
          .get_mut(&address)
          .and_then(|slots| slots.remove(storage_key))
          .is_some();
        if self.storage.get(&address).is_some_and(OrdMap::is_empty) {
          self.storage.remove(&address);
        }
        removed
      }
      StorageKey::DepositListKey(bytes) if key.space == Space::Native => {
        try_account_address(bytes, key.space)
          .ok()
          .and_then(|address| self.deposit_lists.remove(&address.address))
          .is_some()
      }
      StorageKey::VoteListKey(bytes) if key.space == Space::Native => {
        try_account_address(bytes, key.space)
          .ok()
          .and_then(|address| self.vote_lists.remove(&address.address))
          .is_some()
      }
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

  pub fn client(&self) -> &ForkClient {
    &self.client
  }

  pub fn new(client: ForkClient, globals: [U256; TOTAL_GLOBAL_PARAMS]) -> Self {
    let mut changes = LocalChanges::default();
    for (key, index) in GLOBAL_PARAM_KEYS {
      let StorageKey::StorageKey {
        address_bytes,
        storage_key,
      } = key.key
      else {
        unreachable!("verified at compile time");
      };
      let address = AddressWithSpace {
        address: Address::from_slice(address_bytes),
        space: key.space,
      };
      changes.insert_raw_storage_entry(
        address,
        storage_key,
        (!globals[index].is_zero()).then_some(StorageEntry::new(globals[index], None)),
      );
    }
    Self { client, changes }
  }

  pub fn native_account(&self, address: Address) -> Result<Option<Account>, ForkReadError> {
    let address = address.with_native_space();
    match self.changes.account(&address) {
      LocalLookup::Value(account) => Ok(Some((**account).clone())),
      LocalLookup::Absent => Ok(None),
      LocalLookup::Inherit => Ok(
        self
          .client
          .state_value(StorageKey::new_account_key(&address.address).with_native_space())?
          .map(|record| (**record.account()).clone()),
      ),
    }
  }

  pub fn global_parameter<K: GlobalParamKey>(&self) -> Result<U256, ForkReadError> {
    let address = K::ADDRESS.with_space(K::SPACE);
    match self.changes.storage(&address, K::KEY) {
      LocalLookup::Value(entry) => Ok(entry.value()),
      LocalLookup::Absent => Ok(U256::zero()),
      LocalLookup::Inherit => Ok(
        self
          .client
          .state_value(K::STORAGE_KEY)?
          .map(|record| record.storage().value())
          .unwrap_or_default(),
      ),
    }
  }

  /// Reads an internal-contract storage word (including variable-length keys such as whitelist entries).
  pub fn native_internal_storage(
    &self,
    address: Address,
    key: &[u8],
  ) -> Result<U256, ForkReadError> {
    let address = address.with_native_space();
    match self.changes.storage(&address, key) {
      LocalLookup::Value(entry) => Ok(entry.value()),
      LocalLookup::Absent => Ok(U256::zero()),
      LocalLookup::Inherit => {
        let storage_key = StorageKey::new_storage_key(&address.address, key).with_native_space();
        Ok(match self.client.state_value(storage_key)? {
          None | Some(StateValue::HiddenWhitelistEntry) => U256::zero(),
          Some(record) => record.storage().value(),
        })
      }
    }
  }

  pub fn deposit_list(&self, address: Address) -> Result<Option<DepositList>, ForkReadError> {
    match self.changes.deposit_list(&address) {
      LocalLookup::Value(list) => Ok(Some((**list).clone())),
      LocalLookup::Absent => Ok(None),
      LocalLookup::Inherit => Ok(
        self
          .client
          .state_value(StorageKey::new_deposit_list_key(&address).with_native_space())?
          .map(|record| (**record.deposit_list()).clone()),
      ),
    }
  }

  pub fn vote_list(&self, address: Address) -> Result<Option<VoteStakeList>, ForkReadError> {
    match self.changes.vote_list(&address) {
      LocalLookup::Value(list) => Ok(Some((**list).clone())),
      LocalLookup::Absent => Ok(None),
      LocalLookup::Inherit => Ok(
        self
          .client
          .state_value(StorageKey::new_vote_list_key(&address).with_native_space())?
          .map(|record| (**record.vote_list()).clone()),
      ),
    }
  }

  pub fn inherits_native_account(&self, address: Address) -> bool {
    matches!(
      self.changes.account(&address.with_native_space()),
      LocalLookup::Inherit
    )
  }

  pub fn balance(&self, address: &AddressWithSpace) -> Result<U256, ForkReadError> {
    match self.changes.account(address) {
      LocalLookup::Value(account) => Ok(account.balance),
      LocalLookup::Absent => Ok(U256::zero()),
      LocalLookup::Inherit => self.client.balance(address),
    }
  }

  pub fn native_nonce(&self, address: Address) -> Result<U256, ForkReadError> {
    let addr = address.with_native_space();
    match self.changes.account(&addr) {
      LocalLookup::Value(account) => Ok(account.nonce),
      LocalLookup::Absent => Ok(U256::zero()),
      LocalLookup::Inherit => self
        .client
        .core_nonce_at(address, self.client.base().anchor.epoch_height),
    }
  }

  pub fn native_code(&self, address: Address) -> Result<Arc<Vec<u8>>, ForkReadError> {
    let addr = address.with_native_space();
    let known_hash = match self.changes.account(&addr) {
      LocalLookup::Absent => return Ok(Arc::default()),
      LocalLookup::Value(account) => {
        match self.changes.code(&addr, &account.code_hash) {
          LocalLookup::Value(code) => return Ok(Arc::clone(code.code())),
          LocalLookup::Absent => return Ok(Arc::default()),
          LocalLookup::Inherit => {}
        }
        if account.code_hash == KECCAK_EMPTY {
          return Ok(Arc::default());
        }
        Some(account.code_hash)
      }
      LocalLookup::Inherit => {
        if self.changes.cleared_code.contains(&addr) {
          return Ok(Arc::default());
        }
        match self.client.cached_state_value(&StateKey::Account(addr))? {
          Some(None) => return Ok(Arc::default()),
          Some(Some(account)) => {
            let code_hash = account.account().code_hash;
            if code_hash == KECCAK_EMPTY {
              return Ok(Arc::default());
            }
            Some(code_hash)
          }
          None => None,
        }
      }
    };

    // When the code hash is known, read through `state_value` so cache lookup,
    // hash verification, and cache backfill all share one path.
    if let Some(code_hash) = known_hash {
      let key = StorageKey::new_code_key(&address, &code_hash).with_native_space();
      return Ok(
        self
          .client
          .state_value(key)?
          .map_or_else(Arc::default, |value| Arc::clone(value.code().code())),
      );
    }

    self
      .client
      .core_code_at(address, self.client.base().anchor.epoch_height)
  }

  /// Reads a 32-byte Core storage slot, preserving absence and reusing the read cache and offline seed.
  pub fn native_storage_slot(
    &self,
    address: Address,
    position: H256,
  ) -> Result<Option<H256>, ForkReadError> {
    let addr = address.with_native_space();
    match self.changes.storage(&addr, position.as_bytes()) {
      LocalLookup::Value(entry) => Ok(Some(H256::from_uint(&entry.value()))),
      LocalLookup::Absent => Ok(None),
      LocalLookup::Inherit => {
        let key = StorageKey::new_storage_key(&address, position.as_bytes()).with_native_space();
        Ok(
          self
            .client
            .state_value(key)?
            .map(|value| H256::from_uint(&value.storage().value())),
        )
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
}

impl Database for ForkStateCandidate {
  fn is_initialized(&self) -> DbResult<bool> {
    // Construction requires all base globals, including any zero values.
    Ok(true)
  }

  fn get_account(&self, address: &AddressWithSpace) -> DbResult<Option<Account>> {
    match self.changes.account(address) {
      LocalLookup::Value(account) => Ok(Some((**account).clone())),
      LocalLookup::Absent => Ok(None),
      LocalLookup::Inherit => {
        let key = StorageKey::new_account_key(&address.address).with_space(address.space);
        Ok(
          self
            .client
            .state_value(key)
            .map_err(state_error)?
            .map(|value| (**value.account()).clone()),
        )
      }
    }
  }

  fn get_account_balance(&self, address: &AddressWithSpace) -> DbResult<U256> {
    match self.changes.account(address) {
      LocalLookup::Value(account) => Ok(account.balance),
      LocalLookup::Absent => Ok(U256::zero()),
      LocalLookup::Inherit => self.client.balance(address).map_err(state_error),
    }
  }

  fn get_code(&self, address: &AddressWithSpace, hash: &H256) -> DbResult<Option<CodeEntry>> {
    match self.changes.code(address, hash) {
      LocalLookup::Value(code) => Ok(Some(code.clone())),
      LocalLookup::Absent => Ok(None),
      LocalLookup::Inherit => {
        let key = StorageKey::new_code_key(&address.address, hash).with_space(address.space);
        Ok(
          self
            .client
            .state_value(key)
            .map_err(state_error)?
            .map(|value| value.code().clone()),
        )
      }
    }
  }

  fn get_storage_entry(
    &self,
    address: &AddressWithSpace,
    key: &[u8],
  ) -> DbResult<Option<StorageEntry>> {
    match self.changes.storage(address, key) {
      LocalLookup::Value(entry) => Ok(Some(entry)),
      LocalLookup::Absent => Ok(None),
      LocalLookup::Inherit => {
        let storage_key =
          StorageKey::new_storage_key(&address.address, key).with_space(address.space);
        Ok(
          match self.client.state_value(storage_key).map_err(state_error)? {
            // The read boundary reports this approximation. Local writes always
            // retain concrete values and take precedence over the hidden base entry.
            Some(StateValue::HiddenWhitelistEntry) | None => None,
            Some(value) => Some(value.storage()),
          },
        )
      }
    }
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
    match self.changes.deposit_list(&address.address) {
      LocalLookup::Value(list) => Ok(Some((**list).clone())),
      LocalLookup::Absent => Ok(None),
      LocalLookup::Inherit => {
        let key = StorageKey::new_deposit_list_key(&address.address).with_native_space();
        Ok(
          self
            .client
            .state_value(key)
            .map_err(state_error)?
            .map(|value| (**value.deposit_list()).clone()),
        )
      }
    }
  }

  fn get_vote_list(&self, address: &AddressWithSpace) -> DbResult<Option<VoteStakeList>> {
    address.assert_native();
    match self.changes.vote_list(&address.address) {
      LocalLookup::Value(list) => Ok(Some((**list).clone())),
      LocalLookup::Absent => Ok(None),
      LocalLookup::Inherit => {
        let key = StorageKey::new_vote_list_key(&address.address).with_native_space();
        Ok(
          self
            .client
            .state_value(key)
            .map_err(state_error)?
            .map(|value| (**value.vote_list()).clone()),
        )
      }
    }
  }

  fn get_global_param(&self, key: StorageKeyWithSpace<'_>) -> DbResult<Option<U256>> {
    if let StorageKey::StorageKey {
      address_bytes,
      storage_key,
    } = key.key
      && let Ok(address) = try_account_address(address_bytes, key.space)
    {
      return match self.changes.storage(&address, storage_key) {
        LocalLookup::Value(entry) => Ok(Some(entry.value())),
        LocalLookup::Absent => Ok(None),
        LocalLookup::Inherit => Ok(
          self
            .client
            .state_value(key)
            .map_err(state_error)?
            .map(|value| value.storage().value()),
        ),
      };
    }
    Ok(
      self
        .client
        .state_value(key)
        .map_err(state_error)?
        .map(|value| value.storage().value()),
    )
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
    let Some(entries) = self.changes.storage.get(address) else {
      return Ok(());
    };
    let iter = entries.range::<_, [u8]>((
      std::ops::Bound::Included(prefix),
      std::ops::Bound::Unbounded,
    ));
    for (key, value) in iter {
      if !key.starts_with(prefix) {
        break;
      }
      if let Some(entry) = value {
        visitor(key, &|| Ok(*entry))?;
      }
    }
    Ok(())
  }

  fn set_account(
    &mut self,
    account: &Account,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    let address = *account.address();
    let value = (!account.is_default()).then(|| Arc::new(account.clone()));
    self.changes.set_account_entry(address, value);
    Ok(())
  }

  fn set_code(
    &mut self,
    address: &AddressWithSpace,
    hash: &H256,
    code: &CodeEntry,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    let value = (!code.is_default()).then(|| code.clone());
    self.changes.write_code_entry(*address, *hash, value);
    Ok(())
  }

  fn set_storage_entry(
    &mut self,
    address: &AddressWithSpace,
    key: &[u8],
    entry: &StorageEntry,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    let value = (!entry.value().is_zero()).then_some(*entry);
    self.changes.write_storage_entry(*address, key, value);
    Ok(())
  }

  fn set_deposit_list(
    &mut self,
    address: &AddressWithSpace,
    list: &DepositList,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    address.assert_native();
    let value = (!list.0.is_empty()).then(|| Arc::new(list.clone()));
    self.changes.set_deposit_list_entry(address.address, value);
    Ok(())
  }

  fn set_vote_list(
    &mut self,
    address: &AddressWithSpace,
    list: &VoteStakeList,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    address.assert_native();
    let value = (!list.0.is_empty()).then(|| Arc::new(list.clone()));
    self.changes.set_vote_list_entry(address.address, value);
    Ok(())
  }

  fn set_global_param(
    &mut self,
    key: StorageKeyWithSpace<'_>,
    value: &U256,
    _debug_record: Option<&mut ComputeEpochDebugRecord>,
  ) -> DbResult<()> {
    let StorageKey::StorageKey {
      address_bytes,
      storage_key,
    } = key.key
    else {
      return Err(state_error(ForkReadError::Unsupported(
        "global parameter key is not a storage key",
      )));
    };
    let address = try_account_address(address_bytes, key.space).map_err(state_error)?;
    self.changes.write_storage_entry(
      address,
      storage_key,
      (!value.is_zero()).then_some(StorageEntry::new(*value, None)),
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
    self.changes.clear_account(address);
    Ok(())
  }

  fn flush(&mut self, _debug_record: Option<&mut ComputeEpochDebugRecord>) -> DbResult<()> {
    Ok(())
  }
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

  #[test]
  fn local_changes_incremental_diff_and_clear_account_isolation() {
    use primitives::CheckInput;

    let native_addr = Address::from([0x80; 20]).with_native_space();
    let evm_addr = Address::from([0x22; 20]).with_evm_space();
    let slot = [0x07; 32];

    let empty = LocalChanges::default();
    let mut v1 = empty.clone();
    v1.clear_account(&evm_addr);
    // Clearing an eSpace account must not emit Native deposit/vote tombstones.
    assert!(v1.deposit_lists.is_empty());
    assert!(v1.vote_lists.is_empty());
    v1.clear_account(&native_addr);
    assert_eq!(v1.deposit_lists.get(&native_addr.address), Some(&None));
    assert_eq!(v1.vote_lists.get(&native_addr.address), Some(&None));

    let code = vec![0x60, 0x00];
    let code_hash = keccak(&code);
    v1.write_code_entry(
      native_addr,
      code_hash,
      Some(CodeEntry::new(Arc::new(code), native_addr.address)),
    );
    // Writing a slot then clearing it on an already-cleared account removes the entry cleanly.
    v1.write_storage_entry(
      native_addr,
      &slot,
      Some(StorageEntry::new(U256::from(7), Some(native_addr.address))),
    );
    let mut v2 = v1.clone();
    v2.write_storage_entry(native_addr, &slot, None);
    v2.write_code_entry(native_addr, code_hash, None);
    assert!(v2.storage.get(&native_addr).is_none());
    assert!(v2.codes.get(&native_addr).is_none());

    // Replay incremental diffs from empty -> v1 -> v2 and verify exact state reconstruction
    // against independent table equality (not by re-running diff_raw_entries).
    let mut replayed = LocalChanges::default();
    for (prev, next) in [(&empty, &v1), (&v1, &v2)] {
      let diff = LocalChanges::diff_raw_entries(prev, next);
      for (key, value) in diff.writes {
        let parsed = StorageKeyWithSpace::from_key_bytes::<CheckInput>(&key).unwrap();
        replayed.apply_raw_entry(parsed, value).unwrap();
      }
      for key in diff.removals {
        let parsed = StorageKeyWithSpace::from_key_bytes::<CheckInput>(&key).unwrap();
        assert!(replayed.remove_raw_entry(parsed));
      }
      *replayed.cleared_storage_mut() = next.cleared_storage().clone();
      *replayed.cleared_code_mut() = next.cleared_code().clone();
    }

    assert_eq!(replayed.accounts, v2.accounts);
    assert_eq!(replayed.codes, v2.codes);
    assert_eq!(replayed.storage, v2.storage);
    assert_eq!(replayed.deposit_lists, v2.deposit_lists);
    assert_eq!(replayed.vote_lists, v2.vote_lists);
    assert_eq!(replayed.cleared_storage, v2.cleared_storage);
    assert_eq!(replayed.cleared_code, v2.cleared_code);
  }
}
