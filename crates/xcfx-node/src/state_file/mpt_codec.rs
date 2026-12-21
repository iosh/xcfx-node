//! Physical Conflux MPT layer snapshots and structural diffs between retained epochs.

use std::{
  collections::{BTreeMap, HashSet},
  sync::Arc,
};

use cfx_types::H256;
use primitives::{
  CheckInput, DELTA_MPT_KEY_PADDING_BYTES, DeltaMptKeyPadding, MERKLE_NULL_NODE, MptValue,
  StorageKeyWithSpace,
};
use serde::{Deserialize, Serialize};

use crate::state::{
  StateVersion,
  mpt::{IntermediateDeltaLayer, MptStateVersion},
  mpt_layers::{DeltaMptEntries, DeltaMptVersion, SnapshotMptVersion},
};

use super::{StateDumpError, StateLoadError, schema::HexBytes};

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum StoredMptEntry {
  Anchor(StoredMptAnchor),
  Delta {
    height: u64,
    changes: Vec<MptPhysicalChange>,
  },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct StoredMptAnchor {
  height: u64,
  snapshot_epoch_id: H256,
  snapshot: Vec<(HexBytes, HexBytes)>,
  intermediate: Option<StoredIntermediateLayer>,
  current: Vec<MptPhysicalChange>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredIntermediateLayer {
  epoch_id: H256,
  key_padding: H256,
  entries: Vec<MptPhysicalChange>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum MptPhysicalChange {
  Set { key: HexBytes, value: HexBytes },
  Tombstone { key: HexBytes },
  Remove { key: HexBytes },
}

impl MptPhysicalChange {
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

  fn into_change(self) -> Result<PhysicalChange, StateLoadError> {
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

pub(super) fn capture<'a>(
  states: impl Iterator<Item = (u64, &'a StateVersion)>,
) -> Result<Vec<StoredMptEntry>, StateDumpError> {
  let mut previous: Option<&MptStateVersion> = None;
  let mut entries = Vec::new();
  for (height, state) in states {
    let StateVersion::Mpt(state) = state else {
      return Err(StateDumpError::Capture(
        "Local state has an unexpected backend",
      ));
    };
    let entry = match previous.filter(|previous| previous.shares_base_with(state)) {
      Some(previous) => StoredMptEntry::Delta {
        height,
        changes: previous
          .current()
          .diff(state.current())
          .into_iter()
          .map(|(key, value)| MptPhysicalChange::capture(key, value))
          .collect(),
      },
      None => StoredMptEntry::Anchor(StoredMptAnchor {
        height,
        snapshot_epoch_id: state.snapshot_epoch_id(),
        snapshot: state
          .snapshot()
          .iter()
          .map(|(key, value)| (HexBytes(key), HexBytes(value.to_vec())))
          .collect(),
        intermediate: state.intermediate().map(|layer| StoredIntermediateLayer {
          epoch_id: layer.epoch_id(),
          key_padding: H256(**layer.key_padding()),
          entries: layer
            .version()
            .iter()
            .map(|(key, value)| MptPhysicalChange::capture(key, value))
            .collect(),
        }),
        current: state
          .current()
          .iter()
          .map(|(key, value)| MptPhysicalChange::capture(key, value))
          .collect(),
      }),
    };
    entries.push(entry);
    previous = Some(state.as_ref());
  }
  Ok(entries)
}

pub(super) fn restore(
  entries: Vec<StoredMptEntry>,
) -> Result<Vec<(u64, Arc<StateVersion>)>, StateLoadError> {
  let mut previous: Option<Arc<MptStateVersion>> = None;
  let mut versions = Vec::with_capacity(entries.len());
  for entry in entries {
    let (height, state) = match entry {
      StoredMptEntry::Anchor(anchor) => (anchor.height, Arc::new(anchor.restore()?)),
      StoredMptEntry::Delta { height, changes } => {
        let previous = previous
          .as_ref()
          .ok_or(StateLoadError::Integrity("delta is missing its anchor"))?;
        let updates =
          validate_delta_changes(changes, previous.current_key_padding(), previous.current())?;
        let next = if updates.is_empty() {
          Arc::clone(previous)
        } else {
          Arc::new(MptStateVersion::new(
            previous.snapshot_epoch_id(),
            Arc::clone(previous.snapshot()),
            previous.intermediate().cloned(),
            Arc::new(previous.current().apply_changes(updates)),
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

impl StoredMptAnchor {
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
  changes: Vec<MptPhysicalChange>,
  padding: &DeltaMptKeyPadding,
) -> Result<DeltaMptVersion, StateLoadError> {
  let mut entries = DeltaMptEntries::default();
  for change in changes {
    let (key, value) = change.into_change()?;
    validate_delta_key(&key, padding)?;
    let unique = match value {
      Some(value) if !value.is_empty() => entries.insert_value(key, value),
      Some(_) => entries.insert_tombstone(key),
      None => return Err(StateLoadError::Integrity("an anchor contains a removal")),
    };
    if !unique {
      return Err(StateLoadError::Integrity("duplicate delta key"));
    }
  }
  Ok(DeltaMptVersion::new(entries))
}

type PhysicalChange = (Vec<u8>, Option<Box<[u8]>>);

fn validate_delta_changes(
  changes: Vec<MptPhysicalChange>,
  padding: &DeltaMptKeyPadding,
  parent: &DeltaMptVersion,
) -> Result<Vec<PhysicalChange>, StateLoadError> {
  let mut seen = HashSet::with_capacity(changes.len());
  let mut updates = Vec::with_capacity(changes.len());
  for change in changes {
    let (key, value) = change.into_change()?;
    validate_delta_key(&key, padding)?;
    if !seen.insert(key.clone()) {
      return Err(StateLoadError::Integrity("duplicate delta key"));
    }
    if value.is_none() && matches!(parent.get(&key), MptValue::None) {
      return Err(StateLoadError::Integrity("removal of a missing delta key"));
    }
    updates.push((key, value));
  }
  Ok(updates)
}

/// Validates and decodes a canonical logical/snapshot storage key in one pass.
pub(super) fn validate_snapshot_key(key: &[u8]) -> Result<StorageKeyWithSpace<'_>, StateLoadError> {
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
  Ok(logical)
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
