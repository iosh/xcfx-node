//! Neutral execution-trace collector implementing `cfx_executor::observer` traits.

use cfx_executor::{
  executive::Executed,
  observer::{
    AsTracer, CallTracer, CheckpointTracer, DrainTrace, InternalTransferTracer, OpcodeTracer,
    SetAuthTracer, StorageTracer, TracerTrait,
  },
  stack::{FrameResult, FrameReturn},
};
use cfx_types::{Address, H256, Space, U256};
use cfx_vm_types::{ActionParams, ActionValue, CallType, CreateType, Error as VmError};
use typemap::ShareDebugMap;

use super::{FrameKind, FrameLog, FrameOutcome, TraceFrame};

struct ExecutionTraceKey;

impl typemap::Key for ExecutionTraceKey {
  type Value = ExecutionTrace;
}

/// Completed neutral frame tree produced by one transaction execution.
#[derive(Clone, Debug, Default)]
pub struct ExecutionTrace {
  pub frames: Vec<TraceFrame>,
}

impl ExecutionTrace {
  /// Extracts the trace drained into an `Executed` result.
  pub fn take_from_executed(executed: &mut Executed) -> Self {
    executed
      .ext_result
      .remove::<ExecutionTraceKey>()
      .unwrap_or_default()
  }
}

struct ActiveFrame {
  index: usize,
  next_position: u64,
}

/// Collects a neutral `ExecutionTrace` during `cfx-executor` transaction execution.
#[derive(Default)]
pub struct TraceCollector {
  frames: Vec<TraceFrame>,
  stack: Vec<ActiveFrame>,
}

impl TraceCollector {
  pub fn new() -> Self {
    Self::default()
  }

  fn push_frame(&mut self, frame: TraceFrame) {
    let index = self.frames.len();
    self.frames.push(frame);

    if let Some(parent) = self.stack.last_mut() {
      self.frames[parent.index].children.push(index);
      parent.next_position += 1;
    }

    self.stack.push(ActiveFrame {
      index,
      next_position: 0,
    });
  }

  fn finish_frame(&mut self, result: &FrameResult, is_create: bool) {
    let Some(active) = self.stack.pop() else {
      return;
    };

    let frame = &mut self.frames[active.index];

    match result {
      Ok(FrameReturn {
        gas_left,
        apply_state: true,
        return_data,
        create_address,
        ..
      }) => {
        frame.outcome = FrameOutcome::Success {
          gas_used: frame.gas.saturating_sub(*gas_left),
          gas_left: *gas_left,
          output: return_data.to_vec(),
        };
        if is_create && let Some(address) = create_address {
          frame.to = Some(*address);
        }
      }
      Ok(FrameReturn {
        gas_left,
        apply_state: false,
        return_data,
        ..
      }) => {
        let output = return_data.to_vec();
        let reason = decode_revert_reason(&output);
        frame.outcome = FrameOutcome::Reverted {
          gas_used: frame.gas.saturating_sub(*gas_left),
          gas_left: *gas_left,
          output,
          reason,
        };
        if is_create {
          frame.to = None;
        }
      }
      Err(error) => {
        frame.outcome = FrameOutcome::Failed {
          gas_used: frame.gas,
          error: vm_error_message(error),
        };
        if is_create {
          frame.to = None;
        }
      }
    }
  }
}

impl AsTracer for TraceCollector {
  fn as_tracer<'a>(&'a mut self) -> Box<dyn 'a + TracerTrait> {
    Box::new(self)
  }
}

impl DrainTrace for TraceCollector {
  fn drain_trace(self, map: &mut ShareDebugMap) {
    map.insert::<ExecutionTraceKey>(ExecutionTrace {
      frames: self.frames,
    });
  }
}

impl CallTracer for TraceCollector {
  fn record_call(&mut self, params: &ActionParams) {
    let kind = match params.call_type {
      CallType::Call | CallType::None => FrameKind::Call,
      CallType::CallCode => FrameKind::CallCode,
      CallType::DelegateCall => FrameKind::DelegateCall,
      CallType::StaticCall => FrameKind::StaticCall,
    };

    let to = match kind {
      FrameKind::CallCode | FrameKind::DelegateCall => Some(params.code_address),
      _ => Some(params.address),
    };

    let value = match params.value {
      ActionValue::Transfer(value) => Some(value),
      ActionValue::Apparent(_) => None,
    };

    self.push_frame(TraceFrame {
      space: params.space,
      kind,
      from: params.sender,
      to,
      value,
      gas: params.gas,
      input: params.data.clone().unwrap_or_default(),
      outcome: FrameOutcome::Success {
        gas_used: U256::zero(),
        gas_left: params.gas,
        output: Vec::new(),
      },
      logs: Vec::new(),
      children: Vec::new(),
    });
  }

  fn record_call_result(&mut self, result: &FrameResult) {
    self.finish_frame(result, false);
  }

