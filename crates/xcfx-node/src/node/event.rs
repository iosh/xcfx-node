//! Instance facts and ordered observation boundaries.

use std::sync::Arc;

use crate::{
  block_producer::RuntimeBlock,
  logs::{LogFilterInput, LogQueryError},
  runtime::{ChainChange, RuntimeCommitOutcome},
};
use cfx_addr::Network;
use primitives::filter::LogFilterParams;
use xcfx_execution::runtime_transaction::RuntimeTransaction;
use xcfx_fork::service::HiddenWhitelistRead;

use super::{CallId, MiningCause, MiningError};

pub(crate) enum ObservationRequest {
  Chain,
  Logs(LogFilterInput),
}

pub(crate) enum Observation {
  Chain {
    network: Network,
    mined_epoch: u64,
    visible_epoch: u64,
  },
  Logs {
    network: Network,
    filter: LogFilterParams,
    visible_epoch: u64,
  },
}

/// One stream orders connection observation changes against committed facts.
/// The consumer must drain it independently of response and notification output.
pub(crate) enum NodeEvent {
  /// The first fact after successful initialization, before any Runtime operation.
  Ready {
    network: Network,
  },
  /// A newly registered detached block; it has no selected execution position yet.
  BlockAccepted {
    call: CallId,
    block: Arc<RuntimeBlock>,
  },
  Committed {
    cause: MiningCause,
    outcome: Arc<RuntimeCommitOutcome>,
  },
  HistoryChanged {
    call: CallId,
    change: Arc<ChainChange>,
  },
  TransactionInserted {
    call: CallId,
    transaction: RuntimeTransaction,
  },
  MiningFailed {
    cause: MiningCause,
    error: Arc<MiningError>,
  },
  HiddenWhitelistRead(HiddenWhitelistRead),
  StateSaveFailed(crate::StateDumpError),
  Observation {
    call: CallId,
    result: Result<Observation, LogQueryError>,
  },
}
