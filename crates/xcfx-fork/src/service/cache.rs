//! Remote read cache with O(1) LRU eviction and immutable offline seed layer.

use std::{
  collections::{BTreeMap, HashMap},
  sync::{Arc, Mutex},
};

use cfx_types::{Address, AddressWithSpace, H256, U256};
use primitives::BlockNumber;
use xcfx_state::account::Account;

use crate::{
  base::ExecutionCommitment,
  state::{StateKey, StateValue},
};

/// Retention limits for remote state, historical pivots, and execution commitments.
#[derive(Clone, Copy, Debug)]
pub struct ForkCacheConfig {
  /// Maximum retained entries; zero disables caching.
  pub max_entries: usize,
  /// Retained payload bytes, excluding keys, collection overhead and process RSS.
  pub max_data_bytes: usize,
}

impl ForkCacheConfig {
  /// Zero in either field disables caching without disabling remote reads.
  pub const fn new(max_entries: usize, max_data_bytes: usize) -> Self {
    Self {
      max_entries,
      max_data_bytes,
    }
  }
}

impl Default for ForkCacheConfig {
  fn default() -> Self {
    Self::new(8192, 32 * 1024 * 1024)
  }
}

/// Immutable pivot identity for an epoch inside the fixed remote prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct HistoricalPivot {
  pub(super) hash: H256,
  pub(super) block_number: BlockNumber,
}

struct CacheEntry<T> {
  value: T,
  bytes: usize,
  node: usize,
}

// A zero balance alone says nothing about an account's nonce or code.
#[derive(Clone)]
enum CachedAccount {
  BalanceOnly(U256),
  Absent,
  Present(Arc<Account>),
}

// Only eviction order combines the different kinds of cached data.
enum CacheKey {
  Account(AddressWithSpace),
  StateValue(StateKey),
  StoragePointsInitialization(Address),
  Commitment(u64),
  HistoricalPivot(u64),
}

struct LruNode {
  key: CacheKey,
  prev: Option<usize>,
  next: Option<usize>,
}

/// Arena-backed intrusive doubly linked list ordered from MRU (`head`) to LRU (`tail`).
struct LruList {
  nodes: Vec<Option<LruNode>>,
  free: Vec<usize>,
  head: Option<usize>,
  tail: Option<usize>,
  len: usize,
}

impl LruList {
  fn new() -> Self {
    Self {
      nodes: Vec::new(),
      free: Vec::new(),
      head: None,
      tail: None,
      len: 0,
    }
  }

  fn len(&self) -> usize {
    self.len
  }

  fn push_front(&mut self, key: CacheKey) -> usize {
    let old_head = self.head;
    let node = LruNode {
      key,
      prev: None,
      next: old_head,
    };
    let id = match self.free.pop() {
      Some(index) => {
        debug_assert!(self.nodes[index].is_none());
        self.nodes[index] = Some(node);
        index
      }
      None => {
        let index = self.nodes.len();
        self.nodes.push(Some(node));
        index
      }
    };
    match old_head {
      Some(head_id) => {
        self.node_mut(head_id).prev = Some(id);
      }
      None => {
        self.tail = Some(id);
      }
    }
    self.head = Some(id);
    self.len += 1;
    id
  }

  fn touch(&mut self, id: usize) {
    if self.head == Some(id) {
      return;
    }
    let old_head = self.head.expect("touching a non-head node requires a head");
    let (prev, next) = {
      let node = self.node_mut(id);
      let prev = node
        .prev
        .expect("a non-head LRU node must have a predecessor");
      let next = node.next;
      node.prev = None;
      node.next = Some(old_head);
      (prev, next)
    };
    self.node_mut(prev).next = next;
    match next {
      Some(next_id) => {
        self.node_mut(next_id).prev = Some(prev);
      }
      None => {
        debug_assert_eq!(self.tail, Some(id));
        self.tail = Some(prev);
      }
    }
    self.node_mut(old_head).prev = Some(id);
    self.head = Some(id);
  }

  fn pop_back(&mut self) -> Option<CacheKey> {
    let tail_id = self.tail?;
    let node = self.nodes[tail_id]
      .take()
      .expect("LRU tail must reference an occupied slot");
    debug_assert!(node.next.is_none());
    self.tail = node.prev;
    match node.prev {
      Some(prev_id) => {
        self.node_mut(prev_id).next = None;
      }
      None => {
        debug_assert_eq!(self.head, Some(tail_id));
        self.head = None;
      }
    }
    self.free.push(tail_id);
    self.len -= 1;
    Some(node.key)
  }

