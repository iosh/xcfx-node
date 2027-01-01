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

// Only eviction order combines the different kinds of cached data.
enum CacheKey {
  Balance(AddressWithSpace),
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
  balances: Vec<(AddressWithSpace, U256)>,
  state_values: Vec<(StateKey, Option<StateValue>)>,
  storage_points_initializations: Vec<(Address, bool)>,
  commitments: Vec<(u64, ExecutionCommitment)>,
}

impl ForkCacheSnapshot {
  /// Merges both layers into ordered maps without locking the live cache.
  pub fn into_data(self) -> ForkCacheData {
    let mut data = Arc::unwrap_or_clone(self.seeded);
    data.balances.extend(self.balances);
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
  balances: HashMap<AddressWithSpace, CacheEntry<U256>>,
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

  pub(crate) fn with_seeded(config: ForkCacheConfig, seeded: ForkCacheData) -> Self {
    Self {
      seeded: Arc::new(seeded),
      balances: HashMap::new(),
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
    if let Some(value) = self.seeded.balances.get(address) {
      return Some(*value);
    }
    if let Some(entry) = self.balances.get(address) {
      let (value, node) = (entry.value, entry.node);
      self.lru.touch(node);
      return Some(value);
    }
    // Reuse a cached full account record to avoid redundant balance RPCs and fix offline misses.
    match self.state_value(&StateKey::Account(*address))? {
      Some(value) => Some(value.account().balance),
      None => Some(U256::zero()),
    }
  }

  pub(crate) fn state_value(&mut self, key: &StateKey) -> Option<Option<StateValue>> {
    if let Some(value) = self.seeded.state_values.get(key) {
      return Some(value.clone());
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
      balances: entries(&self.balances),
      state_values: entries(&self.state_values),
      storage_points_initializations: entries(&self.storage_points_initializations),
      commitments: entries(&self.commitments),
    }
  }

  pub(super) fn insert_balance(&mut self, address: AddressWithSpace, value: U256) {
    if self.seeded.balances.contains_key(&address)
      || self
        .seeded
        .state_values
        .contains_key(&StateKey::Account(address))
    {
      return;
    }
    if let Some(entry) = self.balances.get(&address) {
      self.lru.touch(entry.node);
      return;
    }
    let bytes = 32;
    if !self.make_room(bytes) {
      return;
    }
    let node = self.lru.push_front(CacheKey::Balance(address));
    self
      .balances
      .insert(address, CacheEntry { value, bytes, node });
    self.bytes += bytes;
  }

  pub(super) fn insert_state_value(&mut self, key: StateKey, value: Option<StateValue>) {
    if self.seeded.state_values.contains_key(&key) {
      return;
    }
    if let Some(entry) = self.state_values.get(&key) {
      self.lru.touch(entry.node);
      return;
    }
    let bytes = value.as_ref().map_or(0, StateValue::data_bytes);
    if !self.make_room(bytes) {
      return;
    }
    let node = self.lru.push_front(CacheKey::StateValue(key));
    self
      .state_values
      .insert(key, CacheEntry { value, bytes, node });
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
    while self.lru.len() >= self.config.max_entries
      || self.bytes > self.config.max_data_bytes - bytes
    {
      let oldest = self
        .lru
        .pop_back()
        .expect("a full fork cache must contain an eviction entry");
      let removed_bytes = match oldest {
        CacheKey::Balance(address) => {
          self
            .balances
            .remove(&address)
            .expect("balance eviction must reference a cached balance")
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
    true
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use cfx_types::AddressSpaceUtil;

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
  fn seeded_and_cached_accounts_keep_their_balances_across_export() {
    let addr = Address::from([0x33; 20]).with_native_space();
    let mut account = Account::new_empty(&addr);
    account.balance = U256::from(777);

    let mut seeded = ForkCacheData::default();
    seeded.state_values.insert(
      StateKey::Account(addr),
      Some(StateValue::Account(Arc::new(account))),
    );

    let mut cache = ForkCache::with_seeded(ForkCacheConfig::new(1, 1024), seeded);
    assert_eq!(cache.balance(&addr), Some(U256::from(777)));
    // Inserting a balance already covered by a seeded account must not consume LRU capacity.
    cache.insert_balance(addr, U256::from(777));
    assert_eq!(cache.lru.len(), 0);

    let other = Address::from([0x44; 20]).with_evm_space();
    let mut other_account = Account::new_empty(&other);
    other_account.balance = U256::from(999);
    cache.insert_state_value(
      StateKey::Account(other),
      Some(StateValue::Account(Arc::new(other_account))),
    );
    assert_eq!(cache.balance(&other), Some(U256::from(999)));

    let captured = cache.snapshot();
    cache.insert_balance(Address::zero().with_evm_space(), U256::one());
    assert_eq!(cache.balance(&other), None);

    let mut restored = ForkCache::with_seeded(ForkCacheConfig::new(0, 0), captured.into_data());
    assert_eq!(restored.balance(&addr), Some(U256::from(777)));
    assert_eq!(restored.balance(&other), Some(U256::from(999)));
  }
}
