//! In-memory Conflux MPT construction, batch updates, and structural diffs.

use std::{cmp::Ordering, ops::Range, sync::Arc};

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

fn path_nibble_at(path: &CompressedPathRaw, path_start: usize, offset: usize) -> u8 {
  let base = usize::from(!path_start.is_multiple_of(2));
  nibble_at(path.path_slice(), base + offset)
}

fn slice_compressed_path(
  path: &CompressedPathRaw,
  path_start: usize,
  range: Range<usize>,
) -> CompressedPathRaw {
  let base = usize::from(!path_start.is_multiple_of(2));
  compressed_path_from_key(path.path_slice(), (base + range.start)..(base + range.end))
}

fn same_value(left: &Option<Arc<[u8]>>, right: &Option<Arc<[u8]>>) -> bool {
  match (left, right) {
    (None, None) => true,
    (Some(left), Some(right)) => Arc::ptr_eq(left, right) || left.as_ref() == right.as_ref(),
    _ => false,
  }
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
  /// Builds an immutable MPT from strictly ascending, unique physical keys.
  pub(crate) fn from_sorted_entries<'a>(entries: impl IntoIterator<Item = MptEntry<'a>>) -> Self {
    let ordered_entries = entries.into_iter().collect::<Vec<_>>();
    debug_assert!(
      ordered_entries
        .windows(2)
        .all(|pair| pair[0].key < pair[1].key),
      "MPT construction requires strictly ascending unique keys",
    );

    let root = if ordered_entries.is_empty() {
      Node::empty_root()
    } else {
      build_node(&ordered_entries, 0, true)
    };

    Self { root }
  }

  /// Applies physical changes as one batch without modifying this version.
  ///
  /// `None` removes the key; `Some(empty)` stores a tombstone. Duplicate keys
  /// keep the last change in iteration order. Each affected node is rebuilt and
  /// hashed once while untouched subtrees and values stay shared.
  pub(crate) fn apply<V: Into<Arc<[u8]>>>(
    &self,
    changes: impl IntoIterator<Item = (Vec<u8>, Option<V>)>,
  ) -> Self {
    let mut ordered = changes
      .into_iter()
      .map(|(key, value)| (key, value.map(Into::into)))
      .collect::<Vec<_>>();
    if ordered.is_empty() {
      return self.clone();
    }

    ordered.sort_by(|left, right| left.0.cmp(&right.0));
    dedup_keep_last(&mut ordered);

    let root = apply_batch(&self.root, 0, &ordered, true)
      .expect("physical deletion always preserves the explicit MPT root");
    Self { root }
  }

  /// Computes ordered physical differences from `self` to `next`, skipping
  /// structurally shared subtrees in O(1) via `Arc::ptr_eq`.
  pub(crate) fn diff<'a>(&'a self, next: &'a Self) -> Vec<(Vec<u8>, MptValue<&'a [u8]>)> {
    if Arc::ptr_eq(&self.root, &next.root) {
      return Vec::new();
    }

    let mut changes = Vec::new();
    diff_aligned_nodes(
      &self.root,
      &next.root,
      CompressedPathRaw::default(),
      &mut changes,
    );
    changes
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

  /// Iterates ordered physical entries while sharing stored `Arc<[u8]>` values without copying.
  pub(crate) fn iter_shared(&self) -> impl Iterator<Item = (Vec<u8>, MptValue<Arc<[u8]>>)> + '_ {
    let mut iter = self.iter();
    std::iter::from_fn(move || {
      iter.next_entry().map(|(key, value)| {
        let value = if value.is_empty() {
          MptValue::TombStone
        } else {
          MptValue::Some(Arc::clone(value))
        };
        (key, value)
      })
    })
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

  fn next_entry(&mut self) -> Option<(Vec<u8>, &'a Arc<[u8]>)> {
    while let Some((node, path)) = self.pending.pop() {
      for child in node.children.iter().rev() {
        let child_path = CompressedPathRaw::join_connected_paths(
          &path,
          child.child_index,
          &child.node.compressed_path,
        );
        self.pending.push((&child.node, child_path));
      }

      if let Some(value) = &node.value {
        return Some((path.path_slice().to_vec(), value));
      }
    }
    None
  }
}

