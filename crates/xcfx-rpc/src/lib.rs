//! Inbound JSON-RPC protocol and optional HTTP/WS server over `xcfx-node`.

mod connection;
mod core;
mod dev;
mod dispatch;
mod error;
mod espace;
mod logging;
mod logs;
mod operation;
mod protocol;
#[cfg(feature = "server")]
mod server;
mod service;
mod subscription;

pub use connection::{Connection, ConnectionHandle};
#[cfg(feature = "server")]
pub use server::{Cors, EndpointUrls, ListenError, ListenOptions, Listener, ListenerUrls};
#[cfg(feature = "server")]
pub(crate) use service::RpcHandle;
pub use service::RpcService;

fn client_version() -> String {
  let info = xcfx_node::build_info();
  format!("xcfx-node/v{}/{}", info.version, info.target)
}
