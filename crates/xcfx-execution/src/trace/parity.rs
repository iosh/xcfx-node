//! eSpace Parity `trace_*` JSON formatters built from the neutral `ExecutionTrace`.

use cfx_rpc_eth_types::Bytes;
use cfx_types::{Address, H256, U256};
use serde::Serialize;

use super::{ExecutionTrace, FrameKind, TraceFrame};

/// Metadata localizing an eSpace Parity trace entry to its block and transaction.
#[derive(Clone, Copy, Debug)]
pub struct EspaceTraceLocation {
  pub block_number: u64,
  pub block_hash: H256,
  pub transaction_hash: H256,
  pub transaction_position: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EspaceCallAction {
  pub from: Address,
  pub to: Address,
  pub value: U256,
  pub gas: U256,
  pub input: Bytes,
  pub call_type: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EspaceCreateAction {
  pub from: Address,
  pub value: U256,
  pub gas: U256,
  pub init: Bytes,
  pub create_type: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EspaceSuicideAction {
  pub address: Address,
  pub balance: U256,
  pub refund_address: Address,
}

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum EspaceTraceAction {
  Call(EspaceCallAction),
  Create(EspaceCreateAction),
  Suicide(EspaceSuicideAction),
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EspaceCallResult {
  pub gas_used: U256,
  pub output: Bytes,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EspaceCreateResult {
  pub gas_used: U256,
  pub code: Bytes,
  pub address: Address,
}

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum EspaceTraceResult {
  Call(EspaceCallResult),
  Create(EspaceCreateResult),
}

/// eSpace Parity trace fields shared by `trace_call` and localized `trace_transaction`/`trace_block`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EspaceTrace {
  #[serde(rename = "type")]
  pub trace_type: &'static str,
  pub action: EspaceTraceAction,
  pub result: Option<EspaceTraceResult>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub error: Option<String>,
  pub trace_address: Vec<usize>,
  pub subtraces: usize,
}

/// Localized Parity trace entry for eSpace `trace_transaction` and `trace_block`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EspaceLocalizedTrace {
  #[serde(flatten)]
  pub trace: EspaceTrace,
  pub transaction_position: usize,
  pub transaction_hash: H256,
  pub block_number: u64,
  pub block_hash: H256,
  pub valid: bool,
}

/// Result returned by eSpace `trace_call`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EspaceTraceCallResults {
  pub output: Bytes,
  pub trace: Vec<EspaceTrace>,
}

/// Formats a neutral `ExecutionTrace` into localized eSpace Parity traces.
pub fn espace_localized_traces(
  trace: &ExecutionTrace,
  location: EspaceTraceLocation,
) -> Vec<EspaceLocalizedTrace> {
  let mut out = Vec::new();
  if trace.frames.is_empty() {
    return out;
  }

  let mut path = Vec::new();
  visit_espace_frames(&trace.frames, 0, &mut path, false, &mut |entry, valid| {
    out.push(EspaceLocalizedTrace {
      trace: entry,
      transaction_position: location.transaction_position,
      transaction_hash: location.transaction_hash,
      block_number: location.block_number,
      block_hash: location.block_hash,
      valid,
    });
  });
  out
}

/// Formats a neutral `ExecutionTrace` into eSpace `trace_call` output.
pub fn espace_trace_call(trace: &ExecutionTrace) -> EspaceTraceCallResults {
  let output = trace
    .frames
    .first()
    .map(|root| Bytes::new(root.outcome.output().to_vec()))
    .unwrap_or_default();

  let mut entries = Vec::new();
  if !trace.frames.is_empty() {
    let mut path = Vec::new();
    visit_espace_frames(&trace.frames, 0, &mut path, false, &mut |entry, _| {
      entries.push(entry);
    });
  }

  EspaceTraceCallResults {
    output,
    trace: entries,
  }
}

fn visit_espace_frames(
  frames: &[TraceFrame],
  index: usize,
  path: &mut Vec<usize>,
  ancestor_reverted: bool,
  emit: &mut impl FnMut(EspaceTrace, bool),
) {
  let frame = &frames[index];
  let reverted = ancestor_reverted || frame.outcome.is_reverted();
  let (trace_type, action, result) = espace_action_and_result(frame);

  emit(
    EspaceTrace {
      trace_type,
      action,
      result,
      error: frame.outcome.error().map(ToOwned::to_owned),
      trace_address: path.clone(),
      subtraces: frame.children.len(),
    },
    !reverted,
  );

  for (child_pos, &child_index) in frame.children.iter().enumerate() {
    path.push(child_pos);
    visit_espace_frames(frames, child_index, path, reverted, emit);
    path.pop();
  }
}

enum ParityFrameKind {
  Call(&'static str),
  Create(&'static str),
  SelfDestruct,
}

fn classify_frame(kind: FrameKind) -> ParityFrameKind {
  match kind {
    FrameKind::Call => ParityFrameKind::Call("call"),
    FrameKind::CallCode => ParityFrameKind::Call("callcode"),
    FrameKind::DelegateCall => ParityFrameKind::Call("delegatecall"),
    FrameKind::StaticCall => ParityFrameKind::Call("staticcall"),
    FrameKind::Create => ParityFrameKind::Create("create"),
    FrameKind::Create2 => ParityFrameKind::Create("create2"),
    FrameKind::SelfDestruct => ParityFrameKind::SelfDestruct,
  }
}

fn espace_action_and_result(
  frame: &TraceFrame,
) -> (&'static str, EspaceTraceAction, Option<EspaceTraceResult>) {
  match classify_frame(frame.kind) {
    ParityFrameKind::Call(call_type) => {
      let action = EspaceTraceAction::Call(EspaceCallAction {
        from: frame.from,
        to: frame.to.unwrap_or_default(),
        value: frame.value.unwrap_or_default(),
        gas: frame.gas,
        input: Bytes::new(frame.input.clone()),
        call_type,
      });
      let result = (!frame.outcome.is_reverted()).then(|| {
        EspaceTraceResult::Call(EspaceCallResult {
          gas_used: frame.outcome.gas_used(),
          output: Bytes::new(frame.outcome.output().to_vec()),
        })
      });
      ("call", action, result)
    }
    ParityFrameKind::Create(create_type) => {
      let action = EspaceTraceAction::Create(EspaceCreateAction {
        from: frame.from,
        value: frame.value.unwrap_or_default(),
        gas: frame.gas,
        init: Bytes::new(frame.input.clone()),
        create_type,
      });
      let result = (!frame.outcome.is_reverted()).then(|| {
        EspaceTraceResult::Create(EspaceCreateResult {
          gas_used: frame.outcome.gas_used(),
          code: Bytes::new(frame.outcome.output().to_vec()),
          address: frame.to.unwrap_or_default(),
        })
      });
      ("create", action, result)
    }
    ParityFrameKind::SelfDestruct => {
      let action = EspaceTraceAction::Suicide(EspaceSuicideAction {
        address: frame.from,
        balance: frame.value.unwrap_or_default(),
        refund_address: frame.to.unwrap_or_default(),
      });
      ("suicide", action, None)
    }
  }
}
