//! Deterministic reward allocation over qualified blocks and fee occurrences.

use std::collections::{BTreeMap, BTreeSet};

use cfx_types::{Address, H256, U256, U512};

use super::{BlockReward, RewardAllocationInput, RewardEligibility, RewardSettlementError};

pub(super) struct Distribution {
  pub(super) blocks: Vec<BlockReward>,
  pub(super) credits: BTreeMap<Address, U256>,
  pub(super) issued: U256,
  pub(super) burned: U256,
}

#[derive(Default)]
struct FeeClaim {
  amount: U256,
  recipients: BTreeSet<H256>,
}

fn add(target: &mut U256, amount: U256) -> Result<(), RewardSettlementError> {
  *target = target
    .checked_add(amount)
    .ok_or(RewardSettlementError::AmountOverflow)?;
  Ok(())
}

fn multiply_and_floor(
  amount: U512,
  factor: U512,
  divisor: U512,
) -> Result<U512, RewardSettlementError> {
  let product = amount
    .checked_mul(factor)
    .ok_or(RewardSettlementError::AmountOverflow)?;
  Ok(product / divisor)
}

/// Input order determines output order; block hash determines fee remainders.
pub(super) fn distribute(
  epoch: &RewardAllocationInput,
  base_reward: U256,
) -> Result<Distribution, RewardSettlementError> {
  let mut by_block = BTreeMap::new();
  let mut claims = BTreeMap::<H256, FeeClaim>::new();
  let mut primary_total = U256::zero();

  for block in &epoch.blocks {
    let mut primary = U256::zero();
    if let RewardEligibility::Eligible {
      anticone_difficulty,
    } = block.eligibility
    {
      if block.quality >= epoch.difficulty && !base_reward.is_zero() {
        let amount = U512::from(base_reward);
        let difficulty = U512::from(epoch.difficulty);
        // Each difficulty division rounds independently, before the next scaling.
        let scaled = multiply_and_floor(amount, anticone_difficulty, difficulty)?;
        let squared = multiply_and_floor(scaled, anticone_difficulty, difficulty)?;
        let ratio = U512::from(epoch.penalty_ratio);
        let penalty = squared / (ratio * ratio);
        assert!(
          penalty < amount,
          "eligible blocks remain below the penalty threshold"
        );
        primary = U256::try_from(amount - penalty)
          .expect("a primary reward cannot exceed the supplied base reward");
      }
    }
    add(&mut primary_total, primary)?;
    let result = BlockReward {
      hash: block.hash,
      author: block.author,
      base_reward: primary,
      tx_fee: U256::zero(),
      total_reward: U256::zero(),
    };
    assert!(
      by_block.insert(block.hash, result).is_none(),
      "a rewarded epoch has unique block hashes"
    );

    for (hash, fee) in &block.fees {
      let claim = claims.entry(*hash).or_default();
      if !fee.is_zero() {
        assert!(
          claim.amount.is_zero(),
          "a transaction has only one charged execution"
        );
        claim.amount = *fee;
      }
      if matches!(block.eligibility, RewardEligibility::Eligible { .. }) {
        claim.recipients.insert(block.hash);
      }
    }
  }

  let mut burned = U256::zero();
  for claim in claims.into_values() {
    if claim.recipients.is_empty() {
      add(&mut burned, claim.amount)?;
      continue;
    }
    let count = U256::from(claim.recipients.len());
    let portion = claim.amount / count;
    let extra_count = claim.amount % count;
    for (position, hash) in claim.recipients.into_iter().enumerate() {
      let mut share = portion;
      if U256::from(position) < extra_count {
        share += U256::one();
      }
      let result = by_block
        .get_mut(&hash)
        .expect("fee recipients are rewarded epoch members");
      add(&mut result.tx_fee, share)?;
    }
  }

  let mut issued = U256::zero();
  let mut credits = BTreeMap::new();
  let mut blocks = Vec::with_capacity(epoch.blocks.len());
  for input in &epoch.blocks {
    let mut result = by_block
      .remove(&input.hash)
      .expect("each input has one reward result");
    let secondary = if result.base_reward.is_zero() {
      U256::zero()
    } else {
      let weighted = U512::from(result.base_reward) * U512::from(epoch.secondary);
      U256::try_from(weighted / U512::from(primary_total))
        .expect("a proportional secondary share cannot exceed the epoch total")
    };
    let mut minted = result.base_reward;
    add(&mut minted, secondary)?;
    add(&mut issued, minted)?;
    result.total_reward = minted;
    add(&mut result.total_reward, result.tx_fee)?;
    add(
      credits.entry(result.author).or_default(),
      result.total_reward,
    )?;
    blocks.push(result);
  }
  Ok(Distribution {
    blocks,
    credits,
    issued,
    burned,
  })
}
