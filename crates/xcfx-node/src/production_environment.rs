//! Owns checkpointable inputs for local block production.

mod time;
pub(crate) use time::{BlockTimestamp, ProductionTimeError, current_unix_timestamp};

use std::cmp::{max, min};

use cfx_executor::spec::CommonParams;
use cfx_parameters::{
  block::DEFAULT_TARGET_BLOCK_GAS_LIMIT, consensus_internal::ELASTICITY_MULTIPLIER,
  genesis::GENESIS_ACCOUNT_ADDRESS,
};
use cfx_types::{Address, U256};
use primitives::block::BlockHeight;
use thiserror::Error;

const DEFAULT_LOCAL_BLOCK_DIFFICULTY: u64 = 1;

/// Stable production settings used when constructing or resetting a Runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ProductionDefaults {
  author: Address,
  block_gas_target: u64,
  difficulty: U256,
}

impl Default for ProductionDefaults {
  fn default() -> Self {
    Self {
      author: GENESIS_ACCOUNT_ADDRESS,
      block_gas_target: DEFAULT_TARGET_BLOCK_GAS_LIMIT,
      difficulty: U256::from(DEFAULT_LOCAL_BLOCK_DIFFICULTY),
    }
  }
}

impl ProductionDefaults {
  pub(crate) const fn with_author(mut self, author: Address) -> Self {
    self.author = author;
    self
  }

  pub(crate) const fn with_block_gas_target(mut self, block_gas_target: u64) -> Self {
    self.block_gas_target = block_gas_target;
    self
  }

  pub(crate) fn build_environment(&self, reset_base_timestamp: u64) -> ProductionEnvironment {
    ProductionEnvironment {
      time_offset: time::offset_at_timestamp(reset_base_timestamp),
      next_block_timestamp: None,
      block_timestamp_interval: None,
      author: self.author,
      block_gas_target: self.block_gas_target,
      difficulty: self.difficulty,
    }
  }
}
/// Recoverable production state owned by `RuntimeState`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ProductionEnvironment {
  time_offset: i128,
  next_block_timestamp: Option<u64>,
  block_timestamp_interval: Option<u64>,
  author: Address,
  block_gas_target: u64,
  difficulty: U256,
}
/// Frozen Header inputs and the environment to publish if this candidate commits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PreparedProductionEnvironment {
  timestamp: u64,
  block_gas_limit: U256,
  next_environment: ProductionEnvironment,
}

impl PreparedProductionEnvironment {
  pub(crate) const fn timestamp(&self) -> u64 {
    self.timestamp
  }

  pub(crate) const fn author(&self) -> Address {
    self.next_environment.author
  }

  pub(crate) const fn block_gas_limit(&self) -> U256 {
    self.block_gas_limit
  }

  pub(crate) const fn difficulty(&self) -> U256 {
    self.next_environment.difficulty
  }

  pub(crate) const fn next_environment(&self) -> ProductionEnvironment {
    self.next_environment
  }
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("block difficulty must be non-zero")]
pub(crate) struct InvalidBlockDifficulty;

pub(crate) struct RestoredProductionEnvironment {
  pub(crate) time_offset: i128,
  pub(crate) next_block_timestamp: Option<u64>,
  pub(crate) block_timestamp_interval: Option<u64>,
  pub(crate) author: Address,
  pub(crate) block_gas_target: u64,
  pub(crate) difficulty: U256,
}

impl ProductionEnvironment {
  pub(crate) fn from_restored(
    input: RestoredProductionEnvironment,
  ) -> Result<Self, InvalidBlockDifficulty> {
    if input.difficulty.is_zero() {
      return Err(InvalidBlockDifficulty);
    }
    Ok(Self {
      time_offset: input.time_offset,
      next_block_timestamp: input.next_block_timestamp,
      block_timestamp_interval: input.block_timestamp_interval,
      author: input.author,
      block_gas_target: input.block_gas_target,
      difficulty: input.difficulty,
    })
  }

