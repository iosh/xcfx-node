//! Remote read cache with O(1) LRU eviction.

use std::collections::{BTreeMap, HashMap};

use cfx_types::{Address, AddressWithSpace, U256};

use crate::execution::ExecutionCommitment;

use super::{StateValue, rpc::StateKey};

/// Retention limits for remote state and execution commitments.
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

/// Successful reads at one immutable Fork origin.
#[derive(Clone, Default)]
pub(crate) struct ForkReadCacheSnapshot {
  pub(crate) balances: BTreeMap<AddressWithSpace, U256>,
  pub(crate) state_values: BTreeMap<StateKey, Option<StateValue>>,
  pub(crate) storage_points_initializations: BTreeMap<Address, bool>,
  pub(crate) commitments: BTreeMap<u64, ExecutionCommitment>,
}

pub(super) struct ForkCache {
  seed: ForkReadCacheSnapshot,
  balances: HashMap<AddressWithSpace, CacheEntry<U256>>,
  state_values: HashMap<StateKey, CacheEntry<Option<StateValue>>>,
  storage_points_initializations: HashMap<Address, CacheEntry<bool>>,
  commitments: HashMap<u64, CacheEntry<ExecutionCommitment>>,
  lru: LruList,
  bytes: usize,
  config: ForkCacheConfig,
}

impl ForkCache {
  #[cfg(test)]
  pub(super) fn new(config: ForkCacheConfig) -> Self {
    Self::with_seed(config, ForkReadCacheSnapshot::default())
  }

  pub(super) fn with_seed(config: ForkCacheConfig, seed: ForkReadCacheSnapshot) -> Self {
    Self {
      seed,
      balances: HashMap::new(),
      state_values: HashMap::new(),
      storage_points_initializations: HashMap::new(),
      commitments: HashMap::new(),
      lru: LruList::new(),
      bytes: 0,
      config,
    }
  }

  pub(super) fn balance(&mut self, address: &AddressWithSpace) -> Option<U256> {
    if let Some(value) = self.seed.balances.get(address) {
      return Some(*value);
    }
    let entry = self.balances.get(address)?;
    let (value, node) = (entry.value, entry.node);
    self.lru.touch(node);
    Some(value)
  }

  pub(super) fn state_value(&mut self, key: &StateKey) -> Option<Option<StateValue>> {
    if let Some(value) = self.seed.state_values.get(key) {
      return Some(value.clone());
    }
    let entry = self.state_values.get(key)?;
    let (value, node) = (entry.value.clone(), entry.node);
    self.lru.touch(node);
    Some(value)
  }

  pub(super) fn storage_points_initialized(&mut self, address: &Address) -> Option<bool> {
    if let Some(value) = self.seed.storage_points_initializations.get(address) {
      return Some(*value);
    }
    let entry = self.storage_points_initializations.get(address)?;
    let (value, node) = (entry.value, entry.node);
    self.lru.touch(node);
    Some(value)
  }

  pub(super) fn commitment(&mut self, epoch: u64) -> Option<ExecutionCommitment> {
    if let Some(value) = self.seed.commitments.get(&epoch) {
      return Some(value.clone());
    }
    let entry = self.commitments.get(&epoch)?;
    let (value, node) = (entry.value.clone(), entry.node);
    self.lru.touch(node);
    Some(value)
  }

  pub(super) fn snapshot(&self) -> ForkReadCacheSnapshot {
    let mut snapshot = self.seed.clone();
    snapshot
      .balances
      .extend(self.balances.iter().map(|(key, entry)| (*key, entry.value)));
    snapshot.state_values.extend(
      self
        .state_values
        .iter()
        .map(|(key, entry)| (*key, entry.value.clone())),
    );
    snapshot.storage_points_initializations.extend(
      self
        .storage_points_initializations
        .iter()
        .map(|(key, entry)| (*key, entry.value)),
    );
    snapshot.commitments.extend(
      self
        .commitments
        .iter()
        .map(|(key, entry)| (*key, entry.value.clone())),
    );
    snapshot
  }

  pub(super) fn insert_balance(&mut self, address: AddressWithSpace, value: U256) {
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
}
