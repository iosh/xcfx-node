//! Layered in-memory Conflux MPT state versions and candidates.

use std::{collections::HashSet, sync::Arc};

use cfx_internal_common::{StateRootAuxInfo, StateRootWithAuxInfo};
use cfx_statedb::StateStorage;
use cfx_storage_types::{MptKeyValue, Result as StorageResult};
use cfx_types::AddressWithSpace;
use primitives::{
  DeltaMptKeyPadding, EpochId, MERKLE_NULL_NODE, MptValue, NULL_EPOCH, SkipInputCheck, StateRoot,
  StorageKey, StorageKeyWithSpace, StorageRoot,
};
use xcfx_state::database::MptDatabase;

use super::mpt_layers::{CurrentDeltaCandidate, DeltaMptVersion, SnapshotMptVersion};

type RemovedDeltaEntry = (Vec<u8>, MptValue<Box<[u8]>>);

/// Filters physical Delta MPT keys back to a logical prefix when needed.
///
/// Delta MPT physical keys prepend 12 bytes of padded address hash, and eSpace
/// keys insert `0x81` after the 32-byte padded address. For `AddressPrefixKey`,
/// a physical prefix match can therefore cover both Native and eSpace entries,
/// requiring a post-decode logical prefix check.
struct LogicalPrefixFilter {
  logical_prefix: Vec<u8>,
  check_logical_prefix: bool,
}

impl LogicalPrefixFilter {
  fn new(prefix: StorageKeyWithSpace<'_>) -> Self {
    Self {
      logical_prefix: prefix.to_key_bytes(),
      check_logical_prefix: matches!(prefix.key, StorageKey::AddressPrefixKey(_)),
    }
  }

  fn logical_prefix(&self) -> &[u8] {
    &self.logical_prefix
  }

  fn decode_matching_delta_key(&self, physical_key: &[u8]) -> Option<Vec<u8>> {
    let logical_key = StorageKeyWithSpace::from_delta_mpt_key(physical_key).to_key_bytes();
    if self.check_logical_prefix && !logical_key.starts_with(&self.logical_prefix) {
      return None;
    }
    Some(logical_key)
  }
}

/// An intermediate Delta MPT with the epoch and padding used by its physical keys.
#[derive(Clone)]
pub(crate) struct IntermediateDeltaLayer {
  epoch_id: EpochId,
  key_padding: DeltaMptKeyPadding,
  mpt: Arc<DeltaMptVersion>,
}

impl IntermediateDeltaLayer {
  pub(crate) fn new(
    epoch_id: EpochId,
    key_padding: DeltaMptKeyPadding,
    mpt: Arc<DeltaMptVersion>,
  ) -> Self {
    Self {
      epoch_id,
      key_padding,
      mpt,
    }
  }

  pub(crate) fn epoch_id(&self) -> EpochId {
    self.epoch_id
  }

  pub(crate) fn key_padding(&self) -> &DeltaMptKeyPadding {
    &self.key_padding
  }

  pub(crate) fn version(&self) -> &Arc<DeltaMptVersion> {
    &self.mpt
  }

  fn same_layer(&self, other: &Self) -> bool {
    self.epoch_id == other.epoch_id
      && self.key_padding == other.key_padding
      && Arc::ptr_eq(&self.mpt, &other.mpt)
  }
}

/// One immutable Conflux state composed from its three physical MPT layers.
pub(crate) struct MptStateVersion {
  snapshot_epoch_id: EpochId,
  snapshot: Arc<SnapshotMptVersion>,
  intermediate: Option<IntermediateDeltaLayer>,
  current_key_padding: DeltaMptKeyPadding,
  current: Arc<DeltaMptVersion>,
}

impl MptStateVersion {
  pub(crate) fn new(
    snapshot_epoch_id: EpochId,
    snapshot: Arc<SnapshotMptVersion>,
    intermediate: Option<IntermediateDeltaLayer>,
    current: Arc<DeltaMptVersion>,
  ) -> Self {
    let intermediate_root = intermediate
      .as_ref()
      .map_or(MERKLE_NULL_NODE, |layer| layer.mpt.merkle_root());

    let current_key_padding =
      StorageKeyWithSpace::delta_mpt_padding(&snapshot.merkle_root(), &intermediate_root);

    Self {
      snapshot_epoch_id,
      snapshot,
      intermediate,
      current_key_padding,
      current,
    }
  }

  pub(crate) fn genesis_parent() -> Self {
    Self::new(
      NULL_EPOCH,
      Arc::new(SnapshotMptVersion::empty()),
      None,
      Arc::new(DeltaMptVersion::empty()),
    )
  }

  pub(crate) fn snapshot_epoch_id(&self) -> EpochId {
    self.snapshot_epoch_id
  }

  pub(crate) fn snapshot(&self) -> &Arc<SnapshotMptVersion> {
    &self.snapshot
  }

  pub(crate) fn intermediate(&self) -> Option<&IntermediateDeltaLayer> {
    self.intermediate.as_ref()
  }

  pub(crate) fn current(&self) -> &Arc<DeltaMptVersion> {
    &self.current
  }

  pub(crate) fn current_key_padding(&self) -> &DeltaMptKeyPadding {
    &self.current_key_padding
  }

