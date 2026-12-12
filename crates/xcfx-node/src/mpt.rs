//! In-memory Conflux MPT construction and access.

use std::{ops::Range, sync::Arc};

use cfx_mpt::{
  CompressedPathRaw, CompressedPathTrait,
  children_table::CHILDREN_COUNT,
  merkle::{compute_merkle, compute_node_merkle},
  walk::{GetChildTrait, WalkStop, walk},
};
#[cfg(test)]
use cfx_mpt::{TrieProof, TrieProofNode, VanillaChildrenTable};
use cfx_storage_types::access_mode;
use primitives::{MERKLE_NULL_NODE, MerkleHash, MptValue};

fn nibble_len(key: &[u8]) -> usize {
  key.len() * 2
}

fn nibble_at(key: &[u8], nibble_index: usize) -> u8 {
  let byte = key[nibble_index / 2];

  if nibble_index.is_multiple_of(2) {
    byte >> 4
  } else {
    byte & 0x0f
  }
}

fn common_nibble_prefix_end(first: &[u8], last: &[u8], start: usize) -> usize {
  let end = nibble_len(first).min(nibble_len(last));
  let mut cursor = start;

  while cursor < end && nibble_at(first, cursor) == nibble_at(last, cursor) {
    cursor += 1;
  }

  cursor
}

fn compressed_path_from_key(key: &[u8], nibble_range: Range<usize>) -> CompressedPathRaw {
  let mut path_mask = CompressedPathRaw::NO_MISSING_NIBBLE;

  if !nibble_range.start.is_multiple_of(2) {
    path_mask |= CompressedPathRaw::first_nibble_mask();
  }

  if !nibble_range.end.is_multiple_of(2) {
    path_mask |= CompressedPathRaw::second_nibble_mask();
  }

  let byte_start = nibble_range.start / 2;
  let byte_end = nibble_range.end.div_ceil(2);

  CompressedPathRaw::new_and_apply_mask(&key[byte_start..byte_end], path_mask)
}

#[derive(Clone)]
struct ChildLink {
  child_index: u8,
  node: Arc<Node>,
}

/// An immutable node with a valid Merkle hash and shared subtrees and values.
struct Node {
  compressed_path: CompressedPathRaw,
  // Some(empty) is Conflux's tombstone encoding; None means no physical value.
  value: Option<Arc<[u8]>>,
  children: Box<[ChildLink]>,
  merkle: MerkleHash,
}

impl Node {
  fn new(
    compressed_path: CompressedPathRaw,
    value: Option<Arc<[u8]>>,
    children: Box<[ChildLink]>,
  ) -> Self {
    let merkle = if value.is_none() && children.is_empty() {
      // Only the explicit empty root has neither a value nor children.
      MERKLE_NULL_NODE
    } else {
      let child_merkles = children_merkles(&children);
      compute_merkle(
        compressed_path.as_ref(),
        CompressedPathRaw::second_nibble(compressed_path.path_mask()) != 0,
        (!children.is_empty()).then_some(&child_merkles),
        value.as_deref(),
      )
    };

    Self {
      compressed_path,
      value,
      children,
      merkle,
    }
  }

  fn empty_root() -> Arc<Self> {
    Arc::new(Self::new(Default::default(), None, Box::default()))
  }

  fn value_as_slice(&self) -> MptValue<&[u8]> {
    match self.value.as_deref() {
      None => MptValue::None,
      Some([]) => MptValue::TombStone,
      Some(value) => MptValue::Some(value),
    }
  }

  fn child(&self, child_index: u8) -> Option<&Arc<Self>> {
    self
      .children
      .iter()
      .find(|link| link.child_index == child_index)
      .map(|link| &link.node)
  }

  fn with_child(&self, child_index: u8, node: Arc<Self>) -> Arc<Self> {
    let mut children = self.children.to_vec();
    match children.binary_search_by_key(&child_index, |link| link.child_index) {
      Ok(index) => children[index].node = node,
      Err(index) => children.insert(index, ChildLink { child_index, node }),
    }

    Arc::new(Self::new(
      self.compressed_path.clone(),
      self.value.clone(),
      children.into_boxed_slice(),
    ))
  }

  fn node_merkle(&self) -> MerkleHash {
    let child_merkles = children_merkles(&self.children);
    compute_node_merkle(
      (!self.children.is_empty()).then_some(&child_merkles),
      self.value.as_deref(),
    )
  }

