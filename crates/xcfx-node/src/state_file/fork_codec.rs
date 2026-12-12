//! Fixed Fork inputs, typed local changes, and successful remote reads.

use std::{
  collections::{BTreeMap, BTreeSet, HashSet},
  num::NonZeroU64,
  sync::Arc,
};

use cfx_types::{Address, AddressWithSpace, H256, Space, SpaceMap, U256};
use diem_types::block_info::PivotBlockDecision;
use primitives::{
  CheckInput, DepositInfo, DepositList, StorageKey, StorageKeyWithSpace, VoteStakeInfo,
  VoteStakeList, account::StoragePoints,
};
use serde::{Deserialize, Serialize};
use xcfx_state::{
  account::{Account, SponsorInfo, StoragePointsState},
  database::{CodeEntry, StorageEntry, StorageOwner},
};

use crate::{
  fork::{ForkBase, ForkClient, ForkReadCacheSnapshot, NetworkIdentity, StateKey, StateValue},
  state::{
    fork_state::{ForkStateVersion, LocalChanges},
    state_version::StateVersion,
  },
};

use super::{
  StateDumpError, StateLoadError,
  mpt_codec::validate_snapshot_key,
  schema::{AddressFile, ChainIdentity, CommitmentFile, HexBytes},
};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ForkBaseFile {
  source_identity: ChainIdentity,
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

impl From<&ForkBase> for ForkBaseFile {
  fn from(base: &ForkBase) -> Self {
    Self {
      source_identity: base.network.chain_ids.into(),
      genesis_hash: base.network.genesis_hash,
      era_epoch_count: base.era_epoch_count,
      epoch_height: base.epoch_height,
      pivot_hash: base.pivot_hash,
      pivot_block_number: base.pivot_block_number,
      latest_confirmed: base.latest_confirmed,
      latest_finalized: base.latest_finalized,
      latest_checkpoint: base.latest_checkpoint,
      timestamp: base.timestamp,
      author: base.author,
      header_gas_limit: base.header_gas_limit,
      base_price: base.base_price.map(|price| {
        [
          *price.in_space(Space::Native),
          *price.in_space(Space::Ethereum),
        ]
      }),
      pos_reference: base.pos_reference,
      pos_view: base.pos_view,
      pos_pivot_height: base.pivot_decision.height,
      pos_pivot_hash: base.pivot_decision.block_hash,
    }
  }
}

impl ForkBaseFile {
  pub(super) fn restore(self) -> Result<ForkBase, StateLoadError> {
    if self.epoch_height == u64::MAX
      || self.pivot_block_number.checked_add(2).is_none()
      || self.pivot_block_number < self.epoch_height
      || !self
        .latest_checkpoint
        .is_multiple_of(self.era_epoch_count.get())
      || self.latest_confirmed < self.latest_finalized
      || self.header_gas_limit.is_zero()
      || self.base_price.is_none()
    {
      return Err(StateLoadError::Integrity("invalid Fork origin"));
    }
    Ok(ForkBase {
      network: NetworkIdentity {
        chain_ids: (&self.source_identity).into(),
        genesis_hash: self.genesis_hash,
      },
      era_epoch_count: self.era_epoch_count,
      epoch_height: self.epoch_height,
      pivot_hash: self.pivot_hash,
      pivot_block_number: self.pivot_block_number,
      latest_confirmed: self.latest_confirmed,
      latest_finalized: self.latest_finalized,
      latest_checkpoint: self.latest_checkpoint,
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
    })
  }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ForkCacheFile {
  balances: Vec<(AddressFile, U256)>,
  state_values: Vec<(StateKeyFile, Option<StateValueFile>)>,
  storage_points_initializations: Vec<(Address, bool)>,
  commitments: Vec<(u64, CommitmentFile)>,
}

impl From<ForkReadCacheSnapshot> for ForkCacheFile {
  fn from(cache: ForkReadCacheSnapshot) -> Self {
    Self {
      balances: cache
        .balances
        .into_iter()
        .map(|(address, balance)| (address.into(), balance))
        .collect(),
      state_values: cache
        .state_values
        .into_iter()
        .map(|(key, value)| (key.into(), value.as_ref().map(StateValueFile::from)))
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

impl ForkCacheFile {
  pub(super) fn restore(self, anchor: u64) -> Result<ForkReadCacheSnapshot, StateLoadError> {
    let balances = unique(
      self
        .balances
        .into_iter()
        .map(|(key, value)| (key.into(), value)),
    )?;
    let mut state_values = BTreeMap::new();
    for (key, value) in self.state_values {
      let key = StateKey::from(key);
      let value = value.map(StateValueFile::restore).transpose()?;
      if value.as_ref().is_some_and(|value| !matches_key(value, key)) {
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
    Ok(ForkReadCacheSnapshot {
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
enum StateKeyFile {
  Account { address: AddressFile },
  Code { address: AddressFile, hash: H256 },
  Storage { address: AddressFile, slot: H256 },
  SponsorWhitelist { contract: Address, user: Address },
  DepositList { address: Address },
  VoteList { address: Address },
}

impl From<StateKey> for StateKeyFile {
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

impl From<StateKeyFile> for StateKey {
  fn from(key: StateKeyFile) -> Self {
    match key {
      StateKeyFile::Account { address } => Self::Account(address.into()),
      StateKeyFile::Code { address, hash } => Self::Code {
        address: address.into(),
        hash,
      },
      StateKeyFile::Storage { address, slot } => Self::Storage {
        address: address.into(),
        slot,
      },
      StateKeyFile::SponsorWhitelist { contract, user } => {
        Self::SponsorWhitelist { contract, user }
      }
      StateKeyFile::DepositList { address } => Self::DepositList(address),
      StateKeyFile::VoteList { address } => Self::VoteList(address),
    }
  }
}

fn matches_key(value: &StateValue, key: StateKey) -> bool {
  match (value, key) {
    (StateValue::Account(account), StateKey::Account(address)) => *account.address() == address,
    (StateValue::Code(code), StateKey::Code { hash, .. }) => {
      keccak_hash::keccak(code.code().as_slice()) == hash
    }
    (StateValue::Storage(_), StateKey::Storage { .. } | StateKey::SponsorWhitelist { .. })
    | (StateValue::HiddenWhitelistEntry, StateKey::SponsorWhitelist { .. })
    | (StateValue::DepositList(_), StateKey::DepositList(_))
    | (StateValue::VoteList(_), StateKey::VoteList(_)) => true,
    _ => false,
  }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum StateValueFile {
  Account(Box<AccountFile>),
  Code {
    code: HexBytes,
    owner: Option<Address>,
  },
  Storage {
    value: U256,
    owner: OwnerFile,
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
enum OwnerFile {
  None,
  Address { address: Address },
  Unknown,
}

impl From<&StateValue> for StateValueFile {
  fn from(value: &StateValue) -> Self {
    match value {
      StateValue::Account(account) => Self::Account(Box::new(AccountFile::from(account.as_ref()))),
      StateValue::Code(code) => Self::Code {
        code: HexBytes(code.code().as_ref().clone()),
        owner: code.owner(),
      },
      StateValue::Storage(entry) => Self::Storage {
        value: entry.value(),
        owner: match entry.owner() {
          StorageOwner::None => OwnerFile::None,
          StorageOwner::Address(address) => OwnerFile::Address { address },
          StorageOwner::Unknown => OwnerFile::Unknown,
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

impl StateValueFile {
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
        if value.is_zero() && !matches!(owner, OwnerFile::None) {
          return Err(StateLoadError::Integrity("zero storage value has an owner"));
        }
        StateValue::Storage(match owner {
          OwnerFile::None => StorageEntry::new(value, None),
          OwnerFile::Address { address } => StorageEntry::new(value, Some(address)),
          OwnerFile::Unknown => StorageEntry::with_unknown_owner(value),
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
struct AccountFile {
  address: AddressFile,
  balance: U256,
  nonce: U256,
  code_hash: H256,
  staking_balance: U256,
  collateral_for_storage: U256,
  accumulated_interest_return: U256,
  admin: Address,
  sponsor: SponsorFile,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SponsorFile {
  sponsor_for_gas: Address,
  sponsor_for_collateral: Address,
  sponsor_gas_bound: U256,
  sponsor_balance_for_gas: U256,
  sponsor_balance_for_collateral: U256,
  storage_points: StoragePointsFile,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
enum StoragePointsFile {
  Uninitialized,
  Initialized { unused: U256, used: U256 },
  Unknown,
}

impl From<&Account> for AccountFile {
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
      sponsor: SponsorFile {
        sponsor_for_gas: sponsor.sponsor_for_gas,
        sponsor_for_collateral: sponsor.sponsor_for_collateral,
        sponsor_gas_bound: sponsor.sponsor_gas_bound,
        sponsor_balance_for_gas: sponsor.sponsor_balance_for_gas,
        sponsor_balance_for_collateral: sponsor.sponsor_balance_for_collateral,
        storage_points: match &sponsor.storage_points {
          StoragePointsState::Uninitialized => StoragePointsFile::Uninitialized,
          StoragePointsState::Initialized(points) => StoragePointsFile::Initialized {
            unused: points.unused,
            used: points.used,
          },
          StoragePointsState::Unknown => StoragePointsFile::Unknown,
        },
      },
    }
  }
}

impl AccountFile {
  fn restore(self) -> Result<Account, StateLoadError> {
    if self.nonce.bits() > 64 {
      return Err(StateLoadError::Integrity(
        "Fork account nonce exceeds its supported range",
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
        StoragePointsFile::Uninitialized => StoragePointsState::Uninitialized,
        StoragePointsFile::Initialized { unused, used } => {
          StoragePointsState::Initialized(StoragePoints { unused, used })
        }
        StoragePointsFile::Unknown => StoragePointsState::Unknown,
      },
    };
    Ok(account)
  }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
enum LocalChange {
  Write {
    key: HexBytes,
    value: Option<StateValueFile>,
  },
  Remove {
    key: HexBytes,
  },
}

impl LocalChange {
  fn key(&self) -> &HexBytes {
    match self {
      Self::Write { key, .. } | Self::Remove { key } => key,
    }
  }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ClearedAddresses {
  add: Vec<AddressFile>,
  remove: Vec<AddressFile>,
}

impl ClearedAddresses {
  fn capture(
    previous: &imbl::HashSet<AddressWithSpace>,
    next: &imbl::HashSet<AddressWithSpace>,
  ) -> Self {
    let sorted = |left: &imbl::HashSet<AddressWithSpace>,
                  right: &imbl::HashSet<AddressWithSpace>| {
      left
        .iter()
        .filter(|address| !right.contains(*address))
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(AddressFile::from)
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
pub(super) struct ForkEpochChanges {
  height: u64,
  entries: Vec<LocalChange>,
  cleared_storage: ClearedAddresses,
  cleared_code: ClearedAddresses,
}

pub(super) fn capture<'a>(
  states: impl Iterator<Item = (u64, &'a StateVersion)>,
) -> Result<Vec<ForkEpochChanges>, StateDumpError> {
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
    let mut updates = next
      .entries
      .iter()
      .filter_map(|(key, value)| {
        (previous.entries.get(key) != Some(value)).then(|| LocalChange::Write {
          key: HexBytes(key.clone()),
          value: value.as_ref().map(Into::into),
        })
      })
      .collect::<Vec<_>>();
    updates.extend(
      previous
        .entries
        .keys()
        .filter(|key| !next.entries.contains_key(*key))
        .map(|key| LocalChange::Remove {
          key: HexBytes(key.clone()),
        }),
    );
    updates.sort_unstable_by(|left, right| left.key().cmp(right.key()));
    entries.push(ForkEpochChanges {
      height,
      entries: updates,
      cleared_storage: ClearedAddresses::capture(&previous.cleared_storage, &next.cleared_storage),
      cleared_code: ClearedAddresses::capture(&previous.cleared_code, &next.cleared_code),
    });
    previous = next;
  }
  Ok(entries)
}

pub(super) fn restore(
  client: &ForkClient,
  entries: Vec<ForkEpochChanges>,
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
    let mut seen = HashSet::new();
    for change in epoch.entries {
      if !seen.insert(change.key().0.clone()) {
        return Err(StateLoadError::Integrity("duplicate Fork change key"));
      }
      match change {
        LocalChange::Write { key, value } => {
          let value = value.map(StateValueFile::restore).transpose()?;
          validate_local_value(&key.0, value.as_ref())?;
          state.entries.insert(key.0, value);
        }
        LocalChange::Remove { key } => {
          if state.entries.remove(&key.0).is_none() {
            return Err(StateLoadError::Integrity("removal of a missing Fork key"));
          }
        }
      }
    }
    epoch.cleared_storage.apply(&mut state.cleared_storage)?;
    epoch.cleared_code.apply(&mut state.cleared_code)?;
    let version = ForkStateVersion::from_restored(client.clone(), state.clone());
    versions.push((
      epoch.height,
      Arc::new(StateVersion::Fork(Arc::new(version))),
    ));
  }
  Ok(versions)
}

fn validate_local_value(key: &[u8], value: Option<&StateValue>) -> Result<(), StateLoadError> {
  validate_snapshot_key(key)?;
  let error = StateLoadError::Integrity("Fork local key and value disagree");
  let key = StorageKeyWithSpace::from_key_bytes::<CheckInput>(key)
    .map_err(|_| StateLoadError::Integrity("invalid Fork key"))?;
  match key.key {
    // The local state also stores internal-contract keys with non-slot length.
    StorageKey::StorageKey { .. }
      if value.is_none_or(|value| matches!(value, StateValue::Storage(_))) =>
    {
      Ok(())
    }
    StorageKey::CodeKey {
      code_hash_bytes, ..
    } if code_hash_bytes.len() != 32 => Err(error),
    _ => {
      let key =
        StateKey::try_from(key).map_err(|_| StateLoadError::Integrity("invalid Fork state key"))?;
      if value.is_some_and(|value| !matches_key(value, key)) {
        Err(error)
      } else {
        Ok(())
      }
    }
  }
}