impl<'a> Iterator for MptIterator<'a> {
  type Item = (Vec<u8>, MptValue<&'a [u8]>);

  fn next(&mut self) -> Option<Self::Item> {
    self.next_entry().map(|(key, value)| {
      let value = match value.as_ref() {
        [] => MptValue::TombStone,
        bytes => MptValue::Some(bytes),
      };
      (key, value)
    })
  }
}

type BatchChange = (Vec<u8>, Option<Arc<[u8]>>);

fn dedup_keep_last(changes: &mut Vec<BatchChange>) {
  if changes.len() <= 1 {
    return;
  }

  let mut write = 0;
  for read in 1..changes.len() {
    if changes[write].0 == changes[read].0 {
      changes[write].1 = changes[read].1.take();
    } else {
      write += 1;
      if write != read {
        changes.swap(write, read);
      }
    }
  }
  changes.truncate(write + 1);
}

fn apply_batch(
  node: &Arc<Node>,
  path_start: usize,
  changes: &[BatchChange],
  is_root: bool,
) -> Option<Arc<Node>> {
  debug_assert!(!changes.is_empty());

  let steps = usize::from(node.compressed_path.path_steps());
  let mut common = 0;
  if !is_root {
    let first = &changes[0].0;
    let last = &changes[changes.len() - 1].0;
    let limit = steps
      .min(nibble_len(first) - path_start)
      .min(nibble_len(last) - path_start);
    while common < limit {
      let expected = path_nibble_at(&node.compressed_path, path_start, common);
      if nibble_at(first, path_start + common) != expected
        || nibble_at(last, path_start + common) != expected
      {
        break;
      }
      common += 1;
    }
  }

  if common == steps {
    return apply_at_branch(
      node,
      &node.compressed_path,
      &node.value,
      &node.children,
      path_start + steps,
      changes,
      is_root,
    );
  }

  let split = path_start + common;
  let old_child_index = path_nibble_at(&node.compressed_path, path_start, common);
  let matched_path = slice_compressed_path(&node.compressed_path, path_start, 0..common);

  let (value_change, mut next_change) = if nibble_len(&changes[0].0) == split {
    (Some(&changes[0].1), 1)
  } else {
    (None, 0)
  };
  let new_value = value_change.and_then(|value| value.clone());

  let mut children = Vec::new();
  let mut old_child_handled = false;
  let mut old_child_changed = false;

  while next_change < changes.len() {
    let group_start = next_change;
    let child_index = nibble_at(&changes[group_start].0, split);
    next_change += 1;
    while next_change < changes.len() && nibble_at(&changes[next_change].0, split) == child_index {
      next_change += 1;
    }
    let group = &changes[group_start..next_change];

    if !old_child_handled && child_index > old_child_index {
      let old_child = split_old_child(node, path_start, common, steps);
      children.push(ChildLink {
        child_index: old_child_index,
        node: old_child,
      });
      old_child_handled = true;
    }

    if child_index == old_child_index {
      old_child_handled = true;
      let old_child = split_old_child(node, path_start, common, steps);
      match apply_batch(&old_child, split + 1, group, false) {
        Some(updated) => {
          old_child_changed = !Arc::ptr_eq(&old_child, &updated);
          children.push(ChildLink {
            child_index,
            node: updated,
          });
        }
        None => {
          old_child_changed = true;
        }
      }
    } else if let Some(created) = build_from_changes(group, split + 1) {
      children.push(ChildLink {
        child_index,
        node: created,
      });
    }
  }

  if !old_child_handled {
    children.push(ChildLink {
      child_index: old_child_index,
      node: split_old_child(node, path_start, common, steps),
    });
  }

  if new_value.is_none() && !old_child_changed && children.len() == 1 {
    return Some(Arc::clone(node));
  }

  normalize_node(matched_path, new_value, children.into_boxed_slice(), false)
}

fn split_old_child(node: &Node, path_start: usize, common: usize, steps: usize) -> Arc<Node> {
  let remaining_path =
    slice_compressed_path(&node.compressed_path, path_start, (common + 1)..steps);
  Arc::new(Node::new(
    remaining_path,
    node.value.clone(),
    node.children.clone(),
  ))
}

fn apply_at_branch(
  original: &Arc<Node>,
  compressed_path: &CompressedPathRaw,
  current_value: &Option<Arc<[u8]>>,
  current_children: &[ChildLink],
  branch_pos: usize,
  changes: &[BatchChange],
  is_root: bool,
) -> Option<Arc<Node>> {
  let (next_value, value_changed, mut next_change) = if nibble_len(&changes[0].0) == branch_pos {
    let target = &changes[0].1;
    let changed = !same_value(current_value, target);
    let value = if changed {
      target.clone()
    } else {
      current_value.clone()
    };
    (value, changed, 1)
  } else {
    (current_value.clone(), false, 0)
  };

  let mut children = Vec::with_capacity(current_children.len());
  let mut children_changed = false;
  let mut existing_index = 0;

  while next_change < changes.len() {
    let group_start = next_change;
    let child_index = nibble_at(&changes[group_start].0, branch_pos);
    next_change += 1;
    while next_change < changes.len()
      && nibble_at(&changes[next_change].0, branch_pos) == child_index
    {
      next_change += 1;
    }
    let group = &changes[group_start..next_change];

    while existing_index < current_children.len()
      && current_children[existing_index].child_index < child_index
    {
      children.push(current_children[existing_index].clone());
      existing_index += 1;
    }

    if existing_index < current_children.len()
      && current_children[existing_index].child_index == child_index
    {
      let existing = &current_children[existing_index];
      existing_index += 1;
      match apply_batch(&existing.node, branch_pos + 1, group, false) {
        Some(updated) => {
          if !Arc::ptr_eq(&existing.node, &updated) {
            children_changed = true;
          }
          children.push(ChildLink {
            child_index,
            node: updated,
          });
        }
        None => {
          children_changed = true;
        }
      }
    } else if let Some(created) = build_from_changes(group, branch_pos + 1) {
      children_changed = true;
      children.push(ChildLink {
        child_index,
        node: created,
      });
    }
  }

  if existing_index < current_children.len() {
    children.extend_from_slice(&current_children[existing_index..]);
  }

  if !value_changed && !children_changed {
    return Some(Arc::clone(original));
  }

  normalize_node(
    compressed_path.clone(),
    next_value,
    children.into_boxed_slice(),
    is_root,
  )
}

fn build_from_changes(changes: &[BatchChange], path_start: usize) -> Option<Arc<Node>> {
  let present = changes
    .iter()
    .filter_map(|(key, value)| {
      value
        .as_ref()
        .map(|value| (key.as_slice(), Arc::clone(value)))
    })
    .collect::<Vec<_>>();
  if present.is_empty() {
    return None;
  }
  Some(build_node(&present, path_start, false))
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

fn diff_aligned_nodes<'a>(
  previous: &'a Arc<Node>,
  next: &'a Arc<Node>,
  path: CompressedPathRaw,
  out: &mut Vec<(Vec<u8>, MptValue<&'a [u8]>)>,
) {
  if Arc::ptr_eq(previous, next) {
    return;
  }

  if !same_value(&previous.value, &next.value) {
    out.push((path.path_slice().to_vec(), next.value_as_slice()));
  }

  let mut prev_index = 0;
  let mut next_index = 0;
  while prev_index < previous.children.len() || next_index < next.children.len() {
    let ordering = match (
      previous.children.get(prev_index),
      next.children.get(next_index),
    ) {
      (Some(prev_child), Some(next_child)) => prev_child.child_index.cmp(&next_child.child_index),
      (Some(_), None) => Ordering::Less,
      (None, Some(_)) => Ordering::Greater,
      (None, None) => break,
    };

    match ordering {
      Ordering::Less => {
        let prev_child = &previous.children[prev_index];
        prev_index += 1;
        let child_path = CompressedPathRaw::join_connected_paths(
          &path,
          prev_child.child_index,
          &prev_child.node.compressed_path,
        );
        for (key, _) in MptIterator::from_subtree(&prev_child.node, child_path) {
          out.push((key, MptValue::None));
        }
      }
      Ordering::Greater => {
        let next_child = &next.children[next_index];
        next_index += 1;
        let child_path = CompressedPathRaw::join_connected_paths(
          &path,
          next_child.child_index,
          &next_child.node.compressed_path,
        );
        out.extend(MptIterator::from_subtree(&next_child.node, child_path));
      }
      Ordering::Equal => {
        let prev_child = &previous.children[prev_index];
        let next_child = &next.children[next_index];
        prev_index += 1;
        next_index += 1;

        if Arc::ptr_eq(&prev_child.node, &next_child.node) {
          continue;
        }

        if prev_child.node.compressed_path == next_child.node.compressed_path {
          let child_path = CompressedPathRaw::join_connected_paths(
            &path,
            next_child.child_index,
            &next_child.node.compressed_path,
          );
          diff_aligned_nodes(&prev_child.node, &next_child.node, child_path, out);
        } else {
          let prev_path = CompressedPathRaw::join_connected_paths(
            &path,
            prev_child.child_index,
            &prev_child.node.compressed_path,
          );
          let next_path = CompressedPathRaw::join_connected_paths(
            &path,
            next_child.child_index,
            &next_child.node.compressed_path,
          );
          diff_subtrees(
            MptIterator::from_subtree(&prev_child.node, prev_path),
            MptIterator::from_subtree(&next_child.node, next_path),
            out,
          );
        }
      }
    }
  }
}

fn diff_subtrees<'a>(
  previous: MptIterator<'a>,
  next: MptIterator<'a>,
  out: &mut Vec<(Vec<u8>, MptValue<&'a [u8]>)>,
) {
  let mut previous = previous.peekable();
  for (key, value) in next {
    while let Some((removed, _)) = previous.next_if(|(old, _)| old < &key) {
      out.push((removed, MptValue::None));
    }
    match previous.next_if(|(old, _)| old == &key) {
      Some((_, old_value)) if old_value == value => {}
      _ => out.push((key, value)),
    }
  }
  out.extend(previous.map(|(key, _)| (key, MptValue::None)));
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

  let mpt = Mpt::from_sorted_entries(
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

trait SortedMptEntry {
  fn key(&self) -> &[u8];
  fn value_arc(&self) -> Arc<[u8]>;
}

impl SortedMptEntry for MptEntry<'_> {
  fn key(&self) -> &[u8] {
    self.key
  }

  fn value_arc(&self) -> Arc<[u8]> {
    Arc::<[u8]>::from(self.value)
  }
}

impl SortedMptEntry for (&[u8], Arc<[u8]>) {
  fn key(&self) -> &[u8] {
    self.0
  }

  fn value_arc(&self) -> Arc<[u8]> {
    Arc::clone(&self.1)
  }
}

/// Builds from a complete strictly ascending entry range.
fn build_node<E: SortedMptEntry>(entries: &[E], path_start: usize, is_root: bool) -> Arc<Node> {
  let path_end = if is_root {
    path_start
  } else {
    common_nibble_prefix_end(
      entries[0].key(),
      entries[entries.len() - 1].key(),
      path_start,
    )
  };

  let compressed_path = if is_root {
    CompressedPathRaw::default()
  } else {
    compressed_path_from_key(entries[0].key(), path_start..path_end)
  };

  let mut next_entry = 0;
  let node_value = if nibble_len(entries[0].key()) == path_end {
    next_entry = 1;
    Some(entries[0].value_arc())
  } else {
    None
  };

  let mut child_links = Vec::new();

  while next_entry < entries.len() {
    let group_start = next_entry;
    let child_index = nibble_at(entries[group_start].key(), path_end);

    next_entry += 1;
    while next_entry < entries.len()
      && nibble_at(entries[next_entry].key(), path_end) == child_index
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
  use std::collections::BTreeMap;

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
    let empty = Mpt::from_sorted_entries(std::iter::empty::<MptEntry<'static>>());
    assert_eq!(empty.merkle_root(), MERKLE_NULL_NODE);

    let value_key = [0x12, 0x30];
    let value = [0xaa];
    let tombstone_key = [0x12, 0x40];
    let tombstone: &[u8] = &[];

    let expected = MerkleHash::from(hex!(
      "47d1332d15c79e86487b687395ef41e36cf860597d691e4628b7db37ddf6e6eb"
    ));

    let mpt = Mpt::from_sorted_entries([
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
  fn batch_apply_and_diff_match_full_rebuild_across_splits_and_removals() {
    let mut model = BTreeMap::<Vec<u8>, Vec<u8>>::from([
      (vec![0x12, 0x34, 0x56], vec![0x01]),
      (vec![0x12, 0x34, 0x78], vec![0x02]),
      (vec![0x12, 0x39], vec![0x03]),
      (vec![0xaa, 0xbb, 0xcc, 0xdd], vec![0x04]),
      (vec![0xfe], vec![]),
    ]);
    let mut mpt = Mpt::from_sorted_entries(model.iter().map(|(key, value)| MptEntry {
      key: key.as_slice(),
      value: value.as_slice(),
    }));

    let batches: Vec<Vec<(Vec<u8>, Option<Vec<u8>>)>> = vec![
      // Split compressed paths at odd/even nibble boundaries, duplicate key keeps last,
      // and ignore deletions of missing keys.
      vec![
        (vec![0x12, 0x34], Some(vec![0x10])),
        (vec![0x12, 0x34, 0x57], Some(vec![0x11])),
        (vec![0x12, 0x34, 0x57], Some(vec![0x12])),
        (vec![0xaa, 0xbb], Some(vec![])),
        (vec![0xaa, 0xbd, 0x00], None),
        (vec![0x01], Some(vec![0x99])),
      ],
      // Overwrite values, convert to tombstone, and collapse branches via removal.
      vec![
        (vec![0x12, 0x34, 0x56], None),
        (vec![0x12, 0x34, 0x78], None),
        (vec![0x12, 0x39], Some(vec![])),
        (vec![0xaa, 0xbb, 0xcc, 0xdd], Some(vec![0x44])),
        (vec![0xfe], Some(vec![0xee])),
      ],
      // No-op batch preserves exact root pointer.
      vec![
        (vec![0xaa, 0xbb, 0xcc, 0xdd], Some(vec![0x44])),
        (vec![0x99, 0x99], None),
      ],
      // Empty out the entire trie back to MERKLE_NULL_NODE.
      vec![
        (vec![0x01], None),
        (vec![0x12, 0x34], None),
        (vec![0x12, 0x34, 0x57], None),
        (vec![0x12, 0x39], None),
        (vec![0xaa, 0xbb], None),
        (vec![0xaa, 0xbb, 0xcc, 0xdd], None),
        (vec![0xfe], None),
      ],
    ];

    for (batch_index, batch) in batches.into_iter().enumerate() {
      let previous_mpt = mpt.clone();
      let previous_model = model.clone();

      for (key, value) in &batch {
        match value {
          Some(value) => {
            model.insert(key.clone(), value.clone());
          }
          None => {
            model.remove(key);
          }
        }
      }

      mpt = mpt.apply(
        batch
          .into_iter()
          .map(|(key, value)| (key, value.map(Vec::into_boxed_slice))),
      );

      let rebuilt = Mpt::from_sorted_entries(model.iter().map(|(key, value)| MptEntry {
        key: key.as_slice(),
        value: value.as_slice(),
      }));
      assert_eq!(mpt.merkle_root(), rebuilt.merkle_root());
      if batch_index == 2 {
        assert!(Arc::ptr_eq(&previous_mpt.root, &mpt.root));
      }

      let mut expected_diff = Vec::new();
      diff_subtrees(previous_mpt.iter(), mpt.iter(), &mut expected_diff);
      assert_eq!(previous_mpt.diff(&mpt), expected_diff);
      if previous_model == model {
        assert!(expected_diff.is_empty());
      }
    }

    assert_eq!(mpt.merkle_root(), MERKLE_NULL_NODE);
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
