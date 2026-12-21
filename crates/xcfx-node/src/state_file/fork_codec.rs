//! Fixed Fork inputs, typed local changes, and cached remote reads.

use std::{
  collections::{BTreeMap, BTreeSet, HashSet},
  num::NonZeroU64,
  sync::Arc,
};

use cfx_types::{Address, AddressWithSpace, H256, Space, SpaceMap, U256};
use diem_types::block_info::PivotBlockDecision;
use primitives::{DepositInfo, DepositList, VoteStakeInfo, VoteStakeList, account::StoragePoints};
use serde::{Deserialize, Serialize};
use xcfx_execution::chain_spec::ChainIds;
use xcfx_fork::{
  base::{ForkAnchor, ForkBase, NetworkIdentity, SourceStatus},
  service::{ForkCacheData, ForkClient},
  state::{ForkStateVersion, LocalChanges, StateKey, StateValue},
};
use xcfx_state::{
  account::{Account, SponsorInfo, StoragePointsState},
  database::{CodeEntry, StorageEntry, StorageOwner},
};

use crate::{node::source_chain_ids, state::StateVersion};

use super::{
  StateDumpError, StateLoadError,
  mpt_codec::validate_snapshot_key,
  schema::{HexBytes, StoredAddress, StoredChainIdentity, StoredCommitment},
};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct StoredForkBase {
  source_identity: StoredChainIdentity,
  genesis_hash: H256,
  era_epoch_count: NonZeroU64,
  epoch_height: u64,
  pivot_hash: H256,
  pivot_block_number: u64,
  latest_confirmed: u64,
  latest_finalized: u64,
  latest_checkpoint: u64,
  timestamp: u64,
  author: Address,
  header_gas_limit: U256,
  base_price: Option<[U256; 2]>,
  pos_reference: H256,
  pos_view: u64,
  pos_pivot_height: u64,
  pos_pivot_hash: H256,
}

impl From<&ForkBase> for StoredForkBase {
  fn from(base: &ForkBase) -> Self {
    Self {
      source_identity: source_chain_ids(base.anchor.network).into(),
      genesis_hash: base.anchor.network.genesis_hash,
      era_epoch_count: base.anchor.era_epoch_count,
      epoch_height: base.anchor.epoch_height,
      pivot_hash: base.anchor.pivot_hash,
      pivot_block_number: base.anchor.pivot_block_number,
      latest_confirmed: base.status.latest_confirmed,
      latest_finalized: base.status.latest_finalized,
      latest_checkpoint: base.status.latest_checkpoint,
      timestamp: base.anchor.timestamp,
      author: base.anchor.author,
      header_gas_limit: base.anchor.header_gas_limit,
      base_price: base.anchor.base_price.map(|price| {
        [
          *price.in_space(Space::Native),
          *price.in_space(Space::Ethereum),
        ]
      }),
      pos_reference: base.anchor.pos_reference,
      pos_view: base.anchor.pos_view,
      pos_pivot_height: base.anchor.pivot_decision.height,
      pos_pivot_hash: base.anchor.pivot_decision.block_hash,
    }
  }
}