  /// Returns whether two versions share the exact same snapshot and intermediate layers.
  pub(crate) fn shares_base_with(&self, other: &Self) -> bool {
    self.snapshot_epoch_id == other.snapshot_epoch_id
      && Arc::ptr_eq(&self.snapshot, &other.snapshot)
      && match (&self.intermediate, &other.intermediate) {
        (None, None) => true,
        (Some(left), Some(right)) => left.same_layer(right),
        _ => false,
      }
  }

  /// Opens an owned, isolated database for reads or temporary execution.
  ///
  /// To retain a resulting version, keep a `MptStateCandidate` and borrow it through
  /// `MptDatabase::new` instead. Opening does not read state or modify this version.
  pub(crate) fn open_database(self: &Arc<Self>) -> MptDatabase<MptStateCandidate> {
    MptDatabase::new(MptStateCandidate::new(Arc::clone(self)))
  }

  /// Rotates the three Conflux state layers at a snapshot boundary.
  ///
  /// The intermediate delta is merged incrementally into the snapshot MPT via
  /// structural sharing rather than copying or rehashing untouched subtrees.
  pub(crate) fn rotate_snapshot(&self, parent_epoch_id: EpochId) -> Self {
    let (snapshot_epoch_id, snapshot) = match &self.intermediate {
      None => (self.snapshot_epoch_id, Arc::clone(&self.snapshot)),
      Some(intermediate) => {
        let updates = intermediate.mpt.iter_shared().map(|(delta_key, value)| {
          let snapshot_key = StorageKeyWithSpace::from_delta_mpt_key(&delta_key).to_key_bytes();
          let update = match value {
            MptValue::None => {
              unreachable!("stored Delta MPT entries always contain a value or tombstone")
            }
            MptValue::TombStone => None,
            MptValue::Some(value) => Some(value),
          };
          (snapshot_key, update)
        });
        (
          intermediate.epoch_id,
          Arc::new(self.snapshot.apply_changes(updates)),
        )
      }
    };

    let intermediate = IntermediateDeltaLayer::new(
      parent_epoch_id,
      self.current_key_padding.clone(),
      Arc::clone(&self.current),
    );

    Self::new(
      snapshot_epoch_id,
      snapshot,
      Some(intermediate),
      Arc::new(DeltaMptVersion::empty()),
    )
  }

  #[cfg(test)]
  fn get(&self, key: StorageKeyWithSpace<'_>) -> Option<&[u8]> {
    let current_key = key.to_delta_mpt_key_bytes(&self.current_key_padding);

    match self.current.get(&current_key) {
      MptValue::Some(value) => return Some(value),
      MptValue::TombStone => return None,
      MptValue::None => {}
    }

    self.get_below_current(&key)
  }

  /// Returns the logical value together with its layered state proof.
  #[cfg(test)]
  fn get_with_proof(&self, key: StorageKeyWithSpace<'_>) -> (Option<&[u8]>, proof::StateProof) {
    let mut proof = proof::StateProof::default();

    let current_key = key.to_delta_mpt_key_bytes(&self.current_key_padding);
    if self.current.merkle_root() != MERKLE_NULL_NODE {
      proof.current_delta_proof = Some(self.current.proof(&current_key));
    }

    match self.current.get(&current_key) {
      MptValue::Some(value) => return (Some(value), proof),
      MptValue::TombStone => return (None, proof),
      MptValue::None => {}
    }

    if let Some(intermediate) = &self.intermediate {
      let intermediate_key = key.to_delta_mpt_key_bytes(&intermediate.key_padding);

      if intermediate.mpt.merkle_root() != MERKLE_NULL_NODE {
        proof.intermediate_delta_proof = Some(intermediate.mpt.proof(&intermediate_key));
      }

      match intermediate.mpt.get(&intermediate_key) {
        MptValue::Some(value) => return (Some(value), proof),
        MptValue::TombStone => return (None, proof),
        MptValue::None => {}
      }
    }

    let snapshot_key = key.to_key_bytes();
    proof.snapshot_proof = Some(self.snapshot.proof(&snapshot_key));

    (self.snapshot.get(&snapshot_key), proof)
  }

  fn get_below_current(&self, key: &StorageKeyWithSpace<'_>) -> Option<&[u8]> {
    if let Some(intermediate) = &self.intermediate {
      let intermediate_key = key.to_delta_mpt_key_bytes(&intermediate.key_padding);

      match intermediate.mpt.get(&intermediate_key) {
        MptValue::Some(value) => return Some(value),
        MptValue::TombStone => return None,
        MptValue::None => {}
      }
    }

    self.snapshot.get(&key.to_key_bytes())
  }

  fn visit_visible_below_current_prefix<'a>(
    &'a self,
    access_key_prefix: StorageKeyWithSpace<'_>,
    filter: &LogicalPrefixFilter,
    shadowed: &mut HashSet<Vec<u8>>,
    visitor: &mut impl FnMut(Vec<u8>, &'a [u8]),
  ) {
    if let Some(intermediate) = &self.intermediate {
      let intermediate_prefix = access_key_prefix.to_delta_mpt_key_bytes(&intermediate.key_padding);

      intermediate
        .mpt
        .visit_prefix(&intermediate_prefix, |physical_key, value| {
          visit_visible_delta_entry(physical_key, value, filter, shadowed, visitor);
        });
    }

    self
      .snapshot
      .visit_prefix(filter.logical_prefix(), |key, value| {
        if !shadowed.contains(key) {
          visitor(key.to_vec(), value);
        }
      });
  }

