//! Physical Conflux MPT layers: snapshot archive, immutable deltas, and current-delta candidates.

use std::{
  cmp::Ordering,
  collections::{BTreeMap, btree_map::Entry},
  ops::Bound::{Included, Unbounded},
  sync::Arc,
};

#[cfg(test)]
use cfx_mpt::TrieProof;
use primitives::{MerkleHash, MptValue};

use crate::mpt::{Mpt, MptEntry};

/// One complete, immutable Conflux snapshot MPT archive.
///
/// Snapshot layers never store tombstones; physical deletions remove keys directly.
pub(crate) struct SnapshotMptVersion {
  mpt: Mpt,
}

impl SnapshotMptVersion {
  pub(crate) fn new(entries: BTreeMap<Vec<u8>, Box<[u8]>>) -> Self {
    debug_assert!(
      entries.values().all(|value| !value.is_empty()),
      "snapshot MPT entries must be non-empty values",
    );
    let mpt = Mpt::from_sorted_entries(entries.iter().map(|(key, value)| MptEntry {
      key: key.as_slice(),
      value: value.as_ref(),
    }));

    Self { mpt }
  }

  pub(crate) fn empty() -> Self {
    Self {
      mpt: Mpt::from_sorted_entries([]),
    }
  }

  /// Incrementally applies physical snapshot updates while sharing unchanged subtrees.
  pub(crate) fn apply_changes<V: Into<Arc<[u8]>> + AsRef<[u8]>>(
    &self,
    changes: impl IntoIterator<Item = (Vec<u8>, Option<V>)>,
  ) -> Self {
    Self {
      mpt: self.mpt.apply(changes.into_iter().inspect(|(_, value)| {
        debug_assert!(
          value
            .as_ref()
            .is_none_or(|bytes| !bytes.as_ref().is_empty()),
          "snapshot MPT never stores tombstones",
        );
      })),
    }
  }

  pub(crate) fn get(&self, key: &[u8]) -> Option<&[u8]> {
    match self.mpt.get(key) {
      MptValue::None => None,
      MptValue::Some(value) => Some(value),
      MptValue::TombStone => unreachable!("snapshot MPT never stores tombstones"),
    }
  }

  pub(crate) fn iter(&self) -> impl Iterator<Item = (Vec<u8>, &[u8])> {
    self.mpt.iter().map(|(key, value)| match value {
      MptValue::Some(value) => (key, value),
      MptValue::TombStone => unreachable!("snapshot MPT never stores tombstones"),
      MptValue::None => unreachable!("iterated MPT entries always contain a value"),
    })
  }

  pub(crate) fn visit_prefix<'a>(
    &'a self,
    prefix: &[u8],
    mut visitor: impl FnMut(&[u8], &'a [u8]),
  ) {
    for (key, value) in self.mpt.iter_prefix(prefix) {
      match value {
        MptValue::Some(value) => visitor(&key, value),
        MptValue::TombStone => unreachable!("snapshot MPT never stores tombstones"),
        MptValue::None => unreachable!("iterated MPT entries always contain a value"),
      }
    }
  }

  #[cfg(test)]
  pub(crate) fn proof(&self, key: &[u8]) -> TrieProof {
    self.mpt.proof(key)
  }

  pub(crate) fn merkle_root(&self) -> MerkleHash {
    self.mpt.merkle_root()
  }

  pub(crate) fn node_merkle(&self, key: &[u8]) -> Option<MerkleHash> {
    self.mpt.node_merkle(key)
  }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum DeltaMptValue {
  Tombstone,
  Present(Box<[u8]>),
}

impl DeltaMptValue {
  fn from_bytes(value: Box<[u8]>) -> Self {
    // Conflux MPT reserves the empty value encoding for tombstones.
    if value.is_empty() {
      Self::Tombstone
    } else {
      Self::Present(value)
    }
  }

  fn as_encoded_bytes(&self) -> &[u8] {
    match self {
      Self::Tombstone => &[],
      Self::Present(value) => value.as_ref(),
    }
  }
}

/// Final physical entries used to construct a Delta MPT.
///
/// Missing keys are not stored. Every stored key maps to either a tombstone or
/// a present value, and iteration follows physical key order.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct DeltaMptEntries {
  entries: BTreeMap<Vec<u8>, DeltaMptValue>,
}

impl DeltaMptEntries {
  /// Inserts a value and returns `true` if `key` was not already present.
  pub(crate) fn insert_value(&mut self, key: Vec<u8>, value: Box<[u8]>) -> bool {
    self
      .entries
      .insert(key, DeltaMptValue::from_bytes(value))
      .is_none()
  }

  /// Inserts a tombstone and returns `true` if `key` was not already present.
  pub(crate) fn insert_tombstone(&mut self, key: Vec<u8>) -> bool {
    self.entries.insert(key, DeltaMptValue::Tombstone).is_none()
  }

