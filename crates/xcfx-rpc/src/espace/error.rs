//! eSpace request, execution and query errors mapped to public RPC contracts.

use cfx_executor::executive::{ExecutionError, ToRepackError, TxDropError};
use cfx_rpc_eth_types::Bytes;
use cfx_vm_types::Error as VmError;
use primitives::transaction::TransactionError;
use serde_json::Value;

use xcfx_execution::simulation::{SimulationError, SimulationFailure};
use xcfx_node::{
  RuntimeSimulationError, RuntimeTransactionError, StateError, StateQueryError,
  query::RuntimeTraceError,
};

use crate::{
  error::{processing_error, state_access_error, state_selection_error},
  protocol::RpcError,
};

pub(super) use crate::error::{fork_error, state_error};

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

pub(crate) fn transaction_error(error: RuntimeTransactionError) -> RpcError {
  match error {
    RuntimeTransactionError::Simulation(error) => map_simulation_error(error),
    RuntimeTransactionError::Transaction(error) => invalid_transaction(error),
    RuntimeTransactionError::State(error) => {
      state_access_error(error, "Transaction state access failed")
    }
    RuntimeTransactionError::InvalidInput(message) => RpcError::invalid_params_message(message),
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
    SimulationError::InvalidInput(message) => RpcError::invalid_params_message(message),
    SimulationError::Transaction(error) => invalid_transaction(error),
    SimulationError::State(error) => {
      state_access_error(StateError::from(error), "Simulation state access failed")
    }
    SimulationError::Execution(error) => execution_error(*error),
    SimulationError::Limit(message) => RpcError::server_error(message),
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
    SimulationFailure::Drop(TxDropError::NotEnoughGasLimit { expected, got }) => {
      RpcError::server_error(format!("not enough gas: required {expected}, got {got}"))
    }
    error => RpcError::server_error(error.to_string()),
  }
}

pub(super) fn trace_error(error: RuntimeTraceError) -> RpcError {
  match error {
    RuntimeTraceError::EpochNotVisible {
      epoch_height,
      latest_state,
    } => processing_error(&format!(
      "Error processing request: Msg error detail: Specified epoch {epoch_height} is not executed, \
       the latest state epoch is {latest_state}"
    )),
    RuntimeTraceError::TransactionNotFound
    | RuntimeTraceError::BlockNotFound
    | RuntimeTraceError::Unavailable(_) => RpcError::server_error(error.to_string()),
    RuntimeTraceError::State(error) => state_error(StateQueryError::State(error)),
  }
}
