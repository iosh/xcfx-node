//! Converts safe product failures to JavaScript errors on the owning JS thread.

use napi::{Env, Error, JsError};

pub(crate) type NativeResult<T> = napi::Result<T, &'static str>;

pub(crate) fn invalid_config(field: &str, reason: &str) -> Error<&'static str> {
  Error::new("INVALID_CONFIG", format!("{field}: {reason}"))
}

pub(crate) fn start_failed(reason: impl ToString) -> Error<&'static str> {
  Error::new("START_FAILED", reason)
}

pub(crate) fn close_failed(reason: impl ToString) -> Error<&'static str> {
  Error::new("CLOSE_FAILED", reason)
}

pub(crate) fn dump_state_failed(reason: impl ToString) -> Error<&'static str> {
  Error::new("DUMP_STATE_FAILED", reason)
}

pub(crate) fn listen_failed(error: xcfx_node::ListenError) -> Error<&'static str> {
  match error {
    xcfx_node::ListenError::Cors(_) => invalid_config("cors", "invalid HTTP header value"),
    xcfx_node::ListenError::Panicked => internal_panic(),
    error => Error::new("LISTEN_FAILED", error),
  }
}

pub(crate) fn listener_failed(error: xcfx_node::ListenError) -> Error<&'static str> {
  Error::new("LISTENER_FAILED", error)
}

pub(crate) fn internal_panic() -> Error<&'static str> {
  Error::new(
    "INTERNAL_ERROR",
    "native node operation failed after an internal panic",
  )
}

pub(crate) fn into_js_error(env: &Env, error: Error<&'static str>) -> Error {
  // spawn_future uses napi's Status errors. Retain the constructed JS Error so
  // its product code survives that conversion without inspecting its message.
  Error::from_unknown_without_coercion(JsError::from(error).into_unknown(*env))
}