  pub(crate) fn root_with_aux_info(&self) -> StateRootWithAuxInfo {
    let intermediate_root = self
      .intermediate
      .as_ref()
      .map_or(MERKLE_NULL_NODE, |layer| layer.mpt.merkle_root());

    let state_root = StateRoot {
      snapshot_root: self.snapshot.merkle_root(),
      intermediate_delta_root: intermediate_root,
      delta_root: self.current.merkle_root(),
    };
    let state_root_hash = state_root.compute_state_root_hash();

    StateRootWithAuxInfo {
      state_root,
      aux_info: StateRootAuxInfo {
        snapshot_epoch_id: self.snapshot_epoch_id,
        intermediate_epoch_id: self
          .intermediate
          .as_ref()
          .map_or(NULL_EPOCH, |layer| layer.epoch_id),
        maybe_intermediate_mpt_key_padding: self
          .intermediate
          .as_ref()
          .map(|layer| layer.key_padding.clone()),
        delta_mpt_key_padding: self.current_key_padding.clone(),
        state_root_hash,
      },
    }
  }

  /// Preserves each physical layer, including tombstones that shadow older storage.
  pub(crate) fn storage_root(&self, address: AddressWithSpace) -> StorageRoot {
    let key = StorageKey::new_storage_root_key(&address.address).with_space(address.space);
    let current_key = key.to_delta_mpt_key_bytes(&self.current_key_padding);

    let intermediate = self.intermediate.as_ref().map_or(MptValue::None, |layer| {
      let key = key.to_delta_mpt_key_bytes(&layer.key_padding);
      layer.mpt.node_merkle(&key)
    });

    StorageRoot {
      delta: self.current.node_merkle(&current_key),
      intermediate,
      snapshot: self.snapshot.node_merkle(&key.to_key_bytes()),
    }
  }
}

fn visit_visible_delta_entry<'a>(
  physical_key: &[u8],
  value: MptValue<&'a [u8]>,
  filter: &LogicalPrefixFilter,
  shadowed: &mut HashSet<Vec<u8>>,
  visitor: &mut impl FnMut(Vec<u8>, &'a [u8]),
) {
  let Some(logical_key) = filter.decode_matching_delta_key(physical_key) else {
    return;
  };

  if shadowed.contains(&logical_key) {
    return;
  }

  match value {
    MptValue::None => unreachable!("visited Delta MPT entries are never missing"),
    MptValue::TombStone => {
      shadowed.insert(logical_key);
    }
    MptValue::Some(value) => {
      shadowed.insert(logical_key.clone());
      visitor(logical_key, value);
    }
  }
}

/// Unpublished logical state changes based on one immutable parent version.
pub(crate) struct MptStateCandidate {
  parent: Arc<MptStateVersion>,
  current: CurrentDeltaCandidate,
}

impl MptStateCandidate {
  pub(crate) fn new(parent: Arc<MptStateVersion>) -> Self {
    let current = CurrentDeltaCandidate::new(Arc::clone(&parent.current));

    Self { parent, current }
  }

  pub(crate) fn into_version(self) -> MptStateVersion {
    let Self { parent, current } = self;

    MptStateVersion::new(
      parent.snapshot_epoch_id,
      Arc::clone(&parent.snapshot),
      parent.intermediate.clone(),
      Arc::new(current.into_version()),
    )
  }

  fn get(&self, key: StorageKeyWithSpace<'_>) -> Option<&[u8]> {
    let current_key = key.to_delta_mpt_key_bytes(&self.parent.current_key_padding);

    match self.current.get(&current_key) {
      MptValue::Some(value) => return Some(value),
      MptValue::TombStone => return None,
      MptValue::None => {}
    }

    self.parent.get_below_current(&key)
  }

  fn visit_visible_prefix<'a>(
    &'a self,
    access_key_prefix: StorageKeyWithSpace<'_>,
    mut visitor: impl FnMut(Vec<u8>, &'a [u8]),
  ) {
    let filter = LogicalPrefixFilter::new(access_key_prefix);
    let mut shadowed = HashSet::new();
    let current_prefix = access_key_prefix.to_delta_mpt_key_bytes(&self.parent.current_key_padding);

    self
      .current
      .visit_effective_prefix(&current_prefix, |physical_key, value| {
        visit_visible_delta_entry(physical_key, value, &filter, &mut shadowed, &mut visitor);
      });

    self.parent.visit_visible_below_current_prefix(
      access_key_prefix,
      &filter,
      &mut shadowed,
      &mut visitor,
    );
  }

  fn set(&mut self, key: StorageKeyWithSpace<'_>, value: Box<[u8]>) {
    let current_key = key.to_delta_mpt_key_bytes(&self.parent.current_key_padding);

    self.current.set_value(current_key, value);
  }

  fn delete(&mut self, key: StorageKeyWithSpace<'_>) {
    let current_key = key.to_delta_mpt_key_bytes(&self.parent.current_key_padding);

    self.current.set_tombstone(current_key);
  }

  /// Physically removes only the current-delta entry without hiding lower layers.
  fn remove_current_entry(&mut self, key: StorageKeyWithSpace<'_>) -> MptValue<Box<[u8]>> {
    let current_key = key.to_delta_mpt_key_bytes(&self.parent.current_key_padding);

    self.current.remove_entry(current_key)
  }

