//! On-demand execution tracing: neutral frame-tree model, VM collector, and RPC formatters.

pub(crate) mod collector;
pub(crate) mod geth;
pub(crate) mod parity;

use cfx_types::{Address, H256, U256};

pub(crate) use collector::{ExecutionTrace, TraceCollector};

/// Kind of EVM execution frame captured during transaction execution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum FrameKind {
  Call,
  CallCode,
  DelegateCall,
  StaticCall,
  Create,
  Create2,
  SelfDestruct,
}

impl FrameKind {
  pub(crate) const fn is_create(self) -> bool {
    matches!(self, Self::Create | Self::Create2)
  }

  pub(crate) const fn as_geth_str(self) -> &'static str {
    match self {
      Self::Call => "CALL",
      Self::CallCode => "CALLCODE",
      Self::DelegateCall => "DELEGATECALL",
      Self::StaticCall => "STATICCALL",
      Self::Create => "CREATE",
      Self::Create2 => "CREATE2",
      Self::SelfDestruct => "SELFDESTRUCT",
    }
  }
}

/// Terminal outcome of a single execution frame.
#[derive(Clone, Debug)]
pub(crate) enum FrameOutcome {
  Success {
    gas_used: U256,
    gas_left: U256,
    output: Vec<u8>,
  },
  Reverted {
    gas_used: U256,
    gas_left: U256,
    output: Vec<u8>,
    reason: Option<String>,
  },
  Failed {
    gas_used: U256,
    error: String,
  },
}

impl FrameOutcome {
  pub(crate) const fn is_reverted(&self) -> bool {
    !matches!(self, Self::Success { .. })
  }

  pub(crate) fn gas_used(&self) -> U256 {
    match self {
      Self::Success { gas_used, .. }
      | Self::Reverted { gas_used, .. }
      | Self::Failed { gas_used, .. } => *gas_used,
    }
  }

  pub(crate) fn gas_left(&self) -> U256 {
    match self {
      Self::Success { gas_left, .. } | Self::Reverted { gas_left, .. } => *gas_left,
      Self::Failed { .. } => U256::zero(),
    }
  }

  pub(crate) fn output(&self) -> &[u8] {
    match self {
      Self::Success { output, .. } | Self::Reverted { output, .. } => output,
      Self::Failed { .. } => &[],
    }
  }

  pub(crate) fn error(&self) -> Option<&str> {
    match self {
      Self::Success { .. } => None,
      Self::Reverted { .. } => Some("execution reverted"),
      Self::Failed { error, .. } => Some(error.as_str()),
    }
  }

  pub(crate) fn revert_reason(&self) -> Option<&str> {
    match self {
      Self::Reverted { reason, .. } => reason.as_deref(),
      Self::Success { .. } | Self::Failed { .. } => None,
    }
  }
}

/// Log emitted inside an execution frame before revert filtering.
#[derive(Clone, Debug)]
pub(crate) struct FrameLog {
  pub(crate) address: Address,
  pub(crate) topics: Vec<H256>,
  pub(crate) data: Vec<u8>,
  /// Ordinal position among logs and child frames inside the owning frame.
  pub(crate) position: u64,
}

/// One node in an `ExecutionTrace`.
#[derive(Clone, Debug)]
pub(crate) struct TraceFrame {
  pub(crate) kind: FrameKind,
  pub(crate) from: Address,
  pub(crate) to: Option<Address>,
  pub(crate) value: Option<U256>,
  pub(crate) gas: U256,
  pub(crate) input: Vec<u8>,
  pub(crate) outcome: FrameOutcome,
  pub(crate) logs: Vec<FrameLog>,
  pub(crate) children: Vec<usize>,
}
