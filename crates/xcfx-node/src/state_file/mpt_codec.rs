//! Physical Conflux state layers and changes between retained epochs.

use std::{
  collections::{BTreeMap, BTreeSet},
  sync::Arc,
};

use cfx_types::H256;
use primitives::{
  CheckInput, DELTA_MPT_KEY_PADDING_BYTES, DeltaMptKeyPadding, MERKLE_NULL_NODE, MptValue,
  StorageKeyWithSpace,
};
use serde::{Deserialize, Serialize};

use crate::state::{
  delta_mpt::{DeltaMptEntries, DeltaMptVersion},
  mpt_state::{IntermediateDeltaLayer, MptStateVersion},
  snapshot_mpt::SnapshotMptVersion,
  state_version::StateVersion,
};

use super::{StateDumpError, StateLoadError, schema::HexBytes};

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum MptEntryFile {
  Anchor(MptAnchorFile),
  Delta { height: u64, changes: Vec<Change> },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct MptAnchorFile {
  height: u64,
  snapshot_epoch_id: H256,
  snapshot: Vec<(HexBytes, HexBytes)>,
  intermediate: Option<IntermediateFile>,
  current: Vec<Change>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct IntermediateFile {
  epoch_id: H256,
  key_padding: H256,
  entries: Vec<Change>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum Change {
  Set { key: HexBytes, value: HexBytes },
  Tombstone { key: HexBytes },
  Remove { key: HexBytes },
}

impl Change {
  fn capture(key: Vec<u8>, value: MptValue<&[u8]>) -> Self {
    let key = HexBytes(key);
    match value {
      MptValue::Some(value) => Self::Set {
        key,
        value: HexBytes(value.to_vec()),
      },
      MptValue::TombStone => Self::Tombstone { key },
      MptValue::None => Self::Remove { key },
    }
  }

  fn into_change(self) -> Result<(Vec<u8>, Option<Box<[u8]>>), StateLoadError> {
    match self {
      Self::Set { key, value } if !value.0.is_empty() => {
        Ok((key.0, Some(value.0.into_boxed_slice())))
      }
      Self::Set { .. } => Err(StateLoadError::Integrity(
        "empty delta value must be a tombstone",
      )),
      Self::Tombstone { key } => Ok((key.0, Some(Box::default()))),
      Self::Remove { key } => Ok((key.0, None)),
    }
  }
}

fn same_base(previous: &MptStateVersion, next: &MptStateVersion) -> bool {
  let (previous_id, previous_snapshot, previous_layer, _) = previous.layers();
  let (id, snapshot, layer, _) = next.layers();
  previous_id == id
    && Arc::ptr_eq(previous_snapshot, snapshot)
    && match (previous_layer, layer) {
      (None, None) => true,
      (Some(previous), Some(next)) => {
        previous.identity() == next.identity() && Arc::ptr_eq(previous.version(), next.version())
      }
      _ => false,
    }
}

pub(super) fn capture<'a>(
  states: impl Iterator<Item = (u64, &'a StateVersion)>,
) -> Result<Vec<MptEntryFile>, StateDumpError> {
  let mut previous: Option<&MptStateVersion> = None;
  let mut entries = Vec::new();
  for (height, state) in states {
    let StateVersion::Mpt(state) = state else {
      return Err(StateDumpError::Capture(
        "Local state has an unexpected backend",
      ));
    };
    let (snapshot_epoch_id, snapshot, intermediate, current) = state.layers();
    let entry = match previous.filter(|previous| same_base(previous, state)) {
      Some(previous) => MptEntryFile::Delta {
        height,
        changes: diff(previous.layers().3, current),
      },
      None => MptEntryFile::Anchor(MptAnchorFile {
        height,
        snapshot_epoch_id,
        snapshot: snapshot
          .iter()
          .map(|(key, value)| (HexBytes(key.to_vec()), HexBytes(value.to_vec())))
          .collect(),
        intermediate: intermediate.map(|layer| {
          let (epoch_id, padding) = layer.identity();
          IntermediateFile {
            epoch_id,
            key_padding: H256(**padding),
            entries: layer
              .version()
              .iter()
              .map(|(key, value)| Change::capture(key, value))
              .collect(),
          }
        }),
        current: current
          .iter()
          .map(|(key, value)| Change::capture(key, value))
          .collect(),
      }),
    };
    entries.push(entry);
    previous = Some(state.as_ref());
  }
  Ok(entries)
}

fn diff(previous: &DeltaMptVersion, next: &DeltaMptVersion) -> Vec<Change> {
  if previous.merkle_root() == next.merkle_root() {
    return Vec::new();
  }
  let mut changes = Vec::new();
  let mut previous = previous.iter().peekable();
  let mut next = next.iter();
  for (key, value) in next.by_ref() {
    while let Some((removed, _)) = previous.next_if(|(old, _)| old < &key) {
      changes.push(Change::capture(removed, MptValue::None));
    }
    match previous.next_if(|(old, _)| old == &key) {
      Some((_, old_value)) if old_value == value => {}
      _ => changes.push(Change::capture(key, value)),
    }
  }
  changes.extend(previous.map(|(key, _)| Change::capture(key, MptValue::None)));
  changes
}

pub(super) fn restore(
  entries: Vec<MptEntryFile>,
) -> Result<Vec<(u64, Arc<StateVersion>)>, StateLoadError> {
  let mut previous = None;
  let mut versions = Vec::with_capacity(entries.len());
  for entry in entries {
    let (height, state) = match entry {
      MptEntryFile::Anchor(anchor) => (anchor.height, Arc::new(anchor.restore()?)),
      MptEntryFile::Delta { height, changes } => {
        let previous: &Arc<MptStateVersion> = previous
          .as_ref()
          .ok_or(StateLoadError::Integrity("delta is missing its anchor"))?;
        let (snapshot_id, snapshot, intermediate, current) = previous.layers();
        let updates = validate_changes(changes, previous.current_key_padding(), Some(current))?;
        let next = if updates.is_empty() {
          Arc::clone(previous)
        } else {
          Arc::new(MptStateVersion::new(
            snapshot_id,
            Arc::clone(snapshot),
            intermediate.cloned(),
            Arc::new(current.apply_physical_changes(updates)),
          ))
        };
        (height, next)
      }
    };
    if versions
      .last()
      .is_some_and(|(previous, _)| *previous >= height)
    {
      return Err(StateLoadError::Integrity(
        "state versions are not in ascending epoch order",
      ));
    }
    versions.push((height, Arc::new(StateVersion::Mpt(Arc::clone(&state)))));
    previous = Some(state);
  }
  Ok(versions)
}

impl MptAnchorFile {
  fn restore(self) -> Result<MptStateVersion, StateLoadError> {
    let mut snapshot = BTreeMap::new();
    for (key, value) in self.snapshot {
      validate_snapshot_key(&key.0)?;
      if value.0.is_empty() || snapshot.insert(key.0, value.0.into_boxed_slice()).is_some() {
        return Err(StateLoadError::Integrity(
          "invalid or duplicate snapshot entry",
        ));
      }
    }
    let snapshot = Arc::new(SnapshotMptVersion::new(snapshot));
    let intermediate = self
      .intermediate
      .map(|layer| {
        let mut padding = DeltaMptKeyPadding::default();
        padding.copy_from_slice(layer.key_padding.as_bytes());
        let entries = restore_layer(layer.entries, &padding)?;
        Ok(IntermediateDeltaLayer::new(
          layer.epoch_id,
          padding,
          Arc::new(entries),
        ))
      })
      .transpose()?;
    let intermediate_root = intermediate
      .as_ref()
      .map_or(MERKLE_NULL_NODE, |layer| layer.version().merkle_root());
    let padding =
      StorageKeyWithSpace::delta_mpt_padding(&snapshot.merkle_root(), &intermediate_root);
    let current = Arc::new(restore_layer(self.current, &padding)?);
    Ok(MptStateVersion::new(
      self.snapshot_epoch_id,
      snapshot,
      intermediate,
      current,
    ))
  }
}

fn restore_layer(
  changes: Vec<Change>,
  padding: &DeltaMptKeyPadding,
) -> Result<DeltaMptVersion, StateLoadError> {
  let mut entries = DeltaMptEntries::default();
  for (key, value) in validate_changes(changes, padding, None)? {
    match value {
      Some(value) if !value.is_empty() => entries.set_value(key, value),
      Some(_) => entries.set_tombstone(key),
      None => return Err(StateLoadError::Integrity("an anchor contains a removal")),
    }
  }
  Ok(DeltaMptVersion::new(entries))
}

type PhysicalChange = (Vec<u8>, Option<Box<[u8]>>);

fn validate_changes(
  changes: Vec<Change>,
  padding: &DeltaMptKeyPadding,
  parent: Option<&DeltaMptVersion>,
) -> Result<Vec<PhysicalChange>, StateLoadError> {
  let mut seen = BTreeSet::new();
  let mut updates = Vec::with_capacity(changes.len());
  for change in changes {
    let (key, value) = change.into_change()?;
    validate_delta_key(&key, padding)?;
    if !seen.insert(key.clone()) {
      return Err(StateLoadError::Integrity("duplicate delta key"));
    }
    if value.is_none() && parent.is_none_or(|parent| matches!(parent.get(&key), MptValue::None)) {
      return Err(StateLoadError::Integrity("removal of a missing delta key"));
    }
    updates.push((key, value));
  }
  Ok(updates)
}

pub(super) fn validate_snapshot_key(key: &[u8]) -> Result<(), StateLoadError> {
  if key.len() < 20 {
    return Err(StateLoadError::Integrity("invalid physical snapshot key"));
  }
  let logical = StorageKeyWithSpace::from_key_bytes::<CheckInput>(key)
    .map_err(|_| StateLoadError::Integrity("invalid physical snapshot key"))?;
  if logical.to_key_bytes() != key {
    return Err(StateLoadError::Integrity(
      "non-canonical physical snapshot key",
    ));
  }
  Ok(())
}

fn validate_delta_key(key: &[u8], padding: &DeltaMptKeyPadding) -> Result<(), StateLoadError> {
  // Both the padded account keypart and padded storage key prefix are 32 bytes.
  const KEY_PART_BYTES: usize = DELTA_MPT_KEY_PADDING_BYTES;
  let error = StateLoadError::Integrity("invalid physical delta key");
  let (_, tail) = key.split_at_checked(KEY_PART_BYTES).ok_or(error)?;
  let suffix = tail.strip_prefix(&[0x81]).unwrap_or(tail);
  // Validate the cases that the protocol's internal physical-key decoder assumes.
  if !suffix.is_empty()
    && !(suffix.starts_with(b"code")
      || suffix == b"deposit"
      || suffix == b"vote"
      || suffix == b"data"
      || (suffix.starts_with(b"data") && suffix.len() > KEY_PART_BYTES))
  {
    return Err(StateLoadError::Integrity(
      "invalid physical delta key suffix",
    ));
  }
  let logical = StorageKeyWithSpace::from_delta_mpt_key(key);
  if logical.to_delta_mpt_key_bytes(padding) != key {
    return Err(StateLoadError::Integrity(
      "non-canonical physical delta key",
    ));
  }
  Ok(())
}