  #[cfg(test)]
  fn proof_node(&self, path_without_first_nibble: bool) -> TrieProofNode {
    TrieProofNode::new(
      VanillaChildrenTable::from(children_merkles(&self.children)),
      self.value.as_deref().map(Into::into),
      self.compressed_path.clone(),
      path_without_first_nibble,
    )
  }
}

impl<'node> GetChildTrait<'node> for Node {
  type ChildIdType = &'node Arc<Node>;

  fn get_child(&'node self, child_index: u8) -> Option<Self::ChildIdType> {
    self.child(child_index)
  }
}

fn children_merkles(children: &[ChildLink]) -> [MerkleHash; CHILDREN_COUNT] {
  let mut merkles = [MERKLE_NULL_NODE; CHILDREN_COUNT];
  for child in children {
    merkles[usize::from(child.child_index)] = child.node.merkle;
  }
  merkles
}

/// One borrowed key-value entry consumed by MPT construction.
pub(crate) struct MptEntry<'a> {
  pub(crate) key: &'a [u8],
  pub(crate) value: &'a [u8],
}

/// An immutable Conflux MPT whose versions share unchanged subtrees.
#[derive(Clone)]
pub(crate) struct Mpt {
  root: Arc<Node>,
}

impl Mpt {
  pub(crate) fn build<'a>(entries: impl IntoIterator<Item = MptEntry<'a>>) -> Self {
    let ordered_entries = entries.into_iter().collect::<Vec<_>>();

    let root = if ordered_entries.is_empty() {
      Node::empty_root()
    } else {
      build_node(&ordered_entries, 0, true)
    };

    Self { root }
  }

  /// Applies physical changes without modifying this version.
  ///
  /// None removes the key; Some(empty) stores a tombstone. Each changed path
  /// is copied and hashed, while untouched nodes and their values stay shared.
  pub(crate) fn apply(
    &self,
    changes: impl IntoIterator<Item = (Vec<u8>, Option<Box<[u8]>>)>,
  ) -> Self {
    let mut root = Arc::clone(&self.root);
    for (key, value) in changes {
      root = match value {
        Some(value) => insert_value(&root, &key, Arc::from(value)),
        None => remove_value(&root, &key, true)
          .expect("physical deletion always preserves the explicit MPT root"),
      };
    }
    Self { root }
  }

  pub(crate) fn merkle_root(&self) -> MerkleHash {
    self.root.merkle
  }

  pub(crate) fn get(&self, key: &[u8]) -> MptValue<&[u8]> {
    self
      .node_at(key)
      .map_or(MptValue::None, Node::value_as_slice)
  }

  /// Hashes an exact trie node's value and children, excluding its compressed path.
  pub(crate) fn node_merkle(&self, key: &[u8]) -> Option<MerkleHash> {
    self.node_at(key).map(Node::node_merkle)
  }

  /// Looks up an exact node hash while preserving a tombstone at that key.
  /// Like `node_merkle`, the hash excludes the node's compressed path.
  pub(crate) fn node_merkle_or_tombstone(&self, key: &[u8]) -> MptValue<MerkleHash> {
    match self.node_at(key) {
      None => MptValue::None,
      Some(node) if node.value_as_slice().is_tombstone() => MptValue::TombStone,
      Some(node) => MptValue::Some(node.node_merkle()),
    }
  }

  fn node_at(&self, key: &[u8]) -> Option<&Node> {
    let mut node = self.root.as_ref();
    let mut key_remaining = key;

    loop {
      match walk::<access_mode::Read, _>(key_remaining, &node.compressed_path, node) {
        WalkStop::Arrived => return Some(node),
        WalkStop::PathDiverted { .. } | WalkStop::ChildNotFound { .. } => {
          return None;
        }
        WalkStop::Descent {
          key_remaining: remaining,
          child_node,
          ..
        } => {
          node = child_node.as_ref();
          key_remaining = remaining;
        }
      }
    }
  }

  #[cfg(test)]
  pub(crate) fn proof(&self, key: &[u8]) -> TrieProof {
    if self.merkle_root() == MERKLE_NULL_NODE {
      return TrieProof::default();
    }

    let mut proof_nodes = Vec::new();
    let mut node = self.root.as_ref();
    let mut key_remaining = key;
    let mut path_without_first_nibble = false;

    loop {
      let stop = walk::<access_mode::Read, _>(key_remaining, &node.compressed_path, node);

      proof_nodes.push(node.proof_node(path_without_first_nibble));

      match stop {
        WalkStop::Arrived | WalkStop::PathDiverted { .. } | WalkStop::ChildNotFound { .. } => break,
        WalkStop::Descent {
          key_remaining: remaining,
          child_node,
          ..
        } => {
          path_without_first_nibble =
            CompressedPathRaw::has_second_nibble(node.compressed_path.path_mask());
          node = child_node.as_ref();
          key_remaining = remaining;
        }
      }
    }
    TrieProof::new(proof_nodes).expect("nodes collected from an MPT path form a valid proof")
  }

  pub(crate) fn iter(&self) -> MptIterator<'_> {
    MptIterator::from_subtree(&self.root, Default::default())
  }

  pub(crate) fn iter_prefix(&self, prefix: &[u8]) -> MptIterator<'_> {
    let mut node = self.root.as_ref();
    let mut path = CompressedPathRaw::default();
    let mut key_remaining = prefix;

    loop {
      match walk::<access_mode::Write, _>(key_remaining, &node.compressed_path, node) {
        WalkStop::Arrived
        | WalkStop::PathDiverted {
          key_child_index: None,
          ..
        } => return MptIterator::from_subtree(node, path),
        WalkStop::PathDiverted { .. } | WalkStop::ChildNotFound { .. } => {
          return MptIterator {
            pending: Vec::new(),
          };
        }
        WalkStop::Descent {
          child_index,
          child_node,
          key_remaining: remaining,
        } => {
          path = CompressedPathRaw::join_connected_paths(
            &path,
            child_index,
            &child_node.compressed_path,
          );
          node = child_node.as_ref();
          key_remaining = remaining;
        }
      }
    }
  }
}

