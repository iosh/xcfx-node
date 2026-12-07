//! JavaScript network settings, separate from node startup configuration.

use napi::bindgen_prelude::Either;
use napi_derive::napi;
use xcfx_node::{Cors, ListenOptions};

use crate::{
  error::{NativeResult, invalid_config},
  options::non_negative_u64,
};

/// Optional HTTP/WS listeners. A number is a port, true uses the default,
/// false disables the endpoint, and zero assigns a free port.
/// Unknown properties are ignored; omitted values use Rust defaults.
#[napi(object, object_to_js = false)]
#[derive(Default)]
pub struct NativeListenOptions {
  pub host: Option<String>,
  pub core: Option<Either<f64, bool>>,
  pub espace: Option<Either<f64, bool>>,
  pub cors: Option<Either<String, Either<Vec<String>, bool>>>,
  /// Disables Axum's default HTTP request body limit, as in Anvil.
  pub no_request_size_limit: Option<bool>,
}

impl NativeListenOptions {
  pub(crate) fn into_config(self) -> NativeResult<ListenOptions> {
    let mut config = ListenOptions::default();

    if let Some(host) = self.host {
      config.host = host;
    }

    config.core = port(self.core, config.core, "core")?;
    config.espace = port(self.espace, config.espace, "espace")?;

    if let Some(cors) = self.cors {
      config.cors = match cors {
        Either::A(origin) => Cors::Origins(vec![origin]),
        Either::B(Either::A(origins)) => Cors::Origins(origins),
        Either::B(Either::B(true)) => Cors::Any,
        Either::B(Either::B(false)) => Cors::Disabled,
      };
    }

    if let Some(disabled) = self.no_request_size_limit {
      config.no_request_size_limit = disabled;
    }

    Ok(config)
  }
}

fn port(
  value: Option<Either<f64, bool>>,
  default: Option<u16>,
  field: &'static str,
) -> NativeResult<Option<u16>> {
  match value {
    None | Some(Either::B(true)) => Ok(default),
    Some(Either::B(false)) => Ok(None),
    Some(Either::A(value)) => {
      let port = non_negative_u64(value, field)
        .ok()
        .and_then(|value| u16::try_from(value).ok())
        .ok_or_else(|| invalid_config(field, "port must be an integer in 0..65535"))?;

      Ok(Some(port))
    }
  }
}