  fn node_mut(&mut self, id: usize) -> &mut LruNode {
    self.nodes[id]
      .as_mut()
      .expect("LRU link must reference an occupied slot")
  }
}

/// Persisted cache entries exported from or preloaded into one immutable Fork origin.
#[derive(Clone, Debug, Default)]
pub struct ForkCacheData {
  /// Balance-only reads. An account record, including a known absence, takes precedence.
  pub balances: BTreeMap<AddressWithSpace, U256>,
  pub state_values: BTreeMap<StateKey, Option<StateValue>>,
  pub storage_points_initializations: BTreeMap<Address, bool>,
  pub commitments: BTreeMap<u64, ExecutionCommitment>,
}

/// Persistable entries captured together from a single fork origin.
///
/// Only the dynamic entries need copying under the cache lock. The preloaded
/// entries are immutable and may be much larger than the dynamic cache limit.
pub struct ForkCacheSnapshot {
  seeded: Arc<ForkCacheData>,
  accounts: Vec<(AddressWithSpace, CachedAccount)>,
  state_values: Vec<(StateKey, Option<StateValue>)>,
  storage_points_initializations: Vec<(Address, bool)>,
  commitments: Vec<(u64, ExecutionCommitment)>,
}

impl ForkCacheSnapshot {
  /// Merges both layers into ordered maps without locking the live cache.
  pub fn into_data(self) -> ForkCacheData {
    let mut data = Arc::unwrap_or_clone(self.seeded);
    for (address, account) in self.accounts {
      let record = match account {
        CachedAccount::BalanceOnly(balance) => {
          data.balances.insert(address, balance);
          continue;
        }
        CachedAccount::Absent => None,
        CachedAccount::Present(account) => Some(StateValue::Account(account)),
      };
      // The live seed remains a fallback if the dynamic account is evicted.
      data.balances.remove(&address);
      data.state_values.insert(StateKey::Account(address), record);
    }
    data.state_values.extend(self.state_values);
    data
      .storage_points_initializations
      .extend(self.storage_points_initializations);
    data.commitments.extend(self.commitments);
    data
  }
}

/// Shared handle to the in-memory fork cache for lock-short client fast-path reads.
pub(crate) type SharedForkCache = Arc<Mutex<ForkCache>>;

pub(crate) struct ForkCache {
  seeded: Arc<ForkCacheData>,
  accounts: HashMap<AddressWithSpace, CacheEntry<CachedAccount>>,
  state_values: HashMap<StateKey, CacheEntry<Option<StateValue>>>,
  storage_points_initializations: HashMap<Address, CacheEntry<bool>>,
  commitments: HashMap<u64, CacheEntry<ExecutionCommitment>>,
  historical_pivots: HashMap<u64, CacheEntry<HistoricalPivot>>,
  lru: LruList,
  bytes: usize,
  config: ForkCacheConfig,
}

impl ForkCache {
  #[cfg(any(test, feature = "test-support"))]
  pub(crate) fn new(config: ForkCacheConfig) -> Self {
    Self::with_seeded(config, ForkCacheData::default())
  }

  pub(crate) fn with_seeded(config: ForkCacheConfig, mut seeded: ForkCacheData) -> Self {
    seeded.balances.retain(|address, _| {
      !seeded
        .state_values
        .contains_key(&StateKey::Account(*address))
    });
    Self {
      seeded: Arc::new(seeded),
      accounts: HashMap::new(),
      state_values: HashMap::new(),
      storage_points_initializations: HashMap::new(),
      commitments: HashMap::new(),
      historical_pivots: HashMap::new(),
      lru: LruList::new(),
      bytes: 0,
      config,
    }
  }

  pub(crate) fn balance(&mut self, address: &AddressWithSpace) -> Option<U256> {
    if let Some(entry) = self.accounts.get(address) {
      self.lru.touch(entry.node);
      return Some(match &entry.value {
        CachedAccount::BalanceOnly(balance) => *balance,
        CachedAccount::Absent => U256::zero(),
        CachedAccount::Present(account) => account.balance,
      });
    }
    if let Some(balance) = self.seeded.balances.get(address) {
      return Some(*balance);
    }
    let record = self.seeded.state_values.get(&StateKey::Account(*address))?;
    Some(
      record
        .as_ref()
        .map_or(U256::zero(), |value| value.account().balance),
    )
  }

