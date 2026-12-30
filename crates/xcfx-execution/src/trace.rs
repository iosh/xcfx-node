//! Per-transaction observation and eSpace Parity call tracing.

mod collector;
pub mod parity;

use cfx_executor::{executive::Executed, observer::ExecutiveObserver};
use cfx_types::{Address, U256};
use cfx_vm_types::Env;
use primitives::Transaction;

/// Pairs a fresh observer for one prepared transaction with its trace output.
pub trait TransactionTracer {
  /// The observer installed for a single execution.
  type Observer: ExecutiveObserver;
  /// The result returned to the caller for that transaction.
  type Trace;

  /// Uses the resolved transaction and environment, rejecting unsupported inputs.
  fn observer(&self, transaction: &Transaction, env: &Env) -> Result<Self::Observer, String>;

  /// Extracts the result of this tracer's observer, including on VM failure.
  fn take_trace(executed: &mut Executed) -> Self::Trace;
}

/// Kind of EVM execution frame captured during transaction execution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FrameKind {
  Call,
  CallCode,
  DelegateCall,
  StaticCall,
  Create,
  Create2,
  SelfDestruct,
}

/// Terminal outcome of a single execution frame.
#[derive(Debug)]
enum FrameOutcome {
  Success { gas_used: U256, output: Vec<u8> },
  Reverted(Vec<u8>),
  Failed(String),
}

impl FrameOutcome {
  fn success(&self) -> Option<(U256, &[u8])> {
    match self {
      Self::Success { gas_used, output } => Some((*gas_used, output)),
      Self::Reverted(_) | Self::Failed(_) => None,
    }
  }

  fn output(&self) -> &[u8] {
    match self {
      Self::Success { output, .. } | Self::Reverted(output) => output,
      Self::Failed(_) => &[],
    }
  }

  fn error(&self) -> Option<&str> {
    match self {
      Self::Success { .. } => None,
      Self::Reverted(_) => Some("execution reverted"),
      Self::Failed(error) => Some(error),
    }
  }
}

#[derive(Debug)]
struct TraceFrame {
  kind: FrameKind,
  from: Address,
  to: Option<Address>,
  value: Option<U256>,
  gas: U256,
  input: Vec<u8>,
  outcome: FrameOutcome,
  children: Vec<usize>,
}