  fn remove_current_prefix(
    &mut self,
    access_key_prefix: StorageKeyWithSpace<'_>,
    filter: &LogicalPrefixFilter,
  ) -> Vec<RemovedDeltaEntry> {
    let current_prefix = access_key_prefix.to_delta_mpt_key_bytes(&self.parent.current_key_padding);

    let mut entries_to_remove = Vec::new();

    self
      .current
      .visit_effective_prefix(&current_prefix, |physical_key, _| {
        if let Some(logical_key) = filter.decode_matching_delta_key(physical_key) {
          entries_to_remove.push((physical_key.to_vec(), logical_key));
        }
      });

    let mut removed_entries = Vec::with_capacity(entries_to_remove.len());

    for (physical_key, logical_key) in entries_to_remove {
      let value = match self.current.remove_entry(physical_key) {
        MptValue::None => {
          unreachable!("collected current Delta MPT entry disappeared before removal")
        }
        value => value,
      };

      removed_entries.push((logical_key, value));
    }

    removed_entries
  }

  /// Deletes every visible value while preserving Conflux's physical layer mutations.
  fn delete_prefix(
    &mut self,
    access_key_prefix: StorageKeyWithSpace<'_>,
  ) -> Vec<(Vec<u8>, Box<[u8]>)> {
    let filter = LogicalPrefixFilter::new(access_key_prefix);
    let removed_current = self.remove_current_prefix(access_key_prefix, &filter);
    let mut covered_keys = HashSet::with_capacity(removed_current.len());
    let mut deleted_entries = Vec::with_capacity(removed_current.len());

    for (key, value) in removed_current {
      match value {
        MptValue::None => {
          unreachable!("removed current Delta MPT entries always existed before removal")
        }

        MptValue::TombStone => {
          covered_keys.insert(key);
        }

        MptValue::Some(value) => {
          covered_keys.insert(key.clone());
          deleted_entries.push((key, value));
        }
      }
    }

    let mut lower_keys_to_hide = HashSet::new();

    // Production writes current tombstones for intermediate values and every
    // snapshot entry, including snapshots already hidden by an intermediate tombstone.
    if let Some(intermediate) = &self.parent.intermediate {
      let intermediate_prefix = access_key_prefix.to_delta_mpt_key_bytes(&intermediate.key_padding);

      intermediate
        .mpt
        .visit_prefix(&intermediate_prefix, |physical_key, value| {
          let Some(logical_key) = filter.decode_matching_delta_key(physical_key) else {
            return;
          };

          match value {
            MptValue::None => {
              unreachable!("visited intermediate Delta MPT entries are never missing")
            }
            MptValue::TombStone => {
              covered_keys.insert(logical_key);
            }
            MptValue::Some(value) => {
              let was_uncovered = covered_keys.insert(logical_key.clone());
              lower_keys_to_hide.insert(logical_key.clone());

              if was_uncovered {
                deleted_entries.push((logical_key, Box::<[u8]>::from(value)));
              }
            }
          }
        });
    }

    self
      .parent
      .snapshot
      .visit_prefix(filter.logical_prefix(), |key, value| {
        let was_uncovered = !covered_keys.contains(key);
        let logical_key = key.to_vec();

        lower_keys_to_hide.insert(logical_key.clone());

        if was_uncovered {
          deleted_entries.push((logical_key, Box::<[u8]>::from(value)));
        }
      });

    for logical_key in lower_keys_to_hide {
      let key = StorageKeyWithSpace::from_key_bytes::<SkipInputCheck>(&logical_key);

      self.delete(key);
    }

    deleted_entries
  }
}

impl StateStorage for MptStateCandidate {
  fn get(&self, key: StorageKeyWithSpace<'_>) -> StorageResult<Option<Box<[u8]>>> {
    Ok(MptStateCandidate::get(self, key).map(Box::<[u8]>::from))
  }

  fn set(&mut self, key: StorageKeyWithSpace<'_>, value: Box<[u8]>) -> StorageResult<()> {
    MptStateCandidate::set(self, key, value);
    Ok(())
  }

  fn delete(&mut self, key: StorageKeyWithSpace<'_>) -> StorageResult<()> {
    MptStateCandidate::delete(self, key);
    Ok(())
  }

  fn delete_test_only(&mut self, key: StorageKeyWithSpace<'_>) -> StorageResult<Option<Box<[u8]>>> {
    let value = match self.remove_current_entry(key) {
      MptValue::None => None,
      MptValue::TombStone => Some(Box::<[u8]>::default()),
      MptValue::Some(value) => Some(value),
    };

    Ok(value)
  }

  fn delete_all(
    &mut self,
    prefix: StorageKeyWithSpace<'_>,
  ) -> StorageResult<Option<Vec<MptKeyValue>>> {
    let deleted = self.delete_prefix(prefix);

    Ok(if deleted.is_empty() {
      None
    } else {
      Some(deleted)
    })
  }

  fn read_all(
    &mut self,
    prefix: StorageKeyWithSpace<'_>,
  ) -> StorageResult<Option<Vec<MptKeyValue>>> {
    let mut entries = Vec::new();

    self.visit_visible_prefix(prefix, |key, value| {
      entries.push((key, Box::<[u8]>::from(value)));
    });

    Ok(if entries.is_empty() {
      None
    } else {
      Some(entries)
    })
  }

  fn read_all_with_callback(
    &mut self,
    prefix: StorageKeyWithSpace<'_>,
    callback: &mut dyn FnMut(MptKeyValue),
    only_account_key: bool,
  ) -> StorageResult<()> {
    self.visit_visible_prefix(prefix, |key, value| {
      if only_account_key
        && !matches!(
          StorageKeyWithSpace::from_key_bytes::<SkipInputCheck>(&key).key,
          StorageKey::AccountKey(_)
        )
      {
        return;
      }

      callback((key, Box::<[u8]>::from(value)));
    });

    Ok(())
  }
}