  pub(crate) fn state_value(&mut self, key: &StateKey) -> Option<Option<StateValue>> {
    if let Some(value) = self.seeded.state_values.get(key) {
      return Some(value.clone());
    }
    if let StateKey::Account(address) = key {
      let entry = self.accounts.get(address)?;
      let record = match &entry.value {
        CachedAccount::BalanceOnly(_) => return None,
        CachedAccount::Absent => None,
        CachedAccount::Present(account) => Some(StateValue::Account(Arc::clone(account))),
      };
      self.lru.touch(entry.node);
      return Some(record);
    }
    let entry = self.state_values.get(key)?;
    let (value, node) = (entry.value.clone(), entry.node);
    self.lru.touch(node);
    Some(value)
  }

  /// Resolves the CIP-107 initialization flag from cached flags or cached account records.
  ///
  /// Returns `Ok(flag)` when resolved locally, or `Err(maybe_account)` with any cached
  /// account record that still requires a remote probe.
  pub(crate) fn resolve_storage_points_initialized(
    &mut self,
    address: &Address,
  ) -> Result<bool, Option<Arc<Account>>> {
    if let Some(value) = self.storage_points_initialized(address) {
      return Ok(value);
    }
    match self.state_value(&StateKey::Account(AddressWithSpace {
      address: *address,
      space: cfx_types::Space::Native,
    })) {
      Some(Some(StateValue::Account(account))) => {
        if let Some(value) = account.sponsor_info.storage_points.initialization() {
          Ok(value)
        } else {
          Err(Some(account))
        }
      }
      Some(None) => Ok(false),
      None => Err(None),
      Some(Some(_)) => unreachable!("an account cache key must contain account data"),
    }
  }

  pub(super) fn storage_points_initialized(&mut self, address: &Address) -> Option<bool> {
    if let Some(value) = self.seeded.storage_points_initializations.get(address) {
      return Some(*value);
    }
    let entry = self.storage_points_initializations.get(address)?;
    let (value, node) = (entry.value, entry.node);
    self.lru.touch(node);
    Some(value)
  }

  pub(crate) fn commitment(&mut self, epoch: u64) -> Option<ExecutionCommitment> {
    if let Some(value) = self.seeded.commitments.get(&epoch) {
      return Some(value.clone());
    }
    let entry = self.commitments.get(&epoch)?;
    let (value, node) = (entry.value.clone(), entry.node);
    self.lru.touch(node);
    Some(value)
  }

  pub(super) fn historical_pivot(&mut self, epoch: u64) -> Option<HistoricalPivot> {
    let entry = self.historical_pivots.get(&epoch)?;
    let (value, node) = (entry.value, entry.node);
    self.lru.touch(node);
    Some(value)
  }

  pub(super) fn snapshot(&self) -> ForkCacheSnapshot {
    fn entries<K: Copy, V: Clone>(map: &HashMap<K, CacheEntry<V>>) -> Vec<(K, V)> {
      map
        .iter()
        .map(|(key, entry)| (*key, entry.value.clone()))
        .collect()
    }

    ForkCacheSnapshot {
      seeded: Arc::clone(&self.seeded),
      accounts: entries(&self.accounts),
      state_values: entries(&self.state_values),
      storage_points_initializations: entries(&self.storage_points_initializations),
      commitments: entries(&self.commitments),
    }
  }

  pub(super) fn insert_balance(&mut self, address: AddressWithSpace, value: U256) {
    if !self.seeded.balances.contains_key(&address) {
      self.insert_account(
        address,
        CachedAccount::BalanceOnly(value),
        size_of::<U256>(),
      );
    }
  }

  pub(super) fn insert_state_value(&mut self, key: StateKey, value: Option<StateValue>) {
    let bytes = value.as_ref().map_or(0, StateValue::data_bytes);
    if let StateKey::Account(address) = key {
      let account = match value {
        None => CachedAccount::Absent,
        Some(StateValue::Account(account)) => CachedAccount::Present(account),
        Some(_) => unreachable!("an account key must contain account data"),
      };
      self.insert_account(address, account, bytes);
      return;
    }
    if self.seeded.state_values.contains_key(&key) {
      return;
    }
    if let Some(entry) = self.state_values.get(&key) {
      self.lru.touch(entry.node);
      return;
    }
    if !self.make_room(bytes) {
      return;
    }
    let node = self.lru.push_front(CacheKey::StateValue(key));
    self
      .state_values
      .insert(key, CacheEntry { value, bytes, node });
    self.bytes += bytes;
  }

