use std::fmt;

use serde_json::json;

use crate::{
  node::{AccountControlError, MiningError, MiningOutcome},
  rpc::{error::processing_error, protocol::RpcError},
  runtime::{BlockPreparationError, RuntimeBlockProductionError},
  state::balance::BalanceChangeError,
  state_overlay::StateControlPreparationError,
};

pub(super) fn invalid(error: impl fmt::Display) -> RpcError {
  RpcError {
    code: -32602,
    message: error.to_string(),
    data: None,
  }
}

pub(super) fn state_control(error: AccountControlError) -> RpcError {
  match error {
    AccountControlError::Network(error) => invalid(error),
    AccountControlError::Validation(error) => invalid(error),
    AccountControlError::Preparation(error) => match error {
      StateControlPreparationError::StateBackend(_)
      | StateControlPreparationError::Balance(BalanceChangeError::State(_)) => {
        processing_error("State control preparation failed")
      }
      error @ StateControlPreparationError::Capacity { .. } => RpcError {
        code: -32000,
        message: error.to_string(),
        data: None,
      },
      error @ StateControlPreparationError::NonceBelowCommitted { .. } => invalid(error),
      StateControlPreparationError::Balance(error) => invalid(error),
    },
  }
}

pub(super) fn mining_result(outcome: MiningOutcome) -> Result<(), RpcError> {
  match outcome {
    MiningOutcome::Complete(_) => Ok(()),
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
