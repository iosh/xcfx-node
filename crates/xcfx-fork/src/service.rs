//! Coalesced remote reads, O(1) LRU cache, and copy-on-write fork read service.

mod cache;
mod client;
mod rpc;
mod storage_points;
mod task;

#[cfg(test)]
mod tests;

pub use cache::{ForkCacheConfig, ForkCacheData, ForkCacheSnapshot};
pub use client::ForkClient;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use client::ReadRequest;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use rpc::history::{HistoryQuery, HistoryResult};
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn cache_for_test(config: ForkCacheConfig) -> cache::ForkCache {
  cache::ForkCache::new(config)
}
pub use rpc::{ForkRpc, history::HistoryBlockId};
#[cfg(any(test, feature = "test-support"))]
pub use storage_points::InitializationProbe;
pub use task::{ForkReadTask, HiddenWhitelistRead, HiddenWhitelistReadCallback};

use std::{fmt, sync::Arc};

use alloy_transport::TransportError;
use cfx_rpc_cfx_types::Receipt;
use cfx_types::H256;
use thiserror::Error;

/// Remote epoch receipts in block execution order, tied to the queried pivot.
///
/// `receipts[i]` belongs to `block_hashes[i]`, including blocks with no receipts.
#[derive(Debug)]
pub struct ForkEpochReceipts {
  pub block_hashes: Vec<H256>,
  pub receipts: Vec<Vec<Receipt>>,
}

/// Display and Debug omit raw RPC errors; the source retains the original cause.
#[derive(Clone, Error)]
pub enum ForkReadError {
  #[error("the state file lacks this remote data; supply Fork endpoints to read it")]
  OfflineUnavailable,

  #[error("remote RPC request failed")]
  Rpc(#[source] Arc<TransportError>),

  #[error("fork read service is closed")]
  Closed,

  #[error("fork read service stopped unexpectedly")]
  ServiceStopped,

  #[error("pivot chain assumption failed")]
  PivotAssumption,

  #[error("invalid remote fork response: {0}")]
  InvalidResponse(&'static str),

  #[error("unsupported fork read: {0}")]
  Unsupported(&'static str),
}

impl From<TransportError> for ForkReadError {
  fn from(error: TransportError) -> Self {
    Self::Rpc(Arc::new(error))
  }
}

impl fmt::Debug for ForkReadError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self, formatter)
  }
}