  fn insert_account(&mut self, address: AddressWithSpace, value: CachedAccount, bytes: usize) {
    let key = StateKey::Account(address);
    if self.seeded.state_values.contains_key(&key) {
      return;
    }
    if let Some(entry) = self.accounts.get_mut(&address) {
      self.lru.touch(entry.node);
      // A late balance response must not displace a more informative account read.
      if matches!(value, CachedAccount::BalanceOnly(_))
        || !matches!(entry.value, CachedAccount::BalanceOnly(_))
        || bytes > self.config.max_data_bytes
      {
        return;
      }
      // Reuse the most recent slot. Only the other entries compete for the remaining bytes.
      self.bytes -= entry.bytes;
      entry.value = value;
      entry.bytes = bytes;
      self.trim(self.config.max_entries, self.config.max_data_bytes - bytes);
    } else {
      if !self.make_room(bytes) {
        return;
      }
      let node = self.lru.push_front(CacheKey::Account(address));
      self
        .accounts
        .insert(address, CacheEntry { value, bytes, node });
    }
    self.bytes += bytes;
  }

  pub(super) fn insert_storage_points_initialized(&mut self, address: Address, value: bool) {
    if self
      .seeded
      .storage_points_initializations
      .contains_key(&address)
    {
      return;
    }
    if let Some(entry) = self.storage_points_initializations.get(&address) {
      self.lru.touch(entry.node);
      return;
    }
    let bytes = 1;
    if !self.make_room(bytes) {
      return;
    }
    let node = self
      .lru
      .push_front(CacheKey::StoragePointsInitialization(address));
    self
      .storage_points_initializations
      .insert(address, CacheEntry { value, bytes, node });
    self.bytes += bytes;
  }

  pub(super) fn insert_commitment(&mut self, epoch: u64, value: ExecutionCommitment) {
    if self.seeded.commitments.contains_key(&epoch) {
      return;
    }
    if let Some(entry) = self.commitments.get(&epoch) {
      self.lru.touch(entry.node);
      return;
    }
    let bytes = 96;
    if !self.make_room(bytes) {
      return;
    }
    let node = self.lru.push_front(CacheKey::Commitment(epoch));
    self
      .commitments
      .insert(epoch, CacheEntry { value, bytes, node });
    self.bytes += bytes;
  }

  pub(super) fn insert_historical_pivot(&mut self, epoch: u64, value: HistoricalPivot) {
    if let Some(entry) = self.historical_pivots.get(&epoch) {
      self.lru.touch(entry.node);
      return;
    }
    let bytes = 40;
    if !self.make_room(bytes) {
      return;
    }
    let node = self.lru.push_front(CacheKey::HistoricalPivot(epoch));
    self
      .historical_pivots
      .insert(epoch, CacheEntry { value, bytes, node });
    self.bytes += bytes;
  }

  fn make_room(&mut self, bytes: usize) -> bool {
    if self.config.max_entries == 0
      || self.config.max_data_bytes == 0
      || bytes > self.config.max_data_bytes
    {
      return false;
    }
    self.trim(
      self.config.max_entries - 1,
      self.config.max_data_bytes - bytes,
    );
    true
  }

