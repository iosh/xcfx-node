//! Fee-history range validation and Core fee-history reads within the fixed prefix.

use std::num::NonZeroU64;

use cfx_rpc_cfx_types::EpochNumber;
use cfx_types::U256;
use primitives::block::BlockHeight;

use crate::fee_history::{FeeHistoryBlock, FeeHistoryRange, RewardPercentiles};

use super::{ForkReadError, RemoteReader};

/// Validates remote fee-history columns and discards the trailing next-block base fee,
/// which may belong to a remote future block outside the fixed fork prefix.
pub(super) fn build_fee_history_range(
  block_count: NonZeroU64,
  newest_height: BlockHeight,
  reward_percentiles: &RewardPercentiles,
  oldest_height: u64,
  base_fee_per_gas: Vec<U256>,
  gas_used_ratio: Vec<f64>,
  reward: Vec<Vec<U256>>,
) -> Result<FeeHistoryRange, ForkReadError> {
  let requested_oldest = newest_height.saturating_sub(block_count.get() - 1);
  if oldest_height < requested_oldest || oldest_height > newest_height {
    return Err(ForkReadError::InvalidResponse("fee history range"));
  }
  let count = (newest_height - oldest_height)
    .checked_add(1)
    .and_then(|count| usize::try_from(count).ok())
    .ok_or(ForkReadError::InvalidResponse("fee history range"))?;
  if Some(base_fee_per_gas.len()) != count.checked_add(1)
    || gas_used_ratio.len() != count
    || reward.len() != count
    || gas_used_ratio
      .iter()
      .any(|ratio| !ratio.is_finite() || *ratio < 0.0)
    || reward
      .iter()
      .any(|rewards| rewards.len() != reward_percentiles.as_slice().len())
  {
    return Err(ForkReadError::InvalidResponse("fee history columns"));
  }
  let blocks = base_fee_per_gas
    .into_iter()
    .take(count)
    .zip(gas_used_ratio)
    .zip(reward)
    .map(|((base_fee, gas_used_ratio), rewards)| {
      FeeHistoryBlock::new(base_fee, gas_used_ratio, rewards)
    })
    .collect();
  Ok(FeeHistoryRange::new(oldest_height, blocks))
}

impl RemoteReader {
  pub(super) async fn fetch_core_fee_history(
    &self,
    block_count: NonZeroU64,
    newest_height: BlockHeight,
    reward_percentiles: &RewardPercentiles,
  ) -> Result<FeeHistoryRange, ForkReadError> {
    // Core accepts an epoch number, so the surrounding base checks bind this read.
    let response = self
      .rpc
      .core()
      .cfx_fee_history(
        block_count.get().into(),
        EpochNumber::Num(newest_height.into()),
        reward_percentiles.as_slice(),
      )
      .await?;

    build_fee_history_range(
      block_count,
      newest_height,
      reward_percentiles,
      response.oldest_epoch.as_u64(),
      response.base_fee_per_gas,
      response.gas_used_ratio,
      response.reward,
    )
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn build_fee_history_range_drops_next_base_fee_and_rejects_malformed_columns() {
    let percentiles = RewardPercentiles::new(vec![25.0, 75.0]).unwrap();
    let count = NonZeroU64::new(2).unwrap();

    let range = build_fee_history_range(
      count,
      10,
      &percentiles,
      9,
      vec![U256::from(1), U256::from(2), U256::from(99)],
      vec![0.25, 0.5],
      vec![
        vec![U256::from(10), U256::from(20)],
        vec![U256::from(30), U256::from(40)],
      ],
    )
    .unwrap();
    assert_eq!(range.newest_height(), 10);
    assert_eq!(range.blocks().len(), 2);

    // Out-of-bounds oldest_height, non-finite ratio, and wrong percentile count must fail.
    assert!(matches!(
      build_fee_history_range(
        count,
        10,
        &percentiles,
        8,
        vec![U256::one(); 4],
        vec![0.0; 3],
        vec![vec![U256::zero(); 2]; 3],
      ),
      Err(ForkReadError::InvalidResponse(_))
    ));
    assert!(matches!(
      build_fee_history_range(
        count,
        10,
        &percentiles,
        10,
        vec![U256::one(); 2],
        vec![f64::NAN],
        vec![vec![U256::zero(); 2]],
      ),
      Err(ForkReadError::InvalidResponse(_))
    ));
    assert!(matches!(
      build_fee_history_range(
        count,
        10,
        &percentiles,
        10,
        vec![U256::one(); 2],
        vec![0.5],
        vec![vec![U256::zero()]],
      ),
      Err(ForkReadError::InvalidResponse(_))
    ));
    assert!(matches!(
      build_fee_history_range(
        NonZeroU64::MAX,
        u64::MAX,
        &percentiles,
        0,
        vec![],
        vec![],
        vec![],
      ),
      Err(ForkReadError::InvalidResponse(_))
    ));
  }
}
