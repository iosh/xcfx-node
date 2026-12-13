//! Parity / Conflux `trace_*` JSON formatters built from the neutral `ExecutionTrace`.

use cfx_addr::{EncodingOptions, Network, cfx_addr_encode};
use cfx_rpc_eth_types::Bytes;
use cfx_types::{Address, H256, Space, U64, U256};
use serde::Serialize;

use super::{ExecutionTrace, FrameKind, FrameOutcome, TraceFrame};

/// Metadata localizing an eSpace Parity trace entry to its block and transaction.
#[derive(Clone, Copy, Debug)]
pub(crate) struct EspaceTraceLocation {
  pub(crate) block_number: u64,
  pub(crate) block_hash: H256,
  pub(crate) transaction_hash: H256,
  pub(crate) transaction_position: usize,
}

/// Metadata localizing a Core Parity trace entry to its epoch, block, and transaction.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CoreTraceLocation {
  pub(crate) epoch_number: u64,
  pub(crate) epoch_hash: H256,
  pub(crate) block_hash: H256,
  pub(crate) transaction_hash: H256,
  pub(crate) transaction_position: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EspaceCallAction {
  pub(crate) from: Address,
  pub(crate) to: Address,
  pub(crate) value: U256,
  pub(crate) gas: U256,
  pub(crate) input: Bytes,
  pub(crate) call_type: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EspaceCreateAction {
  pub(crate) from: Address,
  pub(crate) value: U256,
  pub(crate) gas: U256,
  pub(crate) init: Bytes,
  pub(crate) create_type: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EspaceSuicideAction {
  pub(crate) address: Address,
  pub(crate) balance: U256,
  pub(crate) refund_address: Address,
}

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum EspaceTraceAction {
  Call(EspaceCallAction),
  Create(EspaceCreateAction),
  Suicide(EspaceSuicideAction),
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EspaceCallResult {
  pub(crate) gas_used: U256,
  pub(crate) output: Bytes,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EspaceCreateResult {
  pub(crate) gas_used: U256,
  pub(crate) code: Bytes,
  pub(crate) address: Address,
}

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum EspaceTraceResult {
  Call(EspaceCallResult),
  Create(EspaceCreateResult),
}

/// Core Parity trace fields shared by `trace_call` and localized `trace_transaction`/`trace_block`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EspaceTrace {
  #[serde(rename = "type")]
  pub(crate) trace_type: &'static str,
  pub(crate) action: EspaceTraceAction,
  pub(crate) result: Option<EspaceTraceResult>,
  #[serde(skip_serializing_if = "Option::is_none")]
  pub(crate) error: Option<String>,
  pub(crate) trace_address: Vec<usize>,
  pub(crate) subtraces: usize,
}

/// Localized Parity trace entry for eSpace `trace_transaction` and `trace_block`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EspaceLocalizedTrace {
  #[serde(flatten)]
  pub(crate) trace: EspaceTrace,
  pub(crate) transaction_position: usize,
  pub(crate) transaction_hash: H256,
  pub(crate) block_number: u64,
  pub(crate) block_hash: H256,
  pub(crate) valid: bool,
}

/// Result returned by eSpace `trace_call`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EspaceTraceCallResults {
  pub(crate) output: Bytes,
  pub(crate) trace: Vec<EspaceTrace>,
}

/// Formats a neutral `ExecutionTrace` into localized eSpace Parity traces.
pub(crate) fn espace_localized_traces(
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
pub(crate) fn espace_trace_call(trace: &ExecutionTrace) -> EspaceTraceCallResults {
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

fn espace_action_and_result(
  frame: &TraceFrame,
) -> (&'static str, EspaceTraceAction, Option<EspaceTraceResult>) {
  match frame.kind {
    FrameKind::Call | FrameKind::CallCode | FrameKind::DelegateCall | FrameKind::StaticCall => {
      let call_type = match frame.kind {
        FrameKind::Call => "call",
        FrameKind::CallCode => "callcode",
        FrameKind::DelegateCall => "delegatecall",
        FrameKind::StaticCall => "staticcall",
        _ => unreachable!(),
      };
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
    FrameKind::Create | FrameKind::Create2 => {
      let create_type = match frame.kind {
        FrameKind::Create2 => "create2",
        _ => "create",
      };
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
    FrameKind::SelfDestruct => {
      let action = EspaceTraceAction::Suicide(EspaceSuicideAction {
        address: frame.from,
        balance: frame.value.unwrap_or_default(),
        refund_address: frame.to.unwrap_or_default(),
      });
      ("suicide", action, None)
    }
  }
}

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum CoreTraceAction {
  #[serde(rename_all = "camelCase")]
  Call {
    space: Space,
    from: String,
    to: String,
    value: U256,
    gas: U256,
    input: Bytes,
    call_type: &'static str,
  },
  #[serde(rename_all = "camelCase")]
  CallResult {
    outcome: &'static str,
    gas_left: U256,
    return_data: Bytes,
  },
  #[serde(rename_all = "camelCase")]
  Create {
    space: Space,
    from: String,
    value: U256,
    gas: U256,
    init: Bytes,
    create_type: &'static str,
  },
  #[serde(rename_all = "camelCase")]
  CreateResult {
    outcome: &'static str,
    addr: String,
    gas_left: U256,
    return_data: Bytes,
  },
  #[serde(rename_all = "camelCase")]
  SelfDestruct {
    space: Space,
    address: String,
    balance: U256,
    refund_address: String,
  },
}

/// Core Space localized Parity trace entry (Conflux Core `trace_*` wire format).
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CoreLocalizedTrace {
  #[serde(rename = "type")]
  pub(crate) trace_type: &'static str,
  pub(crate) action: CoreTraceAction,
  pub(crate) valid: bool,
  pub(crate) epoch_hash: H256,
  pub(crate) epoch_number: U256,
  pub(crate) block_hash: H256,
  pub(crate) transaction_position: U64,
  pub(crate) transaction_hash: H256,
}

/// Formats a neutral `ExecutionTrace` into Conflux Core's flat `call`/`call_result` trace stream.
pub(crate) fn core_localized_traces(
  trace: &ExecutionTrace,
  location: CoreTraceLocation,
  network: Network,
) -> Vec<CoreLocalizedTrace> {
  let mut out = Vec::new();
  if trace.frames.is_empty() {
    return out;
  }

  visit_core_frames(&trace.frames, 0, false, location, network, &mut out);
  out
}

fn core_address(address: Address, network: Network) -> String {
  cfx_addr_encode(address.as_bytes(), network, EncodingOptions::Simple)
    .expect("local Core address conversion must succeed")
}

fn core_outcome_str(outcome: &FrameOutcome) -> &'static str {
  match outcome {
    FrameOutcome::Success { .. } => "success",
    FrameOutcome::Reverted { .. } => "reverted",
    FrameOutcome::Failed { .. } => "fail",
  }
}

fn visit_core_frames(
  frames: &[TraceFrame],
  index: usize,
  ancestor_reverted: bool,
  location: CoreTraceLocation,
  network: Network,
  out: &mut Vec<CoreLocalizedTrace>,
) {
  let frame = &frames[index];
  let reverted = ancestor_reverted || frame.outcome.is_reverted();
  let valid = !reverted;

  let push =
    |out: &mut Vec<CoreLocalizedTrace>, trace_type: &'static str, action: CoreTraceAction| {
      out.push(CoreLocalizedTrace {
        trace_type,
        action,
        valid,
        epoch_hash: location.epoch_hash,
        epoch_number: U256::from(location.epoch_number),
        block_hash: location.block_hash,
        transaction_position: U64::from(location.transaction_position),
        transaction_hash: location.transaction_hash,
      });
    };

  match frame.kind {
    FrameKind::Call | FrameKind::CallCode | FrameKind::DelegateCall | FrameKind::StaticCall => {
      let call_type = match frame.kind {
        FrameKind::Call => "call",
        FrameKind::CallCode => "callcode",
        FrameKind::DelegateCall => "delegatecall",
        FrameKind::StaticCall => "staticcall",
        _ => unreachable!(),
      };
      push(
        out,
        "call",
        CoreTraceAction::Call {
          space: Space::Native,
          from: core_address(frame.from, network),
          to: core_address(frame.to.unwrap_or_default(), network),
          value: frame.value.unwrap_or_default(),
          gas: frame.gas,
          input: Bytes::new(frame.input.clone()),
          call_type,
        },
      );

      for &child in &frame.children {
        visit_core_frames(frames, child, reverted, location, network, out);
      }

      push(
        out,
        "call_result",
        CoreTraceAction::CallResult {
          outcome: core_outcome_str(&frame.outcome),
          gas_left: frame.outcome.gas_left(),
          return_data: Bytes::new(frame.outcome.output().to_vec()),
        },
      );
    }
    FrameKind::Create | FrameKind::Create2 => {
      let create_type = match frame.kind {
        FrameKind::Create2 => "create2",
        _ => "create",
      };
      push(
        out,
        "create",
        CoreTraceAction::Create {
          space: Space::Native,
          from: core_address(frame.from, network),
          value: frame.value.unwrap_or_default(),
          gas: frame.gas,
          init: Bytes::new(frame.input.clone()),
          create_type,
        },
      );

      for &child in &frame.children {
        visit_core_frames(frames, child, reverted, location, network, out);
      }

      push(
        out,
        "create_result",
        CoreTraceAction::CreateResult {
          outcome: core_outcome_str(&frame.outcome),
          addr: core_address(frame.to.unwrap_or_default(), network),
          gas_left: frame.outcome.gas_left(),
          return_data: Bytes::new(frame.outcome.output().to_vec()),
        },
      );
    }
    FrameKind::SelfDestruct => {
      push(
        out,
        "self_destruct",
        CoreTraceAction::SelfDestruct {
          space: Space::Native,
          address: core_address(frame.from, network),
          balance: frame.value.unwrap_or_default(),
          refund_address: core_address(frame.to.unwrap_or_default(), network),
        },
      );
    }
  }
}
