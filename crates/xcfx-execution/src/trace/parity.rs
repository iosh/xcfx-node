//! eSpace Parity `trace_call` results built from a simulated call tree.

use cfx_executor::executive::Executed;
use cfx_rpc_eth_types::Bytes;
use cfx_types::{Address, U256};
use cfx_vm_types::Env;
use primitives::Transaction;
use serde::Serialize;

use super::{
  FrameKind, TraceFrame, TransactionTracer,
  collector::{CallTreeCollector, CallTreeKey},
};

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

/// One frame in the simulated `trace_call` result.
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

/// Result returned by eSpace `trace_call`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EspaceTraceCallResults {
  pub output: Bytes,
  pub trace: Vec<EspaceTrace>,
}

/// Traces one simulated eSpace call for `trace_call`.
pub struct ParityCallTracer;

impl TransactionTracer for ParityCallTracer {
  type Observer = CallTreeCollector;
  type Trace = EspaceTraceCallResults;

  fn observer(&self, _: &Transaction, _: &Env) -> Result<Self::Observer, String> {
    Ok(CallTreeCollector::default())
  }

  fn take_trace(executed: &mut Executed) -> Self::Trace {
    let frames = executed
      .ext_result
      .remove::<CallTreeKey>()
      .expect("the call tree observer must store its frames");
    let mut trace = Vec::with_capacity(frames.len());
    let output = if let Some(root) = frames.first() {
      collect_trace_call_frames(&frames, 0, &mut Vec::new(), &mut trace);
      Bytes::new(root.outcome.output().to_vec())
    } else {
      Bytes::default()
    };
    EspaceTraceCallResults { output, trace }
  }
}

fn collect_trace_call_frames(
  frames: &[TraceFrame],
  index: usize,
  path: &mut Vec<usize>,
  entries: &mut Vec<EspaceTrace>,
) {
  let frame = &frames[index];
  let (trace_type, action, result) = espace_action_and_result(frame);

  entries.push(EspaceTrace {
    trace_type,
    action,
    result,
    error: frame.outcome.error().map(ToOwned::to_owned),
    trace_address: path.clone(),
    subtraces: frame.children.len(),
  });

  for (child_pos, &child_index) in frame.children.iter().enumerate() {
    path.push(child_pos);
    collect_trace_call_frames(frames, child_index, path, entries);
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
      let result = frame.outcome.success().map(|(gas_used, output)| {
        EspaceTraceResult::Call(EspaceCallResult {
          gas_used,
          output: Bytes::new(output.to_vec()),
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
      let result = frame.outcome.success().map(|(gas_used, output)| {
        EspaceTraceResult::Create(EspaceCreateResult {
          gas_used,
          code: Bytes::new(output.to_vec()),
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
