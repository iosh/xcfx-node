//! JSON-RPC response shapes and standard protocol errors.

use serde::Serialize;
use serde_json::Value;

use super::request::Id;

/// Serialize directly to JSON bytes or text to preserve raw numeric IDs.
#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Response {
  Single(RpcResponse),
  Batch(Vec<RpcResponse>),
}

/// A response to one call. Notifications do not produce this value.
/// Serialize directly to JSON bytes or text to preserve raw numeric IDs.
#[derive(Serialize)]
pub(crate) struct RpcResponse {
  jsonrpc: &'static str,
  id: Id,
  #[serde(flatten)]
  result: ResponseResult,
}

#[derive(Serialize)]
enum ResponseResult {
  #[serde(rename = "result")]
  Success(Value),
  #[serde(rename = "error")]
  Error(RpcError),
}

#[derive(Serialize)]
pub(crate) struct RpcError {
  pub(crate) code: i32,
  pub(crate) message: String,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) data: Option<Value>,
}

impl RpcResponse {
  pub(crate) fn new(id: Id, result: Result<Value, RpcError>) -> Self {
    Self {
      jsonrpc: "2.0",
      id,
      result: match result {
        Ok(value) => ResponseResult::Success(value),
        Err(error) => ResponseResult::Error(error),
      },
    }
  }

  pub(crate) fn error(&self) -> Option<&RpcError> {
    match &self.result {
      ResponseResult::Error(error) => Some(error),
      ResponseResult::Success(_) => None,
    }
  }
}

impl RpcError {
  pub(crate) fn invalid_params() -> Self {
    Self::invalid_params_message("Invalid params")
  }

  pub(crate) fn invalid_params_message(message: impl Into<String>) -> Self {
    Self {
      code: -32602,
      message: message.into(),
      data: None,
    }
  }

  pub(crate) fn server_error(message: impl Into<String>) -> Self {
    Self {
      code: -32000,
      message: message.into(),
      data: None,
    }
  }

  pub(crate) fn method_not_found() -> Self {
    Self {
      code: -32601,
      message: "Method not found".into(),
      data: None,
    }
  }

  pub(crate) fn internal() -> Self {
    Self {
      code: -32603,
      message: "Internal error".into(),
      data: None,
    }
  }

  pub(crate) fn parse_error() -> Self {
    Self {
      code: -32700,
      message: "Parse error".into(),
      data: None,
    }
  }

  pub(crate) fn invalid_request() -> Self {
    Self {
      code: -32600,
      message: "Invalid Request".into(),
      data: None,
    }
  }
}
