//! Inbound JSON-RPC protocol, independent of transport and Runtime ownership.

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
mod service;
mod subscription;

pub use connection::{Connection, ConnectionHandle};
pub(crate) use service::RpcHandle;
pub use service::{NodeStartError, RpcService};

fn client_version() -> String {
  let info = crate::build_info();
  format!("xcfx-node/v{}/{}", info.version, info.target)
}
