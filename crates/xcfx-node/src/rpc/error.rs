//! Shared lifecycle, cancellation, address-network, and state-query error mappings.

use cfx_rpc_cfx_types::address::UnexpectedRpcAddressNetwork;

use crate::{
  node::{NodeError, RequestError},
  runtime::{BlockPreparationError, FeeQueryError, StateQueryError, StateSelectionError},
  state::StateError,
};
use xcfx_fork::service::ForkReadError;

use super::protocol::RpcError;

/// Outcome of an RPC operation that validated CIP-37 address networks before execution.
pub(in crate::rpc) enum CheckedError<E> {
  Network(UnexpectedRpcAddressNetwork),
  Inner(E),
}

impl<E> From<UnexpectedRpcAddressNetwork> for CheckedError<E> {
  fn from(error: UnexpectedRpcAddressNetwork) -> Self {
    Self::Network(error)
  }
}

pub(in crate::rpc) fn checked<E>(
  error: CheckedError<E>,
  map: impl FnOnce(E) -> RpcError,
) -> RpcError {
  match error {
    CheckedError::Network(error) => RpcError::invalid_params_message(error.to_string()),
    CheckedError::Inner(error) => map(error),
  }
}

impl From<&RequestError> for RpcError {
  fn from(error: &RequestError) -> Self {
    match error {
      RequestError::Cancelled => {
        Self::server_error("Request cancelled; completed changes are not rolled back")
      }
      RequestError::Node(NodeError::Closed) => Self::server_error("Node is closed"),
      RequestError::Node(_) => Self::internal(),
    }
  }
}

pub(super) fn state_access_error(error: StateError, fallback: &str) -> RpcError {
  match error {
    StateError::Fork(error) => fork_error(error),
    StateError::Backend(_) => processing_error(fallback),
  }
}

pub(super) fn state_error(error: StateQueryError) -> RpcError {
  match error {
    StateQueryError::Selection(error) => state_selection_error(error),
    StateQueryError::State(error) => state_access_error(error, "State query failed"),
  }
}

pub(super) fn state_selection_error(error: StateSelectionError) -> RpcError {
  match error {
    StateSelectionError::Unavailable(error) => RpcError::invalid_params_message(error.to_string()),
    StateSelectionError::UnknownBlock(_) => RpcError::invalid_params(),
    StateSelectionError::Fork(error) => fork_error(error),
  }
}

pub(super) fn fee_query_error(error: FeeQueryError) -> RpcError {
  match error {
    FeeQueryError::UnknownBlock => RpcError::invalid_params(),
    FeeQueryError::Fork(error) => fork_error(error),
    FeeQueryError::Preparation(BlockPreparationError::State(error)) => state_error(error.into()),
    error @ (FeeQueryError::Preparation(BlockPreparationError::Time(_))
    | FeeQueryError::Preparation(BlockPreparationError::PositionExhausted(_))
    | FeeQueryError::SuggestionOverflow) => RpcError::server_error(error.to_string()),
  }
}

pub(super) fn fork_error(error: ForkReadError) -> RpcError {
  match error {
    ForkReadError::PivotAssumption => {
      RpcError::invalid_params_message("pivot chain assumption failed")
    }
    ForkReadError::Closed => RpcError::server_error("Node is closed"),
    ForkReadError::ServiceStopped => RpcError::internal(),
    ForkReadError::OfflineUnavailable => processing_error(&error.to_string()),
    _ => processing_error("Remote query failed"),
  }
}

pub(super) fn processing_error(message: &str) -> RpcError {
  // Conflux maps state/storage processing failures to EXCEPTION_ERROR.
  RpcError {
    code: -32016,
    message: message.into(),
    data: None,
  }
}
