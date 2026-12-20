//! Core RPC error mappings for queries, transactions, and simulation.

use cfx_addr::Network;
use cfx_executor::executive::ExecutionError;
use cfx_rpc_cfx_types::{Bytes, address::UnexpectedRpcAddressNetwork};
use cfx_vm_types::Error as VmError;
use serde_json::json;

use crate::{
  rpc::{
    error::{fork_error, processing_error, state_access_error, state_error, state_selection_error},
    protocol::RpcError,
  },
  runtime::{
    CoreBlockQueryError, CoreBlockRewardsError, CoreEpochQueryError, CoreStorageRootError,
    RuntimeSimulationError, RuntimeTransactionError, StateQueryError,
  },
  signing::MessageSigningError,
  state::StateError,
};
use xcfx_execution::simulation::{SimulationError, SimulationFailure};

/// Outcome of a Core RPC operation that validated CIP-37 address networks first.
pub(super) enum CheckedError<E> {
  Network(UnexpectedRpcAddressNetwork),
  Inner(E),
}

impl<E> From<UnexpectedRpcAddressNetwork> for CheckedError<E> {
  fn from(error: UnexpectedRpcAddressNetwork) -> Self {
    Self::Network(error)
  }
}

pub(super) fn invalid(error: impl std::fmt::Display) -> RpcError {
  RpcError {
    code: -32602,
    message: error.to_string(),
    data: None,
  }
}

pub(super) fn checked<E>(error: CheckedError<E>, map: impl FnOnce(E) -> RpcError) -> RpcError {
  match error {
    CheckedError::Network(error) => invalid(error),
    CheckedError::Inner(error) => map(error),
  }
}

pub(super) fn state<E: Into<StateQueryError>>(error: CheckedError<E>) -> RpcError {
  checked(error, |error| state_error(error.into()))
}

pub(super) fn storage_root(error: CheckedError<CoreStorageRootError>) -> RpcError {
  checked(error, |error| match error {
    CoreStorageRootError::Unavailable(error) => state_selection_error(error.into()),
    error @ CoreStorageRootError::Unsupported => RpcError {
      code: -32000,
      message: error.to_string(),
      data: None,
    },
  })
}

pub(super) fn epoch(error: CoreEpochQueryError) -> RpcError {
  match error {
    CoreEpochQueryError::Epoch(_) => RpcError::invalid_params(),
    CoreEpochQueryError::Fork(error) => fork_error(error),
  }
}

pub(super) fn reward(error: CoreBlockRewardsError) -> RpcError {
  match error {
    CoreBlockRewardsError::Fork(error) => fork_error(error),
    error @ CoreBlockRewardsError::HistoricalSettlementUnsupported => RpcError {
      code: -32000,
      message: error.to_string(),
      data: None,
    },
    error => invalid(error),
  }
}

pub(super) fn block(error: CoreBlockQueryError) -> RpcError {
  match error {
    CoreBlockQueryError::Epoch(_) => RpcError::invalid_params(),
    error @ CoreBlockQueryError::PivotAssumption => invalid(error),
    CoreBlockQueryError::Fork(error) => fork_error(error),
  }
}

pub(super) fn pending_nonce(error: CheckedError<StateError>) -> RpcError {
  checked(error, |error| state_error(error.into()))
}

pub(super) fn transaction(
  error: CheckedError<RuntimeTransactionError>,
  network: Network,
) -> RpcError {
  checked(error, |error| transaction_error(error, network))
}

pub(super) fn raw_transaction(error: RuntimeTransactionError) -> RpcError {
  match error {
    RuntimeTransactionError::Fork(error) => fork_error(error),
    RuntimeTransactionError::State(error) => {
      state_access_error(error, "Transaction state access failed")
    }
    error => invalid(error),
  }
}

pub(in crate::rpc) fn transaction_error(
  error: RuntimeTransactionError,
  network: Network,
) -> RpcError {
  match error {
    RuntimeTransactionError::Fork(error) => fork_error(error),
    RuntimeTransactionError::Simulation(error) => simulation_error(error, network, true),
    RuntimeTransactionError::State(error) => {
      state_access_error(error, "Transaction state access failed")
    }
    error => invalid(error),
  }
}

pub(super) fn signing(error: CheckedError<MessageSigningError>) -> RpcError {
  checked(error, |_| RpcError::internal())
}

pub(super) fn call(error: CheckedError<RuntimeSimulationError>, network: Network) -> RpcError {
  checked(error, |error| runtime_simulation(error, network, false))
}

pub(super) fn estimate(error: CheckedError<RuntimeSimulationError>, network: Network) -> RpcError {
  checked(error, |error| runtime_simulation(error, network, true))
}

fn runtime_simulation(
  error: RuntimeSimulationError,
  network: Network,
  estimating: bool,
) -> RpcError {
  match error {
    RuntimeSimulationError::Selection(error) => state_selection_error(error),
    RuntimeSimulationError::Simulation(error) => simulation_error(error, network, estimating),
  }
}

fn execution_error(message: String, data: String) -> RpcError {
  RpcError {
    code: -32015,
    message,
    data: Some(json!(data)),
  }
}

fn simulation_error(error: SimulationError, network: Network, estimating: bool) -> RpcError {
  match error {
    SimulationError::State(error) => {
      state_access_error(StateError::from(error), "Simulation state access failed")
    }
    SimulationError::Execution(failure) => match *failure {
      SimulationFailure::Execution {
        error: ExecutionError::VmError(VmError::Reverted),
        output,
        errors,
      } => {
        if !estimating {
          return RpcError {
            code: -32015,
            message: "Transaction reverted".into(),
            data: Some(json!(Bytes::new(output))),
          };
        }
        let reason = solidity_abi::string_revert_reason_decode(&output);
        let suffix = if reason.is_empty() {
          String::new()
        } else {
          format!(": {reason}")
        };
        let errors = errors
          .expect("Core estimation failures retain their Native error observations")
          .into_iter()
          .map(|(address, error)| {
            format!(
              "{}: {error}",
              super::convert::address(address, network).base32_address
            )
          })
          .collect::<Vec<_>>();
        let innermost = errors.first().map_or_else(String::new, |error| {
          format!(" Innermost error is at {error}.")
        });
        execution_error(
          format!("Estimation isn't accurate: transaction is reverted{suffix}{innermost}"),
          errors.join("\n"),
        )
      }
      SimulationFailure::Execution { error, .. } => execution_error(
        if estimating {
          format!(
            "Can not estimate: transaction execution failed, all gas will be charged (execution error: {error:?})"
          )
        } else {
          "Transaction execution failed".into()
        },
        format!("{error:?}"),
      ),
      error => execution_error(
        if estimating {
          "Can not estimate: transaction can not be executed".into()
        } else {
          "Transaction can not be executed".into()
        },
        error.to_string(),
      ),
    },
    SimulationError::Transaction(error) => RpcError {
      code: -32602,
      message: "Invalid parameters: tx".into(),
      data: Some(json!(error.to_string())),
    },
    SimulationError::InvalidInput(message) => invalid(message),
    SimulationError::Limit(message) => processing_error(&message),
  }
}

pub(super) fn trace_error(error: crate::runtime::RuntimeTraceError) -> RpcError {
  match error {
    crate::runtime::RuntimeTraceError::State(error) => {
      crate::rpc::error::state_error(crate::runtime::StateQueryError::State(error))
    }
    other => processing_error(&other.to_string()),
  }
}