#[cfg(test)]
mod proof {
  use cfx_internal_common::StateRootWithAuxInfo;
  use cfx_mpt::TrieProof;
  use primitives::{MERKLE_NULL_NODE, StorageKeyWithSpace};

  /// A proof of one logical key's value across the three Conflux state MPTs.
  #[derive(Debug, Default)]
  pub(super) struct StateProof {
    pub(super) current_delta_proof: Option<TrieProof>,
    pub(super) intermediate_delta_proof: Option<TrieProof>,
    pub(super) snapshot_proof: Option<TrieProof>,
  }

  impl StateProof {
    pub(super) fn is_valid_kv(
      &self,
      key: StorageKeyWithSpace<'_>,
      value: Option<&[u8]>,
      root_with_aux_info: &StateRootWithAuxInfo,
    ) -> bool {
      let root = &root_with_aux_info.state_root;
      let current_padding =
        StorageKeyWithSpace::delta_mpt_padding(&root.snapshot_root, &root.intermediate_delta_root);

      let current_key = key.to_delta_mpt_key_bytes(&current_padding);

      // A Delta MPT tombstone encodes a logical deletion.
      // Physical absence is verified separately before continuing below.
      let expected_delta_value = Some(value.unwrap_or_default());

      match &self.current_delta_proof {
        Some(proof) if proof.is_valid_kv(&current_key, expected_delta_value, &root.delta_root) => {
          return true;
        }
        Some(proof) if proof.is_valid_kv(&current_key, None, &root.delta_root) => {}
        Some(_) => return false,
        None if root.delta_root == MERKLE_NULL_NODE => {}
        None => return false,
      }

      match (
        &self.intermediate_delta_proof,
        root_with_aux_info
          .aux_info
          .maybe_intermediate_mpt_key_padding
          .as_ref(),
      ) {
        (Some(proof), Some(padding)) => {
          let intermediate_key = key.to_delta_mpt_key_bytes(padding);

          if proof.is_valid_kv(
            &intermediate_key,
            expected_delta_value,
            &root.intermediate_delta_root,
          ) {
            return true;
          }

          if !proof.is_valid_kv(&intermediate_key, None, &root.intermediate_delta_root) {
            return false;
          }
        }
        (Some(_), None) => return false,
        (None, _) if root.intermediate_delta_root == MERKLE_NULL_NODE => {}
        (None, _) => return false,
      }

      match &self.snapshot_proof {
        Some(proof) => proof.is_valid_kv(&key.to_key_bytes(), value, &root.snapshot_root),
        None => false,
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeMap;

  use hex_literal::hex;
  use primitives::{MerkleHash, StorageKey};

  use super::*;
  use crate::state::mpt_layers::DeltaMptEntries;

  fn account_key(address: &[u8; 20]) -> StorageKeyWithSpace<'_> {
    StorageKey::AccountKey(address).with_native_space()
  }

  fn delta_key(address: &[u8; 20], padding: &DeltaMptKeyPadding) -> Vec<u8> {
    account_key(address).to_delta_mpt_key_bytes(padding)
  }

  fn value(byte: u8) -> Box<[u8]> {
    vec![byte].into_boxed_slice()
  }

  #[test]
  fn candidate_derivation_preserves_layered_state_and_parent_identity() {
    let missing = [0x66; 20];
    let snapshot_only = [0x11; 20];
    let intermediate_value = [0x22; 20];
    let intermediate_deleted = [0x33; 20];
    let current_value = [0x44; 20];
    let current_deleted = [0x55; 20];

    let mut snapshot_entries = BTreeMap::new();
    for (address, byte) in [
      (&snapshot_only, 0x10),
      (&intermediate_value, 0x20),
      (&intermediate_deleted, 0x30),
      (&current_value, 0x40),
      (&current_deleted, 0x50),
    ] {
      snapshot_entries.insert(account_key(address).to_key_bytes(), value(byte));
    }
    let snapshot = Arc::new(SnapshotMptVersion::new(snapshot_entries));
    let snapshot_root = snapshot.merkle_root();

    // Snapshot rotation preserves the padding with which this MPT was built.
    let mut intermediate_padding = DeltaMptKeyPadding::default();
    intermediate_padding.copy_from_slice(&hex!(
      "cea634304116f4c3d75b56d555ab2cec9c499548f3ec6d2c697983d58c6204fa"
    ));
    let mut intermediate_entries = DeltaMptEntries::default();
    intermediate_entries.insert_value(
      delta_key(&intermediate_value, &intermediate_padding),
      value(0x21),
    );
    intermediate_entries.insert_tombstone(delta_key(&intermediate_deleted, &intermediate_padding));
    let intermediate = Arc::new(DeltaMptVersion::new(intermediate_entries));
    let intermediate_root = intermediate.merkle_root();

    let current_padding =
      StorageKeyWithSpace::delta_mpt_padding(&snapshot_root, &intermediate_root);
    assert_eq!(
      &current_padding[..],
      &hex!("24fc3c2d0e58226464a42e682f250aca39850de032e2f6559552f130e141eece"),
    );
    let mut current_entries = DeltaMptEntries::default();
    current_entries.insert_value(delta_key(&current_value, &current_padding), value(0x41));
    current_entries.insert_tombstone(delta_key(&current_deleted, &current_padding));
    let current = Arc::new(DeltaMptVersion::new(current_entries));
    let current_root = current.merkle_root();

    let snapshot_epoch_id = EpochId::from([0x51; 32]);
    let intermediate_epoch_id = EpochId::from([0x52; 32]);
    let parent = Arc::new(MptStateVersion::new(
      snapshot_epoch_id,
      snapshot,
      Some(IntermediateDeltaLayer::new(
        intermediate_epoch_id,
        intermediate_padding.clone(),
        intermediate,
      )),
      current,
    ));

    let actual_state_root = StateRoot {
      snapshot_root,
      intermediate_delta_root: intermediate_root,
      delta_root: current_root,
    };
    // Generated by the cfx-storage State path at revision
    // a9b2a3773ff4c08cd7373502bc2d306a94341042 from the same layer entries.
    let oracle_state_root = StateRoot {
      snapshot_root: MerkleHash::from(hex!(
        "1cdd934b1e388610f90c3b83b5d735fb88a0f04e2b9ed54ce347d5d4e9cb18b2"
      )),
      intermediate_delta_root: MerkleHash::from(hex!(
        "a11f8b548b2006f1757dd71415a5085f44fba220de6ea497575c04e48d25af87"
      )),
      delta_root: MerkleHash::from(hex!(
        "515a1e5ff198466498f8f12cfc5e9db68053267656eb27589b58356dc5d83a0a"
      )),
    };
    let oracle_state_root_hash = MerkleHash::from(hex!(
      "bc2469018d337e2dfd3db91a48322a0891b94b33948114cc115aff9a81e0f5df"
    ));
    assert_eq!(actual_state_root, oracle_state_root);
    assert_eq!(
      actual_state_root.compute_state_root_hash(),
      oracle_state_root_hash
    );
    let parent_identity = parent.root_with_aux_info();

    assert_eq!(
      parent_identity,
      StateRootWithAuxInfo {
        aux_info: StateRootAuxInfo {
          snapshot_epoch_id,
          intermediate_epoch_id,
          maybe_intermediate_mpt_key_padding: Some(intermediate_padding.clone()),
          delta_mpt_key_padding: current_padding.clone(),
          state_root_hash: oracle_state_root_hash,
        },
        state_root: actual_state_root,
      }
    );

    type ProofCase<'a> = (&'a [u8; 20], Option<&'a [u8]>, (bool, bool, bool));
    let proof_cases: [ProofCase<'_>; 6] = [
      (&current_value, Some(&[0x41]), (true, false, false)),
      (&current_deleted, None, (true, false, false)),
      (&intermediate_value, Some(&[0x21]), (true, true, false)),
      (&intermediate_deleted, None, (true, true, false)),
      (&snapshot_only, Some(&[0x10]), (true, true, true)),
      (&missing, None, (true, true, true)),
    ];
    for (address, expected, expected_layers) in proof_cases {
      let key = account_key(address);
      let (actual, proof) = parent.get_with_proof(key);

      assert_eq!(parent.get(key), expected);
      assert_eq!(actual, expected);
      assert_eq!(
        (
          proof.current_delta_proof.is_some(),
          proof.intermediate_delta_proof.is_some(),
          proof.snapshot_proof.is_some(),
        ),
        expected_layers,
      );
      assert!(proof.is_valid_kv(key, expected, &parent_identity));

      let wrong_value = [0xff];
      let incorrect_claim = match expected {
        Some(_) => None,
        None => Some(wrong_value.as_slice()),
      };
      assert!(!proof.is_valid_kv(key, incorrect_claim, &parent_identity));
    }

    let mut candidate = MptStateCandidate::new(Arc::clone(&parent));
    candidate.set(account_key(&snapshot_only), value(0x11));
    candidate.delete(account_key(&intermediate_value));

    assert_eq!(
      candidate.get(account_key(&snapshot_only)),
      Some(&[0x11][..])
    );
    assert_eq!(candidate.get(account_key(&intermediate_value)), None);

    let child = candidate.into_version();

    assert!(parent.shares_base_with(&child));
    assert_eq!(child.get(account_key(&snapshot_only)), Some(&[0x11][..]));
    assert_eq!(child.get(account_key(&intermediate_value)), None);
    assert_eq!(parent.get(account_key(&snapshot_only)), Some(&[0x10][..]));
    assert_eq!(
      parent.get(account_key(&intermediate_value)),
      Some(&[0x21][..])
    );
    assert_eq!(parent.root_with_aux_info(), parent_identity);

    let deleted_key = account_key(&intermediate_value);
    let (deleted_value, deleted_proof) = child.get_with_proof(deleted_key);
    assert_eq!(deleted_value, None);
    assert_eq!(
      (
        deleted_proof.current_delta_proof.is_some(),
        deleted_proof.intermediate_delta_proof.is_some(),
        deleted_proof.snapshot_proof.is_some(),
      ),
      (true, false, false),
    );
    assert!(deleted_proof.is_valid_kv(deleted_key, None, &child.root_with_aux_info()));

    let child_identity = child.root_with_aux_info();
    assert_eq!(child_identity.state_root.snapshot_root, snapshot_root);
    assert_eq!(
      child_identity.state_root.intermediate_delta_root,
      intermediate_root
    );
    assert_eq!(
      child_identity.aux_info.delta_mpt_key_padding,
      current_padding
    );
    assert_ne!(
      child_identity.state_root.delta_root,
      parent_identity.state_root.delta_root
    );
  }

  #[test]
  fn snapshot_rotation_preserves_state_and_migrates_layer_identity() {
    let unchanged = [0x60; 20];
    let updated = [0x61; 20];
    let deleted = [0x62; 20];
    let current_only = [0x63; 20];
    let inserted = [0x64; 20];

    let snapshot = Arc::new(SnapshotMptVersion::new(
      [
        (account_key(&unchanged).to_key_bytes(), value(0x05)),
        (account_key(&updated).to_key_bytes(), value(0x10)),
        (account_key(&deleted).to_key_bytes(), value(0x20)),
      ]
      .into_iter()
      .collect(),
    ));
    let snapshot_root = snapshot.merkle_root();

    let intermediate_padding =
      StorageKeyWithSpace::delta_mpt_padding(&MERKLE_NULL_NODE, &MERKLE_NULL_NODE);
    let mut intermediate_entries = DeltaMptEntries::default();
    intermediate_entries.insert_value(delta_key(&updated, &intermediate_padding), value(0x11));
    intermediate_entries.insert_tombstone(delta_key(&deleted, &intermediate_padding));
    intermediate_entries.insert_value(delta_key(&inserted, &intermediate_padding), value(0x40));
    let intermediate = Arc::new(DeltaMptVersion::new(intermediate_entries));
    let intermediate_root = intermediate.merkle_root();

    let current_padding =
      StorageKeyWithSpace::delta_mpt_padding(&snapshot_root, &intermediate_root);
    let mut current_entries = DeltaMptEntries::default();
    current_entries.insert_value(delta_key(&updated, &current_padding), value(0x12));
    current_entries.insert_value(delta_key(&current_only, &current_padding), value(0x30));
    let current = Arc::new(DeltaMptVersion::new(current_entries));
    let current_root = current.merkle_root();

    let intermediate_epoch_id = EpochId::from([0x71; 32]);
    let parent = MptStateVersion::new(
      EpochId::from([0x70; 32]),
      snapshot,
      Some(IntermediateDeltaLayer::new(
        intermediate_epoch_id,
        intermediate_padding,
        intermediate,
      )),
      current,
    );

    let expected_reads: [Option<&[u8]>; 5] = [
      Some(&[0x05]),
      Some(&[0x12]),
      None,
      Some(&[0x30]),
      Some(&[0x40]),
    ];

    assert_eq!(
      [
        parent.get(account_key(&unchanged)),
        parent.get(account_key(&updated)),
        parent.get(account_key(&deleted)),
        parent.get(account_key(&current_only)),
        parent.get(account_key(&inserted)),
      ],
      expected_reads
    );

    let parent_epoch_id = EpochId::from([0x72; 32]);
    let rotated = parent.rotate_snapshot(parent_epoch_id);
    assert!(!parent.shares_base_with(&rotated));

    assert_eq!(
      [
        rotated.get(account_key(&unchanged)),
        rotated.get(account_key(&updated)),
        rotated.get(account_key(&deleted)),
        rotated.get(account_key(&current_only)),
        rotated.get(account_key(&inserted)),
      ],
      expected_reads
    );

    // Incremental snapshot rotation must match a full SnapshotMptVersion::new rebuild.
    let expected_snapshot = SnapshotMptVersion::new(
      [
        (account_key(&unchanged).to_key_bytes(), value(0x05)),
        (account_key(&updated).to_key_bytes(), value(0x11)),
        (account_key(&inserted).to_key_bytes(), value(0x40)),
      ]
      .into_iter()
      .collect(),
    );
    let expected_snapshot_root = expected_snapshot.merkle_root();
    let expected_current_padding =
      StorageKeyWithSpace::delta_mpt_padding(&expected_snapshot_root, &current_root);
    let expected_state_root = StateRoot {
      snapshot_root: expected_snapshot_root,
      intermediate_delta_root: current_root,
      delta_root: MERKLE_NULL_NODE,
    };
    let expected_state_root_hash = expected_state_root.compute_state_root_hash();

    assert_eq!(
      rotated.root_with_aux_info(),
      StateRootWithAuxInfo {
        state_root: expected_state_root,
        aux_info: StateRootAuxInfo {
          snapshot_epoch_id: intermediate_epoch_id,
          intermediate_epoch_id: parent_epoch_id,
          maybe_intermediate_mpt_key_padding: Some(current_padding),
          delta_mpt_key_padding: expected_current_padding,
          state_root_hash: expected_state_root_hash,
        },
      }
    );

    let rotated_identity = rotated.root_with_aux_info();
    for (address, expected, expected_layers) in [
      (&updated, Some(&[0x12][..]), (false, true, false)),
      (&deleted, None, (false, true, true)),
      (&inserted, Some(&[0x40][..]), (false, true, true)),
    ] {
      let key = account_key(address);
      let (actual, proof) = rotated.get_with_proof(key);

      assert_eq!(actual, expected);
      assert_eq!(
        (
          proof.current_delta_proof.is_some(),
          proof.intermediate_delta_proof.is_some(),
          proof.snapshot_proof.is_some(),
        ),
        expected_layers,
      );
      assert!(proof.is_valid_kv(key, expected, &rotated_identity));
    }
  }
  fn storage_key<'a>(address: &'a [u8; 20], slot: &'a [u8; 32]) -> StorageKeyWithSpace<'a> {
    StorageKey::StorageKey {
      address_bytes: address,
      storage_key: slot,
    }
    .with_native_space()
  }

  fn storage_prefix(address: &[u8; 20]) -> StorageKeyWithSpace<'_> {
    StorageKey::StorageRootKey(address).with_native_space()
  }