/// Ordered physical entries; reconstructed keys are owned and values borrow the trie.
pub(crate) struct MptIterator<'a> {
  pending: Vec<(&'a Node, CompressedPathRaw)>,
}

impl<'a> MptIterator<'a> {
  fn from_subtree(node: &'a Node, path: CompressedPathRaw) -> Self {
    Self {
      pending: vec![(node, path)],
    }
  }
}

impl<'a> Iterator for MptIterator<'a> {
  type Item = (Vec<u8>, MptValue<&'a [u8]>);

  fn next(&mut self) -> Option<Self::Item> {
    while let Some((node, path)) = self.pending.pop() {
      for child in node.children.iter().rev() {
        let child_path = CompressedPathRaw::join_connected_paths(
          &path,
          child.child_index,
          &child.node.compressed_path,
        );
        self.pending.push((&child.node, child_path));
      }

      if node.value.is_some() {
        return Some((path.path_slice().to_vec(), node.value_as_slice()));
      }
    }
    None
  }
}

fn insert_value(node: &Arc<Node>, key: &[u8], value: Arc<[u8]>) -> Arc<Node> {
  match walk::<access_mode::Write, _>(key, &node.compressed_path, node.as_ref()) {
    WalkStop::Arrived => {
      if node.value.as_deref() == Some(value.as_ref()) {
        return Arc::clone(node);
      }
      Arc::new(Node::new(
        node.compressed_path.clone(),
        Some(value),
        node.children.clone(),
      ))
    }
    WalkStop::ChildNotFound {
      child_index,
      key_remaining,
    } => {
      let child = Arc::new(Node::new(key_remaining.into(), Some(value), Box::default()));
      node.with_child(child_index, child)
    }
    WalkStop::Descent {
      key_remaining,
      child_index,
      child_node,
    } => {
      let child = insert_value(child_node, key_remaining, value);
      if Arc::ptr_eq(child_node, &child) {
        Arc::clone(node)
      } else {
        node.with_child(child_index, child)
      }
    }
    WalkStop::PathDiverted {
      key_child_index,
      key_remaining,
      matched_path,
      unmatched_child_index,
      unmatched_path_remaining,
    } => {
      let old_child = Arc::new(Node::new(
        unmatched_path_remaining,
        node.value.clone(),
        node.children.clone(),
      ));
      let mut children = vec![ChildLink {
        child_index: unmatched_child_index,
        node: old_child,
      }];
      let parent_value = match key_child_index {
        None => Some(value),
        Some(child_index) => {
          children.push(ChildLink {
            child_index,
            node: Arc::new(Node::new(key_remaining.into(), Some(value), Box::default())),
          });
          children.sort_unstable_by_key(|link| link.child_index);
          None
        }
      };
      Arc::new(Node::new(
        matched_path,
        parent_value,
        children.into_boxed_slice(),
      ))
    }
  }
}

fn remove_value(node: &Arc<Node>, key: &[u8], is_root: bool) -> Option<Arc<Node>> {
  let children = match walk::<access_mode::Read, _>(key, &node.compressed_path, node.as_ref()) {
    WalkStop::Arrived => {
      if node.value.is_none() {
        return Some(Arc::clone(node));
      }
      return normalize_node(
        node.compressed_path.clone(),
        None,
        node.children.clone(),
        is_root,
      );
    }
    WalkStop::PathDiverted { .. } | WalkStop::ChildNotFound { .. } => {
      return Some(Arc::clone(node));
    }
    WalkStop::Descent {
      key_remaining,
      child_index,
      child_node,
    } => {
      let child = remove_value(child_node, key_remaining, false);
      if child
        .as_ref()
        .is_some_and(|child| Arc::ptr_eq(child_node, child))
      {
        return Some(Arc::clone(node));
      }

      let mut children = node.children.to_vec();
      let index = children
        .binary_search_by_key(&child_index, |link| link.child_index)
        .expect("a descended child must exist in the node's child links");
      match child {
        Some(child) => children[index].node = child,
        None => {
          children.remove(index);
        }
      }
      children.into_boxed_slice()
    }
  };
  normalize_node(
    node.compressed_path.clone(),
    node.value.clone(),
    children,
    is_root,
  )
}

fn normalize_node(
  path: CompressedPathRaw,
  value: Option<Arc<[u8]>>,
  children: Box<[ChildLink]>,
  is_root: bool,
) -> Option<Arc<Node>> {
  if !is_root && value.is_none() {
    match children.as_ref() {
      [] => return None,
      [child] => {
        let path = CompressedPathRaw::join_connected_paths(
          &path,
          child.child_index,
          &child.node.compressed_path,
        );
        return Some(Arc::new(Node::new(
          path,
          child.node.value.clone(),
          child.node.children.clone(),
        )));
      }
      _ => {}
    }
  }
  Some(Arc::new(Node::new(path, value, children)))
}

fn index_key_byte_len(value_count: usize) -> usize {
  let mut max_index = match value_count {
    0 => return 0,
    1 => return 1,
    _ => value_count - 1,
  };

  let mut byte_len = 0;

  while max_index != 0 {
    byte_len += 1;
    max_index >>= 8;
  }

  byte_len
}

/// Computes the Conflux MPT commitment for a complete ordered list.
///
/// Values are keyed by their zero-based positions using the minimum
/// fixed-width big-endian encoding required for the whole list.
pub(crate) fn indexed_mpt_root<'a>(values: impl ExactSizeIterator<Item = &'a [u8]>) -> MerkleHash {
  let value_count = values.len();

  if value_count == 0 {
    return MERKLE_NULL_NODE;
  }

  let key_byte_len = index_key_byte_len(value_count);
  let mut key_bytes = Vec::with_capacity(value_count * key_byte_len);

  for index in 0..value_count {
    let big_endian_bytes = index.to_be_bytes();
    let key_start = big_endian_bytes.len() - key_byte_len;
    key_bytes.extend_from_slice(&big_endian_bytes[key_start..]);
  }

  let mpt = Mpt::build(
    key_bytes
      .chunks_exact(key_byte_len)
      .zip(values)
      .map(|(key, value)| MptEntry { key, value }),
  );

  // Conflux list commitments omit an explicit root whose only child is zero.
  if let [only_child] = mpt.root.children.as_ref() {
    assert_eq!(
      only_child.child_index, 0,
      "an indexed MPT's only root child must have index zero",
    );

    return only_child.node.merkle;
  }

  mpt.merkle_root()
}

