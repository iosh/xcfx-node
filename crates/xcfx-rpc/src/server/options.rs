use std::{io, sync::Arc};

use axum::http::header::InvalidHeaderValue;

use xcfx_node::NodeError;

/// Browser CORS response headers. Requests are not rejected by Origin or Host.
#[derive(Clone, Debug, Default)]
pub enum Cors {
  #[default]
  Any,
  Origins(Vec<String>),
  Disabled,
}

/// Network settings used only when [`crate::RpcService::listen`] is called.
#[derive(Clone, Debug)]
pub struct ListenOptions {
  /// Bind address or hostname.
  pub host: String,
  /// Core HTTP/WS port. None disables the endpoint; zero assigns a free port.
  pub core: Option<u16>,
  /// eSpace HTTP/WS port. None disables the endpoint; zero assigns a free port.
  pub espace: Option<u16>,
  pub cors: Cors,
  /// Disables Axum's default HTTP body limit, as in Anvil.
  pub no_request_size_limit: bool,
}

impl Default for ListenOptions {
  fn default() -> Self {
    Self {
      host: "127.0.0.1".into(),
      core: Some(12537),
      espace: Some(8545),
      cors: Cors::Any,
      no_request_size_limit: false,
    }
  }
}

/// Listener configuration, binding, or supervision failure.
/// Public text omits panic payloads; IO causes remain available through source.
#[derive(Clone, Debug, thiserror::Error)]
pub enum ListenError {
  #[error("cors: invalid HTTP header value")]
  Cors(#[source] Arc<InvalidHeaderValue>),
  #[error("{space} listener could not bind: {source}")]
  Bind {
    space: &'static str,
    #[source]
    source: Arc<io::Error>,
  },
  #[error(transparent)]
  Node(#[from] NodeError),
  #[error("listener failed after an internal panic")]
  Panicked,
}
