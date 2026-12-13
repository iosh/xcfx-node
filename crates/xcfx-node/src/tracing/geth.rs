//! Geth `debug_trace*` JSON formatters (`callTracer`, `4byteTracer`, `noopTracer`).

use std::collections::BTreeMap;

use cfx_rpc_eth_types::Bytes;
use cfx_types::{Address, H256, U64, U256};
use serde::{Serialize, Serializer};

use super::{ExecutionTrace, TraceFrame};

/// Configuration for the Geth `callTracer`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CallTracerConfig {
  pub(crate) only_top_call: bool,
  pub(crate) with_log: bool,
}

/// Supported built-in Geth tracers for `debug_trace*`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum GethTracer {
  Call(CallTracerConfig),
  FourByte,
  Noop,
}

/// One block-level trace entry for `debug_traceBlockByNumber` / `debug_traceBlockByHash`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BlockTraceResult {
  pub(crate) tx_hash: H256,
  pub(crate) result: GethTraceOutput,
}

/// Serialized result returned by `debug_traceTransaction` and `debug_traceCall`.
#[derive(Clone, Debug)]
pub(crate) enum GethTraceOutput {
  Call(CallFrame),
  FourByte(BTreeMap<String, u64>),
  Noop,
}

impl GethTraceOutput {
  /// Formats a neutral `ExecutionTrace` according to `tracer`.
  /// `tx_gas_used` supplies the transaction's total gas used (including intrinsic gas)
  /// for Geth's root `callTracer` frame.
  pub(crate) fn from_execution(
    trace: &ExecutionTrace,
    tx_gas_used: U256,
    tracer: GethTracer,
  ) -> Self {
    match tracer {
      GethTracer::Noop => Self::Noop,
      GethTracer::Call(config) => Self::Call(build_call_frame(trace, tx_gas_used, config)),
      GethTracer::FourByte => Self::FourByte(four_byte_counts(trace)),
    }
  }
}

impl Serialize for GethTraceOutput {
  fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
    match self {
      Self::Call(frame) => frame.serialize(serializer),
      Self::FourByte(counts) => counts.serialize(serializer),
      Self::Noop => {
        let empty: BTreeMap<&str, ()> = BTreeMap::new();
        empty.serialize(serializer)
      }
    }
  }
}

/// Geth `callTracer` log entry.
#[derive(Clone, Debug, Serialize)]
pub(crate) struct CallLog {
  pub(crate) address: Address,
  pub(crate) topics: Vec<H256>,
  pub(crate) data: Bytes,
  pub(crate) position: U64,
}

/// Geth `callTracer` frame.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CallFrame {
  #[serde(rename = "type")]
  pub(crate) kind: &'static str,
  pub(crate) from: Address,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) to: Option<Address>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) value: Option<U256>,
  pub(crate) gas: U256,
  pub(crate) gas_used: U256,
  pub(crate) input: Bytes,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) output: Option<Bytes>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) error: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) revert_reason: Option<String>,
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub(crate) calls: Vec<CallFrame>,
  #[serde(skip_serializing_if = "Vec::is_empty")]
  pub(crate) logs: Vec<CallLog>,
}

fn build_call_frame(
  trace: &ExecutionTrace,
  tx_gas_used: U256,
  config: CallTracerConfig,
) -> CallFrame {
  if trace.frames.is_empty() {
    return CallFrame {
      kind: "CALL",
      from: Address::zero(),
      to: None,
      value: None,
      gas: U256::zero(),
      gas_used: tx_gas_used,
      input: Bytes::default(),
      output: None,
      error: None,
      revert_reason: None,
      calls: Vec::new(),
      logs: Vec::new(),
    };
  }

  let mut root = format_frame(&trace.frames, 0, config, false);
  root.gas_used = tx_gas_used;
  root
}

fn format_frame(
  frames: &[TraceFrame],
  index: usize,
  config: CallTracerConfig,
  ancestor_reverted: bool,
) -> CallFrame {
  let frame = &frames[index];
  let reverted = ancestor_reverted || frame.outcome.is_reverted();

  let calls = if config.only_top_call {
    Vec::new()
  } else {
    frame
      .children
      .iter()
      .map(|&child| format_frame(frames, child, config, reverted))
      .collect()
  };

  let logs = if config.with_log && !reverted {
    frame
      .logs
      .iter()
      .map(|log| CallLog {
        address: log.address,
        topics: log.topics.clone(),
        data: Bytes::new(log.data.clone()),
        position: U64::from(log.position),
      })
      .collect()
  } else {
    Vec::new()
  };

  let raw_output = frame.outcome.output();
  let output = (!raw_output.is_empty()).then(|| Bytes::new(raw_output.to_vec()));

  CallFrame {
    kind: frame.kind.as_geth_str(),
    from: frame.from,
    to: frame.to,
    value: frame.value,
    gas: frame.gas,
    gas_used: frame.outcome.gas_used(),
    input: Bytes::new(frame.input.clone()),
    output,
    error: frame.outcome.error().map(ToOwned::to_owned),
    revert_reason: frame.outcome.revert_reason().map(ToOwned::to_owned),
    calls,
    logs,
  }
}

fn four_byte_counts(trace: &ExecutionTrace) -> BTreeMap<String, u64> {
  let mut counts = BTreeMap::new();

  for frame in &trace.frames {
    if frame.kind.is_create() || frame.input.len() < 4 {
      continue;
    }

    let selector = &frame.input[..4];
    let payload_len = frame.input.len() - 4;
    let key = format!(
      "0x{:02x}{:02x}{:02x}{:02x}-{payload_len}",
      selector[0], selector[1], selector[2], selector[3],
    );
    *counts.entry(key).or_insert(0) += 1;
  }

  counts
}
