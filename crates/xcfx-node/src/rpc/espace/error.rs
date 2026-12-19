//! eSpace request, execution and query errors mapped to public RPC contracts.

use cfx_executor::executive::{ExecutionError, ToRepackError, TxDropError};
use cfx_rpc_eth_types::Bytes;
use cfx_vm_types::Error as VmError;
use primitives::transaction::TransactionError;
use serde_json::Value;

use crate::{
  rpc::protocol::RpcError,
  runtime::{RuntimeSimulationError, RuntimeTraceError, RuntimeTransactionError, StateQueryError},
  state::StateError,
};
use xcfx_execution::simulation::{SimulationError, SimulationFailure};

pub(super) use crate::rpc::error::{fork_error, state_error};
use crate::rpc::error::{state_access_error, state_selection_error};

pub(super) fn invalid_params(error: impl std::fmt::Display) -> RpcError {
  RpcError {
    code: -32602,
    message: error.to_string(),
    data: None,
  }
}

fn invalid_transaction(error: TransactionError) -> RpcError {
  let code = match error {
    TransactionError::ChainIdMismatch { .. }
    | TransactionError::NotEnoughBaseGas { .. }
    | TransactionError::GasLimitExceeded { .. }
    | TransactionError::InvalidGasLimit(_)
    | TransactionError::InsufficientGas { .. } => -32000,
    _ => -32003,
  };
  RpcError {
    code,
    message: error.to_string(),
    data: None,
  }
}

pub(in crate::rpc) fn transaction_error(error: RuntimeTransactionError) -> RpcError {
  match error {
    RuntimeTransactionError::Fork(error) => fork_error(error),
    RuntimeTransactionError::Simulation(error) => map_simulation_error(error),
    RuntimeTransactionError::Transaction(error) => invalid_transaction(error),
    RuntimeTransactionError::State(error) => {
      state_access_error(error, "Transaction state access failed")
    }
    RuntimeTransactionError::InvalidInput(message) => RpcError {
      code: -32602,
      message,
      data: None,
    },
  }
}

pub(super) fn simulation_error(error: RuntimeSimulationError) -> RpcError {
  match error {
    RuntimeSimulationError::Selection(error) => state_selection_error(error),
    RuntimeSimulationError::Simulation(error) => map_simulation_error(error),
  }
}

fn map_simulation_error(error: SimulationError) -> RpcError {
  match error {
    SimulationError::InvalidInput(message) => invalid_params(message),
    SimulationError::Transaction(error) => invalid_transaction(error),
    SimulationError::State(error) => {
      state_access_error(StateError::from(error), "Simulation state access failed")
    }
    SimulationError::Execution(error) => execution_error(*error),
    SimulationError::Limit(message) => RpcError {
      code: -32000,
      message,
      data: None,
    },
  }
}

pub(super) fn execution_error(error: SimulationFailure) -> RpcError {
  match error {
    SimulationFailure::Execution {
      error: ExecutionError::VmError(VmError::Reverted),
      output,
      ..
    } => {
      let reason = solidity_abi::string_revert_reason_decode(&output);
      RpcError {
        code: 3,
        message: if reason.is_empty() {
          "execution reverted".into()
        } else {
          format!("execution reverted: {reason}")
        },
        data: Some(serde_json::json!(Bytes::new(output))),
      }
    }
    SimulationFailure::Execution {
      error: ExecutionError::VmError(error),
      ..
    } => RpcError {
      code: 3,
      message: format!("execution reverted: {error}"),
      data: Some(Value::String(String::new())),
    },
    SimulationFailure::Execution {
      error: ExecutionError::NonceOverflow(address),
      ..
    } => RpcError {
      code: 3,
      message: format!("address nonce overflow: {address:?}"),
      data: Some(Value::String(String::new())),
    },
    SimulationFailure::Execution {
      error: ExecutionError::NotEnoughCash { .. },
      ..
    }
    | SimulationFailure::Repack(ToRepackError::SenderDoesNotExist) => RpcError {
      code: -32003,
      message: "insufficient funds for gas * price + value".into(),
      data: None,
    },
    SimulationFailure::Drop(TxDropError::NotEnoughGasLimit { expected, got }) => RpcError {
      code: -32000,
      message: format!("not enough gas: required {expected}, got {got}"),
      data: None,
    },
    error => RpcError {
      code: -32000,
      message: error.to_string(),
      data: None,
    },
  }
}

pub(super) fn trace_error(error: RuntimeTraceError) -> RpcError {
  match error {
    RuntimeTraceError::TransactionNotFound
    | RuntimeTraceError::BlockNotFound
    | RuntimeTraceError::Unavailable(_) => RpcError {
      code: -32000,
      message: error.to_string(),
      data: None,
    },
    RuntimeTraceError::State(error) => state_error(StateQueryError::State(error)),
  }
}