  fn trim(&mut self, max_entries: usize, max_bytes: usize) {
    while self.lru.len() > max_entries || self.bytes > max_bytes {
      let oldest = self
        .lru
        .pop_back()
        .expect("a full fork cache must contain an eviction entry");
      let removed_bytes = match oldest {
        CacheKey::Account(address) => {
          self
            .accounts
            .remove(&address)
            .expect("account eviction must reference a cached account")
            .bytes
        }
        CacheKey::StateValue(key) => {
          self
            .state_values
            .remove(&key)
            .expect("state eviction must reference a cached state entry")
            .bytes
        }
        CacheKey::StoragePointsInitialization(address) => {
          self
            .storage_points_initializations
            .remove(&address)
            .expect("initialization eviction must reference a cached flag")
            .bytes
        }
        CacheKey::Commitment(epoch) => {
          self
            .commitments
            .remove(&epoch)
            .expect("commitment eviction must reference a cached commitment")
            .bytes
        }
        CacheKey::HistoricalPivot(epoch) => {
          self
            .historical_pivots
            .remove(&epoch)
            .expect("historical pivot eviction must reference a cached pivot")
            .bytes
        }
      };
      self.bytes -= removed_bytes;
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use cfx_types::AddressSpaceUtil;

  fn account(address: AddressWithSpace, balance: u64) -> StateValue {
    let mut account = Account::new_empty(&address);
    account.balance = balance.into();
    StateValue::Account(Arc::new(account))
  }

  #[test]
  fn hits_refresh_lru_order_across_cached_kinds() {
    let mut cache = ForkCache::new(ForkCacheConfig::new(2, 33));
    let first = Address::from([0x80; 20]);
    let second = Address::from([0x81; 20]);
    let payer = Address::from([0x10; 20]).with_native_space();

    cache.insert_storage_points_initialized(first, false);
    cache.insert_balance(payer, U256::one());
    // Reading `first` promotes it to MRU so `payer` becomes the LRU entry.
    assert_eq!(cache.storage_points_initialized(&first), Some(false));

    cache.insert_storage_points_initialized(second, true);
    assert_eq!(cache.balance(&payer), None);
    assert_eq!(cache.storage_points_initialized(&first), Some(false));
    assert_eq!(cache.storage_points_initialized(&second), Some(true));

    // `second` was read last, so `first` is now the LRU entry.
    cache.insert_balance(payer, U256::from(2));
    assert_eq!(cache.storage_points_initialized(&first), None);
    assert_eq!(cache.storage_points_initialized(&second), Some(true));
    assert_eq!(cache.balance(&payer), Some(U256::from(2)));
    assert_eq!(cache.lru.nodes.len(), 2);
  }

  #[test]
  fn account_records_take_precedence_in_either_order() {
    let mut cache = ForkCache::new(ForkCacheConfig::new(2, 1024));
    let address = Address::from([0x11; 20]);
    let native = address.with_native_space();
    let espace = address.with_evm_space();
    let key = StateKey::Account(espace);
    let record = Some(account(espace, 7));

    cache.insert_balance(espace, 7.into());
    assert_eq!(cache.state_value(&key), None);
    cache.insert_state_value(key, record.clone());
    assert_eq!(cache.balance(&espace), Some(7.into()));

    cache.insert_state_value(StateKey::Account(native), None);
    cache.insert_balance(native, U256::zero());
    assert_eq!(cache.state_value(&key), Some(record));
    assert_eq!(cache.state_value(&StateKey::Account(native)), Some(None));
  }

  #[test]
  fn account_replacement_respects_byte_limit() {
    let address = Address::from([0x22; 20]).with_evm_space();
    let other = Address::from([0x11; 20]).with_native_space();
    let account_bytes = size_of::<Account>();
    for (limit, other_balance) in [(account_bytes - 1, Some(17.into())), (account_bytes, None)] {
      let mut cache = ForkCache::new(ForkCacheConfig::new(2, limit));
      cache.insert_balance(address, 42.into());
      cache.insert_balance(other, 17.into());
      cache.insert_state_value(StateKey::Account(address), Some(account(address, 42)));
      assert_eq!(cache.balance(&address), Some(42.into()));
      assert_eq!(cache.balance(&other), other_balance);
    }
  }

  #[test]
  fn snapshot_retains_evicted_account() {
    let native = Address::from([0x11; 20]).with_native_space();
    let espace = Address::from([0x44; 20]).with_evm_space();
    let mut seed = ForkCacheData::default();
    seed.balances.insert(native, U256::one());
    seed.balances.insert(espace, 999.into());
    seed
      .state_values
      .insert(StateKey::Account(native), Some(account(native, 777)));

    let mut cache = ForkCache::with_seeded(ForkCacheConfig::new(1, 1024), seed);
    assert_eq!(cache.balance(&native), Some(777.into()));
    let key = StateKey::Account(espace);
    cache.insert_state_value(key, Some(account(espace, 999)));
    let snapshot = cache.snapshot();

    cache.insert_balance(Address::zero().with_evm_space(), U256::one());
    assert_eq!(cache.state_value(&key), None);
    assert_eq!(cache.balance(&espace), Some(999.into()));

    let data = snapshot.into_data();
    assert!(data.balances.is_empty());
    let mut restored = ForkCache::with_seeded(ForkCacheConfig::new(0, 0), data);
    assert_eq!(restored.balance(&native), Some(777.into()));
    assert_eq!(restored.balance(&espace), Some(999.into()));
  }
}
