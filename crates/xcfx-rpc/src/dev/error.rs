use cfx_addr::Network;
use cfx_types::Space;
use serde_json::json;
use xcfx_node::{
  BlockPreparationError, MiningError, MiningOutcome, ResetError, RuntimeBlockProductionError,
  RuntimeTransactionError, StateControlError, StateControlPreparationError, StateError,
  reorg::{ReorgError, ReorgExecutionError},
};
use xcfx_state::balance::BalanceChangeError;

use crate::{
  error::{CheckedError, checked, fork_error, processing_error, state_access_error},
  protocol::RpcError,
};

pub(super) fn reorg_execution(
  error: CheckedError<ReorgExecutionError>,
  space: Space,
  network: Network,
) -> RpcError {
  checked(error, |error| match error {
    ReorgExecutionError::Request(error) => RpcError::from(&error),
    ReorgExecutionError::Reorg(error) => reorg(error, space, network),
  })
}

pub(super) fn checked_reorg(
  error: CheckedError<ReorgError>,
  space: Space,
  network: Network,
) -> RpcError {
  checked(error, |error| reorg(error, space, network))
}

pub(super) fn reorg(error: ReorgError, space: Space, network: Network) -> RpcError {
  let transaction = |error| match space {
    Space::Native => crate::core::transaction_error(error, network),
    Space::Ethereum => crate::espace::transaction_error(error),
  };
  match error {
    ReorgError::Transaction(error) => transaction(RuntimeTransactionError::Transaction(error)),
    ReorgError::Preparation(error) => transaction(error),
    ReorgError::Control(error) => state_control_preparation(error),
    ReorgError::State(error)
    | ReorgError::Production(RuntimeBlockProductionError::State(error))
    | ReorgError::Production(RuntimeBlockProductionError::Preparation(
      BlockPreparationError::State(error),
    )) => state_access_error(error, "Chain control state access failed"),
    ReorgError::Production(RuntimeBlockProductionError::Fork(error)) => fork_error(error),
    ReorgError::Production(RuntimeBlockProductionError::Preparation(
      BlockPreparationError::Time(error),
    ))
    | ReorgError::Time(error) => RpcError::invalid_params_message(error.to_string()),
    error @ (ReorgError::BlockNumberExhausted
    | ReorgError::Production(RuntimeBlockProductionError::Preparation(
      BlockPreparationError::PositionExhausted(_),
    ))
    | ReorgError::Production(RuntimeBlockProductionError::Reward(_))) => {
      RpcError::server_error(error.to_string())
    }
    error @ (ReorgError::Graph(_)
    | ReorgError::BelowReorgBoundary { .. }
    | ReorgError::LatestStateBelowReorgBoundary { .. }
    | ReorgError::InvalidDepth { .. }
    | ReorgError::InvalidBlockOffset { .. }
    | ReorgError::ConflictingTransactions { .. }
    | ReorgError::TransactionNotPacked(_)
    | ReorgError::TransactionNotExecuted(_)) => RpcError::invalid_params_message(error.to_string()),
  }
}

pub(super) fn reset(error: ResetError) -> RpcError {
  match error {
    ResetError::MissingForkEndpoints | ResetError::InvalidForkEndpoint { .. } => {
      RpcError::invalid_params_message(error.to_string())
    }
    ResetError::HttpClient(_) | ResetError::ForkLoad(_) => processing_error(&error.to_string()),
    ResetError::ForkInitialState(error) => fork_error(error),
    ResetError::ForkFunding(_)
    | ResetError::ForkTimestamp(_)
    | ResetError::UnsupportedConfiguration(_) => RpcError::server_error(error.to_string()),
  }
}

pub(super) fn state_control(error: CheckedError<StateControlError>) -> RpcError {
  checked(error, |error| match error {
    StateControlError::Validation(error) => RpcError::invalid_params_message(error.to_string()),
    StateControlError::Preparation(error) => state_control_preparation(error),
  })
}

pub(super) fn state_control_preparation(error: StateControlPreparationError) -> RpcError {
  match error {
    StateControlPreparationError::State(error) => {
      state_access_error(error, "State control preparation failed")
    }
    StateControlPreparationError::Balance(BalanceChangeError::State(error)) => {
      state_access_error(StateError::from(error), "State control preparation failed")
    }
    error @ StateControlPreparationError::Capacity { .. } => {
      RpcError::server_error(error.to_string())
    }
    error @ StateControlPreparationError::NonceBelowCommitted { .. } => {
      RpcError::invalid_params_message(error.to_string())
    }
    StateControlPreparationError::Balance(error) => {
      RpcError::invalid_params_message(error.to_string())
    }
  }
}

pub(super) fn mining_result(outcome: MiningOutcome) -> Result<(), RpcError> {
  match outcome {
    MiningOutcome::Complete => Ok(()),
    MiningOutcome::Interrupted { hashes, reason } => {
      let mut error = mining_error(&reason);
      error.data = Some(json!({"hashes": hashes}));
      Err(error)
    }
  }
}

fn mining_error(error: &MiningError) -> RpcError {
  match error {
    MiningError::Request(error) => RpcError::from(error),
    MiningError::Interval(_)
    | MiningError::Production(RuntimeBlockProductionError::Preparation(
      BlockPreparationError::Time(_),
    )) => RpcError::invalid_params(),
    MiningError::Production(_) => RpcError::server_error("Block production failed"),
  }
}