  #[test]
  fn state_storage_preserves_layered_reads_and_deletes() {
    let address = [0x11; 20];
    let current_slot = [0x01; 32];
    let hidden_slot = [0x02; 32];
    let candidate_slot = [0x03; 32];
    let snapshot_slot = [0x04; 32];

    let snapshot_entries = BTreeMap::from([
      (
        storage_key(&address, &current_slot).to_key_bytes(),
        value(0x11),
      ),
      (
        storage_key(&address, &hidden_slot).to_key_bytes(),
        value(0x12),
      ),
      (
        storage_key(&address, &snapshot_slot).to_key_bytes(),
        value(0x14),
      ),
    ]);
    let snapshot = Arc::new(SnapshotMptVersion::new(snapshot_entries));

    let mut intermediate_padding = DeltaMptKeyPadding::default();
    intermediate_padding.copy_from_slice(&[0x22; 32]);
    let mut intermediate_entries = DeltaMptEntries::default();
    intermediate_entries.insert_value(
      storage_key(&address, &current_slot).to_delta_mpt_key_bytes(&intermediate_padding),
      value(0x21),
    );
    intermediate_entries.insert_tombstone(
      storage_key(&address, &hidden_slot).to_delta_mpt_key_bytes(&intermediate_padding),
    );
    let intermediate = Arc::new(DeltaMptVersion::new(intermediate_entries));

    let current_padding =
      StorageKeyWithSpace::delta_mpt_padding(&snapshot.merkle_root(), &intermediate.merkle_root());
    let mut current_entries = DeltaMptEntries::default();
    current_entries.insert_value(
      storage_key(&address, &current_slot).to_delta_mpt_key_bytes(&current_padding),
      value(0x31),
    );

    let parent = Arc::new(MptStateVersion::new(
      EpochId::from([0x51; 32]),
      snapshot,
      Some(IntermediateDeltaLayer::new(
        EpochId::from([0x52; 32]),
        intermediate_padding,
        intermediate,
      )),
      Arc::new(DeltaMptVersion::new(current_entries)),
    ));
    let mut candidate = MptStateCandidate::new(parent);
    let state: &mut dyn StateStorage = &mut candidate;

    state
      .set(storage_key(&address, &candidate_slot), value(0x33))
      .unwrap();

    let mut visible = state.read_all(storage_prefix(&address)).unwrap().unwrap();
    visible.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));