/// Builds from the complete ordered range independently of incremental updates.
fn build_node(entries: &[MptEntry<'_>], path_start: usize, is_root: bool) -> Arc<Node> {
  let path_end = if is_root {
    path_start
  } else {
    common_nibble_prefix_end(entries[0].key, entries[entries.len() - 1].key, path_start)
  };

  let compressed_path = if is_root {
    CompressedPathRaw::default()
  } else {
    compressed_path_from_key(entries[0].key, path_start..path_end)
  };

  let mut next_entry = 0;
  let node_value = if nibble_len(entries[0].key) == path_end {
    next_entry = 1;
    Some(Arc::<[u8]>::from(entries[0].value))
  } else {
    None
  };

  let mut child_links = Vec::new();

  while next_entry < entries.len() {
    let group_start = next_entry;
    let child_index = nibble_at(entries[group_start].key, path_end);

    next_entry += 1;
    while next_entry < entries.len() && nibble_at(entries[next_entry].key, path_end) == child_index
    {
      next_entry += 1;
    }

    child_links.push(ChildLink {
      child_index,
      node: build_node(&entries[group_start..next_entry], path_end + 1, false),
    });
  }

  Arc::new(Node::new(
    compressed_path,
    node_value,
    child_links.into_boxed_slice(),
  ))
}

#[cfg(test)]
mod tests {
  use super::*;
  use hex_literal::hex;

  fn masked_leaf(raw_path: u8) -> Arc<Node> {
    const VALUE: &[u8] = &[0xaa];

    let compressed_path =
      CompressedPathRaw::new(&[raw_path], CompressedPathRaw::first_nibble_mask());
    Arc::new(Node::new(
      compressed_path,
      Some(VALUE.into()),
      Box::default(),
    ))
  }

  #[test]
  fn nodes_preserve_distinct_paths_with_the_same_merkle_hash() {
    let first_leaf = masked_leaf(0x10);
    let second_leaf = masked_leaf(0x20);

    assert_eq!(first_leaf.merkle, second_leaf.merkle);
    assert_eq!(first_leaf.compressed_path.path_slice(), &[0x10]);
    assert_eq!(second_leaf.compressed_path.path_slice(), &[0x20]);
    assert!(!Arc::ptr_eq(&first_leaf, &second_leaf));
  }

  #[test]
  fn compressed_paths_preserve_nibble_boundaries() {
    let cases = [
      (0..4, &[0x12, 0x34][..], 0x00, 4),
      (1..4, &[0x12, 0x34][..], 0x0f, 3),
      (0..3, &[0x12, 0x30][..], 0xf0, 3),
      (1..3, &[0x12, 0x30][..], 0xff, 2),
      (1..1, &[0x10][..], 0xff, 0),
      (2..2, &[][..], 0x00, 0),
    ];

    for (range, expected_bytes, expected_mask, expected_steps) in cases {
      let path = compressed_path_from_key(&[0x12, 0x34], range);

      assert_eq!(path.path_slice(), expected_bytes);
      assert_eq!(path.path_mask(), expected_mask);
      assert_eq!(path.path_steps(), expected_steps);
    }
  }

  #[test]
  fn builder_matches_conflux_root_read_and_proof_fixtures() {
    let empty = Mpt::build(std::iter::empty::<MptEntry<'static>>());
    assert_eq!(empty.merkle_root(), MERKLE_NULL_NODE);

    let value_key = [0x12, 0x30];
    let value = [0xaa];
    let tombstone_key = [0x12, 0x40];
    let tombstone: &[u8] = &[];

    let expected = MerkleHash::from(hex!(
      "47d1332d15c79e86487b687395ef41e36cf860597d691e4628b7db37ddf6e6eb"
    ));

    let mpt = Mpt::build([
      MptEntry {
        key: &value_key,
        value: &value,
      },
      MptEntry {
        key: &tombstone_key,
        value: tombstone,
      },
    ]);

    assert_eq!(mpt.merkle_root(), expected);
    assert_eq!(mpt.get(&[0x12, 0x30]), MptValue::Some(&[0xaa][..]));
    assert_eq!(mpt.get(&[0x12, 0x40]), MptValue::TombStone);
    assert_eq!(mpt.get(&[0x12, 0x50]), MptValue::None);
    assert_eq!(mpt.get(&[0x13, 0x30]), MptValue::None);

    let empty_proof = empty.proof(&[0x00]);
    assert!(empty_proof.is_valid_kv(&[0x00], None, &MERKLE_NULL_NODE,));

    let value_proof = mpt.proof(&[0x12, 0x30]);
    assert_eq!(value_proof.get_merkle_root(), &expected);
    assert!(value_proof.is_valid_kv(&[0x12, 0x30], Some(&[0xaa]), &expected,));

    let tombstone_proof = mpt.proof(&[0x12, 0x40]);
    assert!(tombstone_proof.is_valid_node_merkle(&[0x12, 0x40], &MptValue::TombStone, &expected,));

    let missing_proof = mpt.proof(&[0x12, 0x50]);
    assert!(missing_proof.is_valid_kv(&[0x12, 0x50], None, &expected,));
  }

  #[test]
  fn indexed_mpt_root_matches_protocol_boundaries() {
    assert_eq!(
      indexed_mpt_root(std::iter::empty::<&[u8]>()),
      MERKLE_NULL_NODE,
    );
    assert_eq!(index_key_byte_len(256), 1);
    assert_eq!(index_key_byte_len(257), 2);

    // Conflux general_2 fixture containing 17 transactions.
    let transaction_hashes = hex!(
      "7767986b6835cfc530cab984b89d331d9ab0b0758ee7287f8b8b6f52f0c7470b"
      "3e2846dc2c2795a43716b46c5ea38e597ea4ee095b2b4adc7e0b51fc1ff1d5ce"
      "fb8cffa9232edbb1130e80e29675d7da8dc4993a1b4c2503c02d67746eabefe3"
      "3fed13ee913d83344c1b178dbf7531461919e3e2a4db1cd8416322e7eecc3d4f"
      "c3fcb49723e58b78f3f842ac0c7eb80b11c2eb3563dbb46b271d6ef1dc6e9179"
      "d48711163ae50de225dbd9f5fdf61f9b85d85b100b2560f01432127b7201c0df"
      "fad51b86c72bec2208086a059bb99d07599e3ec76c984933fabdf329fa2e8ff6"
      "3f89b1e16bf54640c341a81cc6703eac6ec34899876ddb9953c7f4760a07796b"
      "d98e01f94c0c51829508b7e4c7f1a3bd01c9301a5e1128f15b25cdaa26d70eae"
      "6e883e1ca7b0d4fc1af64e9a3a54cabb4396cb7849675c92f4b5250635764daf"
      "abf1fc8f37bb8ab9ae430a7d5b905c5ec3acb9ce8d49d73755a8b39553b19b3d"
      "f488b6681a8ddb8e3656f8310b4ca4798a212747e6dbdb306de516752bff8e35"
      "c5476cd30d1a9ce9ceee328605ef2ee05e54a2fbe42305aee6aeb46ebffed849"
      "32d224dd711caa94631f53c7c3177408ecb0809c6bb4ab5b6cee81dcc4792d51"
      "83e991d743a755020e798c343c61467528e29a9f1b5e21c2902cac550ac5f392"
      "35931bf46108b6ba81a88ba7290eb9bb2d5f7b3c5d3acca718abc8e5852edbb0"
      "76eca5387d51b01f4a0a1d5b9f8fbd2b0eb5b6531b24814b684e34e19cf727ee"
    );

    assert_eq!(
      indexed_mpt_root(transaction_hashes.chunks_exact(32)),
      MerkleHash::from(hex!(
        "afe85264b77b1f814769930ed608a8d47fdd2f8e42496f8284d3ebf6582bccd8"
      )),
    );
  }

  #[test]
  fn indexed_mpt_root_matches_genesis_commitments() {
    // Conflux general_2 Genesis transaction hashes.
    let transaction_hashes = hex!(
      "a73d49355986057ca810cb256da2c0a4207a0ad35dcc52bda0fc8748771d369b"
      "11f844dfca244d2b98b626d730c2d62cfe01dd04dd51b3db2448be7bb18b7ed3"
      "dfd085f9771f9497a003a95be530e11cc596e131d1ec9256992ccf9995363015"
      "31d27116ac2721bee930e607a72a8874929eea60d3f7ab28ce809e6c169f8a3a"
      "d1162c03ee724ce6d3fb2165082fb2afbc48b9063ec03333efc1ffd74e320ac9"
      "8e15cd6668803852ed817dc78eabcdef01a6cdbd03549e8c4856ae77510ce258"
      "803b6fec1cfc3532b89c4d6d1476cbd988fcb5487be0e52230aaa8a2fe7bd10b"
      "488133658a149f00eef17650c16c91aaf98cd15ccb17be201839b727c306dbea"
    );

    assert_eq!(
      indexed_mpt_root(transaction_hashes.chunks_exact(32)),
      MerkleHash::from(hex!(
        "8208dfdbb409f7a3e41386a8eaaa6412ad4df158fc04a09b499c1a004b53d469"
      )),
    );

    let empty_block_receipt_root = indexed_mpt_root(std::iter::empty::<&[u8]>());
    let empty_block_receipt_root_bytes: &[u8] = empty_block_receipt_root.as_bytes();

    assert_eq!(
      indexed_mpt_root(std::iter::once(empty_block_receipt_root_bytes)),
      MerkleHash::from(hex!(
        "09f8709ea9f344a810811a373b30861568f5686e649d6177fd92ea2db7477508"
      )),
    );
  }
}
