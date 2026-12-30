//! Call tree for Parity `trace_call` simulations.

use cfx_executor::{
  observer::{
    AsTracer, CallTracer, CheckpointTracer, DrainTrace, InternalTransferTracer, OpcodeTracer,
    SetAuthTracer, StorageTracer, TracerTrait,
  },
  stack::{FrameResult, FrameReturn},
};
use cfx_types::{Address, Space, U256};
use cfx_vm_types::{ActionParams, ActionValue, CallType, CreateType, Error as VmError};
use typemap::ShareDebugMap;

use super::{FrameKind, FrameOutcome, TraceFrame};

pub(super) struct CallTreeKey;

impl typemap::Key for CallTreeKey {
  type Value = Vec<TraceFrame>;
}

/// Records the frames and child order of a simulated call.
#[derive(Default)]
pub struct CallTreeCollector {
  frames: Vec<TraceFrame>,
  stack: Vec<usize>,
}

impl CallTreeCollector {
  fn push_frame(&mut self, frame: TraceFrame) {
    let index = self.frames.len();
    self.frames.push(frame);

    if let Some(&parent) = self.stack.last() {
      self.frames[parent].children.push(index);
    }

    self.stack.push(index);
  }

  fn finish_frame(&mut self, result: &FrameResult, is_create: bool) {
    let Some(active) = self.stack.pop() else {
      return;
    };

    let frame = &mut self.frames[active];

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
          output: return_data.to_vec(),
        };
        if is_create && let Some(address) = create_address {
          frame.to = Some(*address);
        }
      }
      Ok(FrameReturn {
        apply_state: false,
        return_data,
        ..
      }) => {
        frame.outcome = FrameOutcome::Reverted(return_data.to_vec());
        if is_create {
          frame.to = None;
        }
      }
      Err(error) => {
        frame.outcome = FrameOutcome::Failed(vm_error_message(error));
        if is_create {
          frame.to = None;
        }
      }
    }
  }
}

impl AsTracer for CallTreeCollector {
  fn as_tracer<'a>(&'a mut self) -> Box<dyn 'a + TracerTrait> {
    Box::new(self)
  }
}

impl DrainTrace for CallTreeCollector {
  fn drain_trace(self, map: &mut ShareDebugMap) {
    map.insert::<CallTreeKey>(self.frames);
  }
}

impl CallTracer for CallTreeCollector {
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
      kind,
      from: params.sender,
      to,
      value,
      gas: params.gas,
      input: params.data.clone().unwrap_or_default(),
      outcome: FrameOutcome::Success {
        gas_used: U256::zero(),
        output: Vec::new(),
      },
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
      kind,
      from: params.sender,
      to: Some(params.address),
      value,
      gas: params.gas,
      input: params.code.as_deref().cloned().unwrap_or_default(),
      outcome: FrameOutcome::Success {
        gas_used: U256::zero(),
        output: Vec::new(),
      },
      children: Vec::new(),
    });
  }

  fn record_create_result(&mut self, result: &FrameResult) {
    self.finish_frame(result, true);
  }
}

impl OpcodeTracer for CallTreeCollector {
  fn selfdestruct(&mut self, _space: Space, contract: &Address, target: &Address, value: U256) {
    let Some(&parent) = self.stack.last() else {
      return;
    };

    let index = self.frames.len();
    self.frames.push(TraceFrame {
      kind: FrameKind::SelfDestruct,
      from: *contract,
      to: Some(*target),
      value: Some(value),
      gas: U256::zero(),
      input: Vec::new(),
      outcome: FrameOutcome::Success {
        gas_used: U256::zero(),
        output: Vec::new(),
      },
      children: Vec::new(),
    });

    self.frames[parent].children.push(index);
  }
}

impl CheckpointTracer for CallTreeCollector {}
impl InternalTransferTracer for CallTreeCollector {}
impl StorageTracer for CallTreeCollector {}
impl SetAuthTracer for CallTreeCollector {}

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