  fn encoded_entries(&self) -> impl Iterator<Item = MptEntry<'_>> {
    self.entries.iter().map(|(key, value)| MptEntry {
      key: key.as_slice(),
      value: value.as_encoded_bytes(),
    })
  }
}

/// One physical current-delta change relative to an immutable parent.
enum CurrentDeltaChange {
  Remove,
  Set(DeltaMptValue),
}

/// One complete, immutable Delta MPT version.
pub(crate) struct DeltaMptVersion {
  mpt: Mpt,
}

impl DeltaMptVersion {
  pub(crate) fn new(entries: DeltaMptEntries) -> Self {
    let mpt = Mpt::from_sorted_entries(entries.encoded_entries());
    Self { mpt }
  }

  pub(crate) fn apply_changes(
    &self,
    changes: impl IntoIterator<Item = (Vec<u8>, Option<Box<[u8]>>)>,
  ) -> Self {
    Self {
      mpt: self.mpt.apply(changes),
    }
  }

  pub(crate) fn empty() -> Self {
    Self {
      mpt: Mpt::from_sorted_entries([]),
    }
  }

  pub(crate) fn iter(&self) -> impl Iterator<Item = (Vec<u8>, MptValue<&[u8]>)> {
    self.mpt.iter()
  }

  pub(crate) fn iter_shared(&self) -> impl Iterator<Item = (Vec<u8>, MptValue<Arc<[u8]>>)> + '_ {
    self.mpt.iter_shared()
  }

  pub(crate) fn diff<'a>(&'a self, next: &'a Self) -> Vec<(Vec<u8>, MptValue<&'a [u8]>)> {
    self.mpt.diff(&next.mpt)
  }

  pub(crate) fn visit_prefix<'a>(
    &'a self,
    prefix: &[u8],
    mut visitor: impl FnMut(&[u8], MptValue<&'a [u8]>),
  ) {
    for (key, value) in self.mpt.iter_prefix(prefix) {
      visitor(&key, value);
    }
  }

  pub(crate) fn get(&self, key: &[u8]) -> MptValue<&[u8]> {
    self.mpt.get(key)
  }

  pub(crate) fn merkle_root(&self) -> MerkleHash {
    self.mpt.merkle_root()
  }

  pub(crate) fn node_merkle(&self, key: &[u8]) -> MptValue<MerkleHash> {
    self.mpt.node_merkle_or_tombstone(key)
  }

  #[cfg(test)]
  pub(crate) fn proof(&self, key: &[u8]) -> TrieProof {
    self.mpt.proof(key)
  }
}

/// Unpublished changes based on one immutable current-delta version.
pub(crate) struct CurrentDeltaCandidate {
  parent: Arc<DeltaMptVersion>,
  changes: BTreeMap<Vec<u8>, CurrentDeltaChange>,
}

impl CurrentDeltaCandidate {
  pub(crate) fn new(parent: Arc<DeltaMptVersion>) -> Self {
    Self {
      parent,
      changes: BTreeMap::new(),
    }
  }

  pub(crate) fn set_value(&mut self, key: Vec<u8>, value: Box<[u8]>) {
    self.changes.insert(
      key,
      CurrentDeltaChange::Set(DeltaMptValue::from_bytes(value)),
    );
  }

  pub(crate) fn set_tombstone(&mut self, key: Vec<u8>) {
    self
      .changes
      .insert(key, CurrentDeltaChange::Set(DeltaMptValue::Tombstone));
  }

  pub(crate) fn remove_entry(&mut self, key: Vec<u8>) -> MptValue<Box<[u8]>> {
    match self.changes.entry(key) {
      Entry::Occupied(mut entry) => {
        let parent_has_entry = !matches!(self.parent.get(entry.key()), MptValue::None);

        let previous = if parent_has_entry {
          entry.insert(CurrentDeltaChange::Remove)
        } else {
          entry.remove()
        };

        match previous {
          CurrentDeltaChange::Remove => MptValue::None,
          CurrentDeltaChange::Set(DeltaMptValue::Tombstone) => MptValue::TombStone,
          CurrentDeltaChange::Set(DeltaMptValue::Present(value)) => MptValue::Some(value),
        }
      }

      Entry::Vacant(entry) => match self.parent.get(entry.key()) {
        MptValue::None => MptValue::None,

        MptValue::TombStone => {
          entry.insert(CurrentDeltaChange::Remove);
          MptValue::TombStone
        }

        MptValue::Some(value) => {
          let value = Box::<[u8]>::from(value);
          entry.insert(CurrentDeltaChange::Remove);
          MptValue::Some(value)
        }
      },
    }
  }