  pub(crate) const fn time_offset(&self) -> i128 {
    self.time_offset
  }

  pub(crate) const fn next_block_timestamp(&self) -> Option<u64> {
    self.next_block_timestamp
  }

  pub(crate) const fn block_timestamp_interval(&self) -> Option<u64> {
    self.block_timestamp_interval
  }

  pub(crate) const fn author(&self) -> Address {
    self.author
  }

  pub(crate) const fn block_gas_target(&self) -> u64 {
    self.block_gas_target
  }

  pub(crate) const fn difficulty(&self) -> U256 {
    self.difficulty
  }

  pub(crate) fn set_author(&mut self, author: Address) -> Address {
    self.author = author;
    author
  }

  pub(crate) fn set_block_gas_target(&mut self, block_gas_target: u64) -> u64 {
    self.block_gas_target = block_gas_target;
    block_gas_target
  }

  pub(crate) fn set_difficulty(
    &mut self,
    difficulty: U256,
  ) -> Result<U256, InvalidBlockDifficulty> {
    if difficulty.is_zero() {
      return Err(InvalidBlockDifficulty);
    }

    self.difficulty = difficulty;

    Ok(self.difficulty)
  }

  pub(crate) fn prepare_next_block(
    &self,
    parent_timestamp: u64,
    parent_gas_limit: U256,
    epoch_height: BlockHeight,
    params: &CommonParams,
  ) -> Result<PreparedProductionEnvironment, ProductionTimeError> {
    let (timestamp, next_environment) = self.prepare_timestamp(parent_timestamp)?;

    assert!(
      timestamp >= parent_timestamp,
      "prepared timestamp {timestamp} must not be lower than parent timestamp {parent_timestamp}",
    );

    let (gas_lower, gas_upper) = block_gas_limit_bounds(parent_gas_limit, epoch_height, params)
      .expect("the execution parent must have a representable gas limit range");

    let block_gas_target = U256::from(self.block_gas_target);

    let block_gas_target = if epoch_height >= params.transition_heights.cip1559 {
      block_gas_target * U256::from(ELASTICITY_MULTIPLIER as u64)
    } else {
      block_gas_target
    };

    let block_gas_limit = min(max(block_gas_target, gas_lower), gas_upper);

    Ok(PreparedProductionEnvironment {
      timestamp,
      block_gas_limit,
      next_environment,
    })
  }
}

/// Computes the child gas range, returning `None` on overflow in the adjustment.
pub(crate) fn block_gas_limit_bounds(
  parent_gas_limit: U256,
  epoch_height: BlockHeight,
  params: &CommonParams,
) -> Option<(U256, U256)> {
  let elasticity_multiplier = U256::from(ELASTICITY_MULTIPLIER as u64);

  let parent_gas_limit = if epoch_height == params.transition_heights.cip1559 {
    parent_gas_limit.checked_mul(elasticity_multiplier)?
  } else {
    parent_gas_limit
  };

  assert!(
    parent_gas_limit >= params.min_gas_limit,
    "parent gas limit {parent_gas_limit} must not be lower than minimum {}",
    params.min_gas_limit,
  );

  let divisor = params.gas_limit_bound_divisor;
  assert!(
    !divisor.is_zero(),
    "gas limit bound divisor must be non-zero"
  );

  let adjustment = parent_gas_limit / divisor;
  assert!(
    !adjustment.is_zero(),
    "parent gas limit {parent_gas_limit} must permit a non-zero bounded adjustment",
  );

  let gas_lower = max(
    parent_gas_limit
      .checked_sub(adjustment)
      .and_then(|limit| limit.checked_add(U256::one()))
      .expect("the lower block gas limit bound must fit U256"),
    params.min_gas_limit,
  );

  let gas_upper = parent_gas_limit.checked_add(adjustment)? - U256::one();

  Some((gas_lower, gas_upper))
}
