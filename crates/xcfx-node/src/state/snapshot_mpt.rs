//! Immutable in-memory Conflux snapshot MPT versions.

use std::{
  collections::BTreeMap,
  ops::Bound::{Included, Unbounded},
};

use primitives::MerkleHash;

#[cfg(test)]
use cfx_mpt::TrieProof;

use crate::mpt::{Mpt, MptEntry};

/// One complete, immutable snapshot MPT version.
pub(crate) struct SnapshotMptVersion {
  entries: BTreeMap<Vec<u8>, Box<[u8]>>,
  mpt: Mpt,
}

impl SnapshotMptVersion {
  pub(crate) fn new(entries: BTreeMap<Vec<u8>, Box<[u8]>>) -> Self {
    let mpt = Mpt::build(entries.iter().map(|(key, value)| MptEntry {
      key: key.as_slice(),
      value: value.as_ref(),
    }));

    Self { entries, mpt }
  }

  pub(crate) fn empty() -> Self {
    Self::new(BTreeMap::new())
  }

  pub(crate) fn get(&self, key: &[u8]) -> Option<&[u8]> {
    self.entries.get(key).map(Box::as_ref)
  }

  pub(crate) fn iter(&self) -> impl Iterator<Item = (&[u8], &[u8])> {
    self
      .entries
      .iter()
      .map(|(key, value)| (key.as_slice(), value.as_ref()))
  }

  pub(crate) fn visit_prefix<'a>(
    &'a self,
    prefix: &[u8],
    mut visitor: impl FnMut(&'a [u8], &'a [u8]),
  ) {
    for (key, value) in self.entries.range::<[u8], _>((Included(prefix), Unbounded)) {
      if !key.starts_with(prefix) {
        break;
      }

      visitor(key.as_slice(), value.as_ref());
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