    let mut expected_visible = vec![
      (
        storage_key(&address, &current_slot).to_key_bytes(),
        value(0x31),
      ),
      (
        storage_key(&address, &candidate_slot).to_key_bytes(),
        value(0x33),
      ),
      (
        storage_key(&address, &snapshot_slot).to_key_bytes(),
        value(0x14),
      ),
    ];
    expected_visible.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    assert_eq!(visible, expected_visible);

    assert_eq!(
      state
        .delete_test_only(storage_key(&address, &current_slot))
        .unwrap()
        .as_deref(),
      Some(&[0x31][..])
    );
    assert_eq!(
      state
        .get(storage_key(&address, &current_slot))
        .unwrap()
        .as_deref(),
      Some(&[0x21][..])
    );

    let mut deleted = state.delete_all(storage_prefix(&address)).unwrap().unwrap();
    deleted.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));

    let mut expected_deleted = vec![
      (
        storage_key(&address, &current_slot).to_key_bytes(),
        value(0x21),
      ),
      (
        storage_key(&address, &candidate_slot).to_key_bytes(),
        value(0x33),
      ),
      (
        storage_key(&address, &snapshot_slot).to_key_bytes(),
        value(0x14),
      ),
    ];
    expected_deleted.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
    assert_eq!(deleted, expected_deleted);

    for slot in [&current_slot, &hidden_slot, &candidate_slot, &snapshot_slot] {
      assert_eq!(state.get(storage_key(&address, slot)).unwrap(), None);
    }

    assert_eq!(
      state
        .delete_test_only(storage_key(&address, &candidate_slot))
        .unwrap(),
      None
    );

    let removed_tombstone = state
      .delete_test_only(storage_key(&address, &current_slot))
      .unwrap()
      .expect("lower-layer value is hidden by a current tombstone");
    assert!(removed_tombstone.is_empty());
    assert_eq!(
      state
        .get(storage_key(&address, &current_slot))
        .unwrap()
        .as_deref(),
      Some(&[0x21][..])
    );
    state.delete(storage_key(&address, &current_slot)).unwrap();

    let removed_hidden_tombstone = state
      .delete_test_only(storage_key(&address, &hidden_slot))
      .unwrap()
      .expect("snapshot key remains represented by a current tombstone");
    assert!(removed_hidden_tombstone.is_empty());
    assert_eq!(
      state.get(storage_key(&address, &hidden_slot)).unwrap(),
      None
    );
    state.delete(storage_key(&address, &hidden_slot)).unwrap();

    assert_eq!(state.read_all(storage_prefix(&address)).unwrap(), None);

    let version = candidate.into_version();
    assert_eq!(version.get(storage_key(&address, &current_slot)), None);
    assert_eq!(version.get(storage_key(&address, &candidate_slot)), None);
  }
}