  pub(crate) fn get(&self, key: &[u8]) -> MptValue<&[u8]> {
    match self.changes.get(key) {
      None => self.parent.get(key),
      Some(CurrentDeltaChange::Remove) => MptValue::None,
      Some(CurrentDeltaChange::Set(DeltaMptValue::Tombstone)) => MptValue::TombStone,
      Some(CurrentDeltaChange::Set(DeltaMptValue::Present(value))) => {
        MptValue::Some(value.as_ref())
      }
    }
  }

  pub(crate) fn visit_effective_prefix<'a>(
    &'a self,
    prefix: &[u8],
    mut visitor: impl FnMut(&[u8], MptValue<&'a [u8]>),
  ) {
    let mut parent_entries = self.parent.mpt.iter_prefix(prefix).peekable();

    let mut changes = self
      .changes
      .range::<[u8], _>((Included(prefix), Unbounded))
      .take_while(|(key, _)| key.starts_with(prefix))
      .peekable();

    loop {
      let ordering = match (parent_entries.peek(), changes.peek()) {
        (Some((parent_key, _)), Some((change_key, _))) => {
          Some(parent_key.as_slice().cmp(change_key.as_slice()))
        }
        (Some(_), None) => Some(Ordering::Less),
        (None, Some(_)) => Some(Ordering::Greater),
        (None, None) => None,
      };

      let Some(ordering) = ordering else {
        break;
      };

      if ordering == Ordering::Less {
        let (key, value) = parent_entries
          .next()
          .expect("parent entry exists after ordering");

        visitor(key.as_slice(), value);
        continue;
      }

      if ordering == Ordering::Equal {
        parent_entries
          .next()
          .expect("matching parent entry exists after ordering");
      }

      let (key, change) = changes
        .next()
        .expect("candidate change exists after ordering");

      if let CurrentDeltaChange::Set(value) = change {
        let value = match value {
          DeltaMptValue::Tombstone => MptValue::TombStone,
          DeltaMptValue::Present(value) => MptValue::Some(value.as_ref()),
        };

        visitor(key.as_slice(), value);
      }
    }
  }

  pub(crate) fn into_version(self) -> DeltaMptVersion {
    let changes = self.changes.into_iter().map(|(key, change)| {
      let value = match change {
        CurrentDeltaChange::Remove => None,
        CurrentDeltaChange::Set(DeltaMptValue::Tombstone) => Some(Box::default()),
        CurrentDeltaChange::Set(DeltaMptValue::Present(value)) => Some(value),
      };
      (key, value)
    });
    DeltaMptVersion {
      mpt: self.parent.mpt.apply(changes),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn candidate_materialization_preserves_parent_and_sibling_isolation() {
    let mut entries = DeltaMptEntries::default();
    entries.insert_value(vec![0x10], vec![0xaa].into_boxed_slice());
    entries.insert_value(vec![0x20], vec![0xbb].into_boxed_slice());
    entries.insert_value(vec![0x40], vec![0xdd].into_boxed_slice());

    let parent = Arc::new(DeltaMptVersion::new(entries));
    let parent_root = parent.merkle_root();
    let mut candidate = CurrentDeltaCandidate::new(Arc::clone(&parent));
    let mut sibling = CurrentDeltaCandidate::new(Arc::clone(&parent));

    candidate.set_value(vec![0x10], vec![0xcc].into_boxed_slice());

    assert_eq!(
      candidate.remove_entry(vec![0x20]),
      MptValue::Some(vec![0xbb].into_boxed_slice())
    );

    candidate.set_tombstone(vec![0x30]);
    sibling.set_value(vec![0x10], vec![0xee].into_boxed_slice());

    assert_eq!(candidate.get(&[0x10]), MptValue::Some(&[0xcc][..]));
    assert_eq!(candidate.get(&[0x20]), MptValue::None);
    assert_eq!(candidate.get(&[0x30]), MptValue::TombStone);
    assert_eq!(candidate.get(&[0x40]), MptValue::Some(&[0xdd][..]));

    let child = candidate.into_version();

    assert_eq!(parent.merkle_root(), parent_root);
    assert_eq!(parent.get(&[0x10]), MptValue::Some(&[0xaa][..]));
    assert_eq!(parent.get(&[0x20]), MptValue::Some(&[0xbb][..]));

    assert_eq!(sibling.get(&[0x10]), MptValue::Some(&[0xee][..]));
    assert_eq!(sibling.get(&[0x20]), MptValue::Some(&[0xbb][..]));

    assert_eq!(child.get(&[0x10]), MptValue::Some(&[0xcc][..]));
    assert_eq!(child.get(&[0x20]), MptValue::None);
    assert_eq!(child.get(&[0x30]), MptValue::TombStone);
    assert_eq!(child.get(&[0x40]), MptValue::Some(&[0xdd][..]));
    assert_ne!(child.merkle_root(), parent_root);
  }
}
