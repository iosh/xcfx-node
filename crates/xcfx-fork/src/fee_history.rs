//! Fee-history samples and validated percentile requests shared by local and fork reads.

use std::{
  hash::{Hash, Hasher},
  sync::Arc,
};

use cfx_types::U256;
use thiserror::Error;

/// Finite, nondecreasing percentiles in the inclusive range from zero to one hundred.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RewardPercentiles(Arc<[f64]>);

#[derive(Debug, Error)]
#[error("reward percentiles must be finite, between 0 and 100, and in nondecreasing order")]
pub struct InvalidRewardPercentiles;

impl RewardPercentiles {
  pub fn new(mut values: Vec<f64>) -> Result<Self, InvalidRewardPercentiles> {
    if values
      .iter()
      .any(|value| !value.is_finite() || !(0.0..=100.0).contains(value))
      || values.windows(2).any(|pair| pair[0] > pair[1])
    {
      return Err(InvalidRewardPercentiles);
    }
    // Equal request keys must hash equally, including the two floating-point zeroes.
    for value in &mut values {
      if *value == 0.0 {
        *value = 0.0;
      }
    }
    Ok(Self(values.into()))
  }

  pub fn as_slice(&self) -> &[f64] {
    &self.0
  }
}

// Construction excludes NaN and canonicalizes signed zero.
impl Eq for RewardPercentiles {}

impl Hash for RewardPercentiles {
  fn hash<H: Hasher>(&self, state: &mut H) {
    self.0.len().hash(state);
    for value in self.0.iter() {
      value.to_bits().hash(state);
    }
  }
}

#[derive(Clone, Debug)]
pub struct FeeHistoryBlock {
  base_fee: U256,
  gas_used_ratio: f64,
  rewards: Vec<U256>,
}

impl FeeHistoryBlock {
  pub fn new(base_fee: U256, gas_used_ratio: f64, rewards: Vec<U256>) -> Self {
    Self {
      base_fee,
      gas_used_ratio,
      rewards,
    }
  }

  pub fn rewards(&self) -> &[U256] {
    &self.rewards
  }

  pub fn into_parts(self) -> (U256, f64, Vec<U256>) {
    (self.base_fee, self.gas_used_ratio, self.rewards)
  }
}

/// A nonempty, contiguous sequence of samples using one percentile request.
/// Positions are assigned by the range owner, rather than repeated in every row.
#[derive(Clone, Debug)]
pub struct FeeHistoryRange {
  oldest_height: u64,
  blocks: Vec<FeeHistoryBlock>,
}

impl FeeHistoryRange {
  pub fn new(oldest_height: u64, blocks: Vec<FeeHistoryBlock>) -> Self {
    assert!(
      !blocks.is_empty(),
      "a fee history range must contain at least one block"
    );
    Self {
      oldest_height,
      blocks,
    }
  }

  pub fn newest_height(&self) -> u64 {
    self
      .oldest_height
      .checked_add(self.blocks.len() as u64 - 1)
      .expect("a resolved fee history range must fit the epoch height range")
  }

  pub fn blocks(&self) -> &[FeeHistoryBlock] {
    &self.blocks
  }

  pub fn into_parts(self) -> (u64, Vec<FeeHistoryBlock>) {
    (self.oldest_height, self.blocks)
  }
}

/// A completed history has a price for the block after its last sample.
/// The absent range is the protocol's empty response.
#[derive(Debug, Default)]
pub struct FeeHistory {
  range: Option<(FeeHistoryRange, U256)>,
}

impl FeeHistory {
  pub fn new(range: FeeHistoryRange, next_base_fee: U256) -> Self {
    Self {
      range: Some((range, next_base_fee)),
    }
  }

  pub fn into_parts(self) -> Option<(FeeHistoryRange, U256)> {
    self.range
  }
}