  fn record_create(&mut self, params: &ActionParams) {
    let kind = match params.create_type {
      CreateType::CREATE2 => FrameKind::Create2,
      CreateType::CREATE | CreateType::None => FrameKind::Create,
    };

    let value = match params.value {
      ActionValue::Transfer(value) => Some(value),
      ActionValue::Apparent(_) => None,
    };

    self.push_frame(TraceFrame {
      space: params.space,
      kind,
      from: params.sender,
      to: Some(params.address),
      value,
      gas: params.gas,
      input: params.code.as_deref().cloned().unwrap_or_default(),
      outcome: FrameOutcome::Success {
        gas_used: U256::zero(),
        gas_left: params.gas,
        output: Vec::new(),
      },
      logs: Vec::new(),
      children: Vec::new(),
    });
  }

  fn record_create_result(&mut self, result: &FrameResult) {
    self.finish_frame(result, true);
  }
}

impl OpcodeTracer for TraceCollector {
  // Executor invokes `log` and `selfdestruct` unconditionally, without needing
  // per-instruction `do_trace_opcode` stepping enabled.
  fn log(&mut self, address: &Address, topics: &Vec<H256>, data: &[u8]) {
    let Some(current) = self.stack.last_mut() else {
      return;
    };

    let position = current.next_position;
    current.next_position += 1;
    self.frames[current.index].logs.push(FrameLog {
      address: *address,
      topics: topics.clone(),
      data: data.to_vec(),
      position,
    });
  }

  fn selfdestruct(&mut self, space: Space, contract: &Address, target: &Address, value: U256) {
    let Some(parent) = self.stack.last_mut() else {
      return;
    };

    let index = self.frames.len();
    self.frames.push(TraceFrame {
      space,
      kind: FrameKind::SelfDestruct,
      from: *contract,
      to: Some(*target),
      value: Some(value),
      gas: U256::zero(),
      input: Vec::new(),
      outcome: FrameOutcome::Success {
        gas_used: U256::zero(),
        gas_left: U256::zero(),
        output: Vec::new(),
      },
      logs: Vec::new(),
      children: Vec::new(),
    });

    self.frames[parent.index].children.push(index);
    parent.next_position += 1;
  }
}

impl CheckpointTracer for TraceCollector {}
impl InternalTransferTracer for TraceCollector {}
impl StorageTracer for TraceCollector {}
impl SetAuthTracer for TraceCollector {}

fn vm_error_message(error: &VmError) -> String {
  match error {
    VmError::OutOfGas => "out of gas".to_string(),
    VmError::BadJumpDestination { .. } => "invalid jump destination".to_string(),
    VmError::BadInstruction { .. } => "invalid opcode".to_string(),
    VmError::StackUnderflow { .. } => "stack underflow".to_string(),
    VmError::OutOfStack { .. } => "stack limit reached".to_string(),
    VmError::MutableCallInStaticContext => "write protection".to_string(),
    VmError::OutOfBounds => "return data out of bounds".to_string(),
    VmError::Reverted => "execution reverted".to_string(),
    other => other.to_string(),
  }
}

/// Decodes standard Solidity `Error(string)` and `Panic(uint256)` revert payloads
/// for Geth `callTracer`'s `revertReason` field (unlike Core's estimate unwind
/// string helper, which only formats `Error(string)` via `solidity_abi`).
pub(super) fn decode_revert_reason(output: &[u8]) -> Option<String> {
  const ERROR_SELECTOR: [u8; 4] = [0x08, 0xc3, 0x79, 0xa0];
  const PANIC_SELECTOR: [u8; 4] = [0x4e, 0x48, 0x7b, 0x71];

  if output.len() < 4 {
    return None;
  }

  let selector = &output[..4];
  let payload = &output[4..];

  if selector == ERROR_SELECTOR {
    return decode_abi_string(payload);
  }

  if selector == PANIC_SELECTOR && payload.len() >= 32 {
    let code = U256::from_big_endian(&payload[..32]);
    return Some(panic_reason(code));
  }

  None
}

fn decode_abi_string(payload: &[u8]) -> Option<String> {
  if payload.len() < 64 {
    return None;
  }

  let offset = usize::try_from(U256::from_big_endian(&payload[..32])).ok()?;
  let len_end = offset.checked_add(32)?;
  if len_end > payload.len() {
    return None;
  }

  let len = usize::try_from(U256::from_big_endian(&payload[offset..len_end])).ok()?;
  let data_end = len_end.checked_add(len)?;
  if data_end > payload.len() {
    return None;
  }

  String::from_utf8(payload[len_end..data_end].to_vec()).ok()
}

fn panic_reason(code: U256) -> String {
  if code > U256::from(u64::MAX) {
    return format!("panic: {code:#x}");
  }

  let description = match code.as_u64() {
    0x00 => "generic panic",
    0x01 => "assertion failed",
    0x11 => "arithmetic underflow or overflow",
    0x12 => "division or modulo by zero",
    0x21 => "enum conversion out of bounds",
    0x22 => "incorrectly encoded storage byte array",
    0x31 => "pop on empty array",
    0x32 => "array index out of bounds",
    0x41 => "out of memory",
    0x51 => "zero-initialized variable of internal function type",
    other => return format!("panic: 0x{other:x}"),
  };

  format!("panic: {description} (0x{:02x})", code.as_u64())
}
