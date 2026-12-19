//! Prepares delayed local rewards and settles them into an unpublished epoch.

mod allocation;

use cfx_types::{Address, AddressSpaceUtil, AddressWithSpace, H256, U256, U512};
use cfx_vm_types::Spec;
use thiserror::Error;
use xcfx_state::State;

use crate::{
  block_producer::local_header_quality,
  chain::{BlockGraph, ChainHistory},
  execution::{DeferredStateValidity, EpochExecutionError},
};

pub(crate) const REWARD_EPOCH_DELAY: u64 = 12;
const ANTICONE_PENALTY_WINDOW: u64 = 10;

#[derive(Debug, Error)]
#[allow(clippy::enum_variant_names)]
pub(crate) enum RewardSettlementError {
  #[error("reward calculation exceeds the supported integer range")]
  AmountOverflow,

  #[error("reward balance overflow for {address:?}: current={current}, amount={amount}")]
  BalanceOverflow {
    address: AddressWithSpace,
    current: U256,
    amount: U256,
  },

  #[error("reward supply overflow: current={current}, amount={amount}")]
  SupplyOverflow { current: U256, amount: U256 },
}

/// Eligibility for both fee sharing and primary rewards. PoW quality is separate.
#[derive(Clone, Copy)]
enum RewardEligibility {
  Excluded,
  Eligible { anticone_difficulty: U512 },
}

struct RewardBlockInput {
  hash: H256,
  author: Address,
  quality: U256,
  eligibility: RewardEligibility,
  fees: Vec<(H256, U256)>,
}

struct RewardAllocationInput {
  difficulty: U256,
  penalty_ratio: u64,
  secondary: U256,
  blocks: Vec<RewardBlockInput>,
}

/// Delayed local reward inputs prepared for one unpublished epoch execution.
pub(crate) struct PendingRewardSettlement {
  allocation: RewardAllocationInput,
}

/// Settled reward amounts for one block, retained with the epoch that paid them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BlockReward {
  pub(crate) hash: H256,
  pub(crate) author: Address,
  pub(crate) total_reward: U256,
  pub(crate) base_reward: U256,
  pub(crate) tx_fee: U256,
}

/// Reward results settled during a paying epoch for the delayed epoch `height - 12`.
pub(crate) struct SettledEpochReward {
  blocks: Vec<BlockReward>,
}

impl SettledEpochReward {
  pub(crate) fn from_blocks(blocks: Vec<BlockReward>) -> Self {
    Self { blocks }
  }

  pub(crate) fn blocks(&self) -> &[BlockReward] {
    &self.blocks
  }
}

impl PendingRewardSettlement {
  /// Reads only local reward history on the candidate branch.
  /// The fixed origin is an execution anchor, not a remotely payable epoch.
  pub(crate) fn prepare(
    history: &ChainHistory,
    graph: &BlockGraph,
    execution_height: u64,
    penalty_ratio: u64,
  ) -> Result<Option<Self>, RewardSettlementError> {
    if execution_height <= REWARD_EPOCH_DELAY {
      return Ok(None);
    }
    let height = execution_height - REWARD_EPOCH_DELAY;
    if height <= history.epochs()[0].epoch_height() {
      return Ok(None);
    }
    let record = history
      .epoch_at_height(height)
      .expect("the candidate branch retains its payable local epoch");
    let artifacts = record
      .artifacts()
      .expect("a payable epoch has local receipts");
    let difficulty = *artifacts.pivot_runtime_block().header().difficulty();
    let cutoff_height = execution_height - (REWARD_EPOCH_DELAY - ANTICONE_PENALTY_WINDOW);
    let cutoff = history
      .epoch_at_height(cutoff_height)
      .expect("a payable local epoch has a local penalty cutoff");
    let mut secondary = U256::zero();
    let mut blocks = Vec::with_capacity(artifacts.ordered_blocks().len());

    for block in artifacts.ordered_blocks() {
      let runtime_block = block.runtime_block();
      let ancestor = graph.common_parent_ancestor(runtime_block.hash(), record.epoch_id());
      let ancestor_height = graph
        .parent_input(ancestor)
        .expect("a retained block has its parent ancestry")
        .height;
      let anchor = history
        .epoch_at_height(ancestor_height)
        .expect("the common parent ancestor belongs to the candidate pivot path");
      assert_eq!(
        anchor.epoch_id(),
        ancestor,
        "reward votes use the same pivot path"
      );
      // With blame zero, a side block's vote inherits the state validity of its LCA.
      let validity = if runtime_block.hash() == record.epoch_id() {
        record.deferred_state_validity()
      } else {
        anchor.deferred_state_validity()
      };
      let eligibility = if validity == DeferredStateValidity::Invalid {
        RewardEligibility::Excluded
      } else {
        let weight =
          graph.reward_anticone_difficulty(runtime_block.hash(), cutoff.epoch_id(), |hash| {
            history.is_in_epoch_prefix(hash, ancestor_height)
          });
        if weight / U512::from(difficulty) >= U512::from(penalty_ratio) {
          RewardEligibility::Excluded
        } else {
          RewardEligibility::Eligible {
            anticone_difficulty: weight,
          }
        }
      };
      let receipts = block
        .block_receipts()
        .expect("a payable block retains its receipts");
      secondary = secondary
        .checked_add(receipts.secondary_reward)
        .ok_or(RewardSettlementError::AmountOverflow)?;
      let fees = block
        .transaction_receipts()
        .map(|result| {
          let fee = result
            .receipt()
            .gas_fee
            .checked_sub(result.receipt().burnt_gas_fee.unwrap_or_default())
            .expect("a transaction cannot burn more than its charged fee");
          (result.transaction().hash(), fee)
        })
        .collect();
      blocks.push(RewardBlockInput {
        hash: runtime_block.hash(),
        author: *runtime_block.header().author(),
        quality: local_header_quality(runtime_block.header()),
        eligibility,
        fees,
      });
    }
    Ok(Some(Self {
      allocation: RewardAllocationInput {
        difficulty,
        penalty_ratio,
        secondary,
        blocks,
      },
    }))
  }

  /// Applies the settled rewards to an unpublished execution candidate.
  /// Callers must discard the candidate after any error.
  pub(crate) fn settle(
    self,
    state: &mut State<'_>,
    spec: &Spec,
  ) -> Result<SettledEpochReward, EpochExecutionError> {
    let distribution = allocation::distribute(&self.allocation, state.pow_base_reward())?;

    // Check aggregate author credits and net issuance before performing any writes.
    for (author, amount) in &distribution.credits {
      if amount.is_zero() || !spec.is_valid_address(author) {
        continue;
      }
      let address = author.with_native_space();
      let current = state.balance(&address)?;
      if current.checked_add(*amount).is_none() {
        return Err(
          RewardSettlementError::BalanceOverflow {
            address,
            current,
            amount: *amount,
          }
          .into(),
        );
      }
    }
    if distribution.issued >= distribution.burned {
      let amount = distribution.issued - distribution.burned;
      let current = state.total_issued_tokens();
      if current.checked_add(amount).is_none() {
        return Err(RewardSettlementError::SupplyOverflow { current, amount }.into());
      }
    }

    for (author, amount) in distribution.credits {
      if !amount.is_zero() && spec.is_valid_address(&author) {
        state.add_balance(&author.with_native_space(), &amount)?;
      }
    }
    if distribution.issued >= distribution.burned {
      state.add_total_issued(distribution.issued - distribution.burned);
    } else {
      state.sub_total_issued(distribution.burned - distribution.issued);
    }

    Ok(SettledEpochReward {
      blocks: distribution.blocks,
    })
  }
}