impl StoredForkBase {
  pub(super) fn restore(self) -> Result<ForkBase, StateLoadError> {
    if self.base_price.is_none() {
      return Err(StateLoadError::Integrity("invalid Fork origin"));
    }
    let source_ids: ChainIds = (&self.source_identity).into();
    let base = ForkBase {
      status: SourceStatus {
        latest_confirmed: self.latest_confirmed,
        latest_finalized: self.latest_finalized,
        latest_checkpoint: self.latest_checkpoint,
      },
      anchor: ForkAnchor {
        network: NetworkIdentity {
          chain_id: source_ids.chain_id,
          espace_chain_id: source_ids.espace_chain_id,
          network_id: source_ids.network_id,
          genesis_hash: self.genesis_hash,
        },
        era_epoch_count: self.era_epoch_count,
        epoch_height: self.epoch_height,
        pivot_hash: self.pivot_hash,
        pivot_block_number: self.pivot_block_number,
        timestamp: self.timestamp,
        author: self.author,
        header_gas_limit: self.header_gas_limit,
        base_price: self
          .base_price
          .map(|[core, espace]| SpaceMap::new(core, espace)),
        pos_reference: self.pos_reference,
        pos_view: self.pos_view,
        pivot_decision: PivotBlockDecision {
          height: self.pos_pivot_height,
          block_hash: self.pos_pivot_hash,
        },
      },
    };
    base
      .validate()
      .map_err(|_| StateLoadError::Integrity("invalid Fork origin"))?;
    Ok(base)
  }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct StoredForkCache {
  balances: Vec<(StoredAddress, U256)>,
  state_values: Vec<(StoredStateKey, Option<StoredStateValue>)>,
  storage_points_initializations: Vec<(Address, bool)>,
  commitments: Vec<(u64, StoredCommitment)>,
}

impl From<ForkCacheData> for StoredForkCache {
  fn from(cache: ForkCacheData) -> Self {
    Self {
      balances: cache
        .balances
        .into_iter()
        .map(|(address, balance)| (address.into(), balance))
        .collect(),
      state_values: cache
        .state_values
        .into_iter()
        .map(|(key, value)| (key.into(), value.as_ref().map(StoredStateValue::from)))
        .collect(),
      storage_points_initializations: cache.storage_points_initializations.into_iter().collect(),
      commitments: cache
        .commitments
        .into_iter()
        .map(|(height, commitment)| (height, (&commitment).into()))
        .collect(),
    }
  }
}

impl StoredForkCache {
  pub(super) fn restore(self, anchor: u64) -> Result<ForkCacheData, StateLoadError> {
    let balances = unique(
      self
        .balances
        .into_iter()
        .map(|(key, value)| (key.into(), value)),
    )?;
    let mut state_values = BTreeMap::new();
    for (key, value) in self.state_values {
      let key = StateKey::from(key);
      let value = value.map(StoredStateValue::restore).transpose()?;
      if value.as_ref().is_some_and(|value| !value.matches_key(key)) {
        return Err(StateLoadError::Integrity(
          "Fork cache key and value disagree",
        ));
      }
      if state_values.insert(key, value).is_some() {
        return Err(StateLoadError::Integrity("duplicate Fork state cache key"));
      }
    }
    let storage_points_initializations = unique(self.storage_points_initializations)?;
    let commitments = unique(
      self
        .commitments
        .into_iter()
        .map(|(height, value)| (height, value.into())),
    )?;
    if commitments.keys().any(|height| *height > anchor) {
      return Err(StateLoadError::Integrity(
        "Fork commitment is beyond its anchor",
      ));
    }
    Ok(ForkCacheData {
      balances,
      state_values,
      storage_points_initializations,
      commitments,
    })
  }
}

fn unique<K: Ord, V>(
  entries: impl IntoIterator<Item = (K, V)>,
) -> Result<BTreeMap<K, V>, StateLoadError> {
  let mut map = BTreeMap::new();
  for (key, value) in entries {
    if map.insert(key, value).is_some() {
      return Err(StateLoadError::Integrity("duplicate Fork cache key"));
    }
  }
  Ok(map)
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum StoredStateKey {
  Account { address: StoredAddress },
  Code { address: StoredAddress, hash: H256 },
  Storage { address: StoredAddress, slot: H256 },
  SponsorWhitelist { contract: Address, user: Address },
  DepositList { address: Address },
  VoteList { address: Address },
}

impl From<StateKey> for StoredStateKey {
  fn from(key: StateKey) -> Self {
    match key {
      StateKey::Account(address) => Self::Account {
        address: address.into(),
      },
      StateKey::Code { address, hash } => Self::Code {
        address: address.into(),
        hash,
      },
      StateKey::Storage { address, slot } => Self::Storage {
        address: address.into(),
        slot,
      },
      StateKey::SponsorWhitelist { contract, user } => Self::SponsorWhitelist { contract, user },
      StateKey::DepositList(address) => Self::DepositList { address },
      StateKey::VoteList(address) => Self::VoteList { address },
    }
  }
}

impl From<StoredStateKey> for StateKey {
  fn from(key: StoredStateKey) -> Self {
    match key {
      StoredStateKey::Account { address } => Self::Account(address.into()),
      StoredStateKey::Code { address, hash } => Self::Code {
        address: address.into(),
        hash,
      },
      StoredStateKey::Storage { address, slot } => Self::Storage {
        address: address.into(),
        slot,
      },
      StoredStateKey::SponsorWhitelist { contract, user } => {
        Self::SponsorWhitelist { contract, user }
      }
      StoredStateKey::DepositList { address } => Self::DepositList(address),
      StoredStateKey::VoteList { address } => Self::VoteList(address),
    }
  }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum StoredStateValue {
  Account(Box<StoredAccount>),
  Code {
    code: HexBytes,
    owner: Option<Address>,
  },
  Storage {
    value: U256,
    owner: StoredStorageOwner,
  },
  HiddenWhitelistEntry,
  DepositList {
    entries: Vec<DepositInfo>,
  },
  VoteList {
    entries: Vec<VoteStakeInfo>,
  },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum StoredStorageOwner {
  None,
  Address { address: Address },
  Unknown,
}

impl From<&StateValue> for StoredStateValue {
  fn from(value: &StateValue) -> Self {
    match value {
      StateValue::Account(account) => {
        Self::Account(Box::new(StoredAccount::from(account.as_ref())))
      }
      StateValue::Code(code) => Self::Code {
        code: HexBytes(code.code().as_ref().clone()),
        owner: code.owner(),
      },
      StateValue::Storage(entry) => Self::Storage {
        value: entry.value(),
        owner: match entry.owner() {
          StorageOwner::None => StoredStorageOwner::None,
          StorageOwner::Address(address) => StoredStorageOwner::Address { address },
          StorageOwner::Unknown => StoredStorageOwner::Unknown,
        },
      },
      StateValue::HiddenWhitelistEntry => Self::HiddenWhitelistEntry,
      StateValue::DepositList(list) => Self::DepositList {
        entries: list.0.clone(),
      },
      StateValue::VoteList(list) => Self::VoteList {
        entries: list.0.clone(),
      },
    }
  }
}

impl StoredStateValue {
  fn restore(self) -> Result<StateValue, StateLoadError> {
    Ok(match self {
      Self::Account(value) => StateValue::Account(Arc::new(value.restore()?)),
      Self::Code { code, owner } => {
        let code = Arc::new(code.0);
        StateValue::Code(match owner {
          Some(owner) => CodeEntry::new(code, owner),
          None => CodeEntry::with_unknown_owner(code),
        })
      }
      Self::Storage { value, owner } => {
        if value.is_zero() && !matches!(owner, StoredStorageOwner::None) {
          return Err(StateLoadError::Integrity("zero storage value has an owner"));
        }
        StateValue::Storage(match owner {
          StoredStorageOwner::None => StorageEntry::new(value, None),
          StoredStorageOwner::Address { address } => StorageEntry::new(value, Some(address)),
          StoredStorageOwner::Unknown => StorageEntry::with_unknown_owner(value),
        })
      }
      Self::HiddenWhitelistEntry => StateValue::HiddenWhitelistEntry,
      Self::DepositList { entries } => StateValue::DepositList(Arc::new(DepositList(entries))),
      Self::VoteList { entries } => StateValue::VoteList(Arc::new(VoteStakeList(entries))),
    })
  }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredAccount {
  address: StoredAddress,
  balance: U256,
  nonce: U256,
  code_hash: H256,
  staking_balance: U256,
  collateral_for_storage: U256,
  accumulated_interest_return: U256,
  admin: Address,
  sponsor: StoredSponsor,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredSponsor {
  sponsor_for_gas: Address,
  sponsor_for_collateral: Address,
  sponsor_gas_bound: U256,
  sponsor_balance_for_gas: U256,
  sponsor_balance_for_collateral: U256,
  storage_points: StoredStoragePoints,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum StoredStoragePoints {
  Uninitialized,
  Initialized { unused: U256, used: U256 },
  Unknown,
}

impl From<&Account> for StoredAccount {
  fn from(account: &Account) -> Self {
    let sponsor = &account.sponsor_info;
    Self {
      address: (*account.address()).into(),
      balance: account.balance,
      nonce: account.nonce,
      code_hash: account.code_hash,
      staking_balance: account.staking_balance,
      collateral_for_storage: account.collateral_for_storage,
      accumulated_interest_return: account.accumulated_interest_return,
      admin: account.admin,
      sponsor: StoredSponsor {
        sponsor_for_gas: sponsor.sponsor_for_gas,
        sponsor_for_collateral: sponsor.sponsor_for_collateral,
        sponsor_gas_bound: sponsor.sponsor_gas_bound,
        sponsor_balance_for_gas: sponsor.sponsor_balance_for_gas,
        sponsor_balance_for_collateral: sponsor.sponsor_balance_for_collateral,
        storage_points: match &sponsor.storage_points {
          StoragePointsState::Uninitialized => StoredStoragePoints::Uninitialized,
          StoragePointsState::Initialized(points) => StoredStoragePoints::Initialized {
            unused: points.unused,
            used: points.used,
          },
          StoragePointsState::Unknown => StoredStoragePoints::Unknown,
        },
      },
    }
  }
}

impl StoredAccount {
  fn restore(self) -> Result<Account, StateLoadError> {
    if self.nonce.bits() > 64 {
      return Err(StateLoadError::Integrity(
        "Fork account nonce exceeds its supported range",
      ));
    }
    if let StoredStoragePoints::Initialized { used, .. } = self.sponsor.storage_points
      && self.collateral_for_storage.checked_add(used).is_none()
    {
      return Err(StateLoadError::Integrity(
        "Fork account collateral overflows its public total",
      ));
    }
    let mut account = Account::new_empty(&self.address.into());
    account.balance = self.balance;
    account.nonce = self.nonce;
    account.code_hash = self.code_hash;
    account.staking_balance = self.staking_balance;
    account.collateral_for_storage = self.collateral_for_storage;
    account.accumulated_interest_return = self.accumulated_interest_return;
    account.admin = self.admin;
    account.sponsor_info = SponsorInfo {
      sponsor_for_gas: self.sponsor.sponsor_for_gas,
      sponsor_for_collateral: self.sponsor.sponsor_for_collateral,
      sponsor_gas_bound: self.sponsor.sponsor_gas_bound,
      sponsor_balance_for_gas: self.sponsor.sponsor_balance_for_gas,
      sponsor_balance_for_collateral: self.sponsor.sponsor_balance_for_collateral,
      storage_points: match self.sponsor.storage_points {
        StoredStoragePoints::Uninitialized => StoragePointsState::Uninitialized,
        StoredStoragePoints::Initialized { unused, used } => {
          StoragePointsState::Initialized(StoragePoints { unused, used })
        }
        StoredStoragePoints::Unknown => StoragePointsState::Unknown,
      },
    };
    Ok(account)
  }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
enum StoredLocalChange {
  Write {
    key: HexBytes,
    value: Option<StoredStateValue>,
  },
  Remove {
    key: HexBytes,
  },
}

impl StoredLocalChange {
  fn key(&self) -> &HexBytes {
    match self {
      Self::Write { key, .. } | Self::Remove { key } => key,
    }
  }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredClearedAddresses {
  add: Vec<StoredAddress>,
  remove: Vec<StoredAddress>,
}

impl StoredClearedAddresses {
  fn capture(
    previous: &imbl::HashSet<AddressWithSpace>,
    next: &imbl::HashSet<AddressWithSpace>,
  ) -> Self {
    if previous.ptr_eq(next) {
      return Self {
        add: Vec::new(),
        remove: Vec::new(),
      };
    }
    let sorted = |left: &imbl::HashSet<AddressWithSpace>,
                  right: &imbl::HashSet<AddressWithSpace>| {
      left
        .iter()
        .filter(|address| !right.contains(*address))
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(StoredAddress::from)
        .collect()
    };
    Self {
      add: sorted(next, previous),
      remove: sorted(previous, next),
    }
  }

  fn apply(self, addresses: &mut imbl::HashSet<AddressWithSpace>) -> Result<(), StateLoadError> {
    let mut seen = HashSet::new();
    for address in self.remove {
      let address = AddressWithSpace::from(address);
      if !seen.insert(address) || addresses.remove(&address).is_none() {
        return Err(StateLoadError::Integrity("invalid cleared address removal"));
      }
    }
    for address in self.add {
      let address = AddressWithSpace::from(address);
      if !seen.insert(address) || addresses.insert(address).is_some() {
        return Err(StateLoadError::Integrity("duplicate cleared address"));
      }
    }
    Ok(())
  }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct StoredForkEpoch {
  height: u64,
  entries: Vec<StoredLocalChange>,
  cleared_storage: StoredClearedAddresses,
  cleared_code: StoredClearedAddresses,
}

pub(super) fn capture<'a>(
  states: impl Iterator<Item = (u64, &'a StateVersion)>,
) -> Result<Vec<StoredForkEpoch>, StateDumpError> {
  let empty = LocalChanges::default();
  let mut previous = &empty;
  let mut entries = Vec::new();
  for (height, state) in states {
    let StateVersion::Fork(state) = state else {
      return Err(StateDumpError::Capture(
        "Fork state has an unexpected backend",
      ));
    };
    let next = state.changes();
    let diff = LocalChanges::diff_raw_entries(previous, next);
    let mut updates = Vec::with_capacity(diff.writes.len() + diff.removals.len());
    updates.extend(
      diff
        .writes
        .into_iter()
        .map(|(key, value)| StoredLocalChange::Write {
          key: HexBytes(key),
          value: value.as_ref().map(Into::into),
        }),
    );
    updates.extend(
      diff
        .removals
        .into_iter()
        .map(|key| StoredLocalChange::Remove { key: HexBytes(key) }),
    );
    updates.sort_unstable_by(|left, right| left.key().cmp(right.key()));
    entries.push(StoredForkEpoch {
      height,
      entries: updates,
      cleared_storage: StoredClearedAddresses::capture(
        previous.cleared_storage(),
        next.cleared_storage(),
      ),
      cleared_code: StoredClearedAddresses::capture(previous.cleared_code(), next.cleared_code()),
    });
    previous = next;
  }
  Ok(entries)
}

pub(super) fn restore(
  client: &ForkClient,
  entries: Vec<StoredForkEpoch>,
) -> Result<Vec<(u64, Arc<StateVersion>)>, StateLoadError> {
  let mut state = LocalChanges::default();
  let mut versions = Vec::with_capacity(entries.len());
  for epoch in entries {
    if versions
      .last()
      .is_some_and(|(height, _)| *height >= epoch.height)
    {
      return Err(StateLoadError::Integrity(
        "Fork states are not in ascending epoch order",
      ));
    }
    let mut seen = HashSet::with_capacity(epoch.entries.len());
    for change in epoch.entries {
      if !seen.insert(change.key().0.clone()) {
        return Err(StateLoadError::Integrity("duplicate Fork change key"));
      }
      match change {
        StoredLocalChange::Write { key, value } => {
          let value = value.map(StoredStateValue::restore).transpose()?;
          let parsed = validate_snapshot_key(&key.0)?;
          state
            .apply_raw_entry(parsed, value)
            .map_err(StateLoadError::Integrity)?;
        }
        StoredLocalChange::Remove { key } => {
          let parsed = validate_snapshot_key(&key.0)?;
          if !state.remove_raw_entry(parsed) {
            return Err(StateLoadError::Integrity("removal of a missing Fork key"));
          }
        }
      }
    }
    epoch.cleared_storage.apply(state.cleared_storage_mut())?;
    epoch.cleared_code.apply(state.cleared_code_mut())?;
    let version = ForkStateVersion::from_restored(client.clone(), state.clone());
    versions.push((
      epoch.height,
      Arc::new(StateVersion::Fork(Arc::new(version))),
    ));
  }
  Ok(versions)
}
