//! Initial startup balance allocations over an immutable state version.

use std::{collections::BTreeMap, sync::Arc};

use cfx_types::{AddressWithSpace, U256};
use xcfx_state::balance::{BalanceChangeError, burn_balance, mint_balance};

use super::state_version::{StateCandidate, StateVersion};

/// Sets startup balances without retaining control intents or changing other account fields.
/// Addresses are supplied by the signing-key registry; each address occurs once.
/// Failures discard the candidate and leave the parent version unchanged.
pub(crate) fn prepare_initial_balances(
  parent: Arc<StateVersion>,
  allocations: BTreeMap<AddressWithSpace, U256>,
) -> Result<Arc<StateVersion>, BalanceChangeError> {
  if allocations.is_empty() {
    return Ok(parent);
  }

  let mut candidate = StateCandidate::new(parent);
  let mut state = candidate.open_state_db()?;
  let mut balances = Vec::with_capacity(allocations.len());
  for (address, target) in allocations {
    balances.push((address, state.balance(&address)?, target));
  }

  // Burn first so a valid final supply cannot fail due to a temporary issuance peak.
  for (address, current, target) in &balances {
    if current > target {
      burn_balance(&mut state, address, *current - *target)?;
    }
  }
  for (address, current, target) in &balances {
    if target > current {
      mint_balance(&mut state, address, *target - *current)?;
    }
  }

  state.apply_changes_to_storage(None)?;
  drop(state);
  Ok(Arc::new(candidate.into_version()))
}
