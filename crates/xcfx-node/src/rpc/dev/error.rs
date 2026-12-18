use std::fmt;

use cfx_types::Space;
use serde_json::json;
use xcfx_state::balance::BalanceChangeError;

use crate::{
  node::{AccountControlError, ChainControlError, MiningError, MiningOutcome, ResetError},
  rpc::{error::state_access_error, protocol::RpcError},
  runtime::{
    BlockPreparationError, ReorgError, RuntimeBlockProductionError, RuntimeTransactionError,
  },
  state::StateError,
  state_overlay::StateControlPreparationError,
};

pub(super) fn chain_control(error: ChainControlError, space: Space) -> RpcError {
  let (error, network) = match error {
    ChainControlError::Network(error) => return invalid(error),
    ChainControlError::Request(error) => return RpcError::from(&error),
    ChainControlError::Operation { error, network } => (*error, network),
  };
  let transaction = |error| match space {
    Space::Native => crate::rpc::core::transaction_error(error, network),
    Space::Ethereum => crate::rpc::espace::transaction_error(error),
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
    ReorgError::Production(RuntimeBlockProductionError::Fork(error)) => {
      crate::rpc::error::fork_error(error)
    }
    ReorgError::Production(RuntimeBlockProductionError::Preparation(
      BlockPreparationError::Time(error),
    ))
    | ReorgError::Time(error) => invalid(error),
    error @ (ReorgError::BlockNumberExhausted
    | ReorgError::Production(RuntimeBlockProductionError::Preparation(
      BlockPreparationError::PositionExhausted(_),
    ))
    | ReorgError::Production(RuntimeBlockProductionError::Reward(_))) => RpcError {
      code: -32000,
      message: error.to_string(),
      data: None,
    },
    error @ (ReorgError::Graph(_)
    | ReorgError::BelowReorgBoundary { .. }
    | ReorgError::LatestStateBelowReorgBoundary { .. }
    | ReorgError::InvalidDepth { .. }
    | ReorgError::InvalidBlockOffset { .. }
    | ReorgError::ConflictingTransactions { .. }
    | ReorgError::TransactionNotPacked(_)
    | ReorgError::TransactionNotExecuted(_)) => invalid(error),
  }
}

pub(super) fn invalid(error: impl fmt::Display) -> RpcError {
  RpcError {
    code: -32602,
    message: error.to_string(),
    data: None,
  }
}

pub(super) fn reset(error: ResetError) -> RpcError {
  match error {
    ResetError::MissingForkEndpoints => invalid(error),
    ResetError::HttpClient(_) | ResetError::ForkLoad(_) => RpcError {
      code: -32016,
      message: error.to_string(),
      data: None,
    },
    ResetError::ForkInitialState(error) => crate::rpc::error::fork_error(error),
    ResetError::ForkFunding(_)
    | ResetError::ForkTimestamp(_)
    | ResetError::UnsupportedConfiguration(_) => RpcError {
      code: -32000,
      message: error.to_string(),
      data: None,
    },
  }
}

pub(super) fn state_control(error: AccountControlError) -> RpcError {
  match error {
    AccountControlError::Network(error) => invalid(error),
    AccountControlError::Validation(error) => invalid(error),
    AccountControlError::Preparation(error) => state_control_preparation(error),
  }
}

pub(super) fn state_control_preparation(error: StateControlPreparationError) -> RpcError {
  match error {
    StateControlPreparationError::State(error) => {
      state_access_error(error, "State control preparation failed")
    }
    StateControlPreparationError::Balance(BalanceChangeError::State(error)) => {
      state_access_error(StateError::from(error), "State control preparation failed")
    }
    error @ StateControlPreparationError::Capacity { .. } => RpcError {
      code: -32000,
      message: error.to_string(),
      data: None,
    },
    error @ StateControlPreparationError::NonceBelowCommitted { .. } => invalid(error),
    StateControlPreparationError::Balance(error) => invalid(error),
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
    MiningError::Production(_) => RpcError {
      code: -32000,
      message: "Block production failed".into(),
      data: None,
    },
  }
}
