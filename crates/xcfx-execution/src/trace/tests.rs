use std::collections::BTreeMap;

use cfx_addr::Network;
use cfx_executor::internal_contract::initialize_internal_contract_accounts;
use cfx_parameters::consensus::ONE_CFX_IN_DRIP;
use cfx_types::{Address, AddressSpaceUtil, H256, Space, U64, U256};
use hex_literal::hex;
use primitives::Action;
use xcfx_state::{State, balance::mint_balance};

use crate::{
  chain_spec::{ChainIds, ChainSpec},
  simulation::{
    AccountOverride, Simulation, SimulationEnv, SimulationOverrides, SimulationRequest,
    StateOverrides,
  },
  test_support::MemoryDatabase,
  transaction_request::{RequestSpace, TransactionRequest},
};

use super::{
  ExecutionTrace, FrameKind, FrameOutcome, TraceFrame,
  collector::decode_revert_reason,
  geth::{CallTracerConfig, GethTraceOutput, GethTracer},
  parity::{
    CoreTraceAction, CoreTraceLocation, EspaceTraceLocation, core_localized_traces,
    espace_localized_traces, espace_trace_call,
  },
};

#[test]
fn trace_execution_captures_nested_revert_logs_and_formats_geth_and_parity() {
  let chain = ChainSpec::new(ChainIds {
    chain_id: 10,
    espace_chain_id: 10,
    network_id: 10,
  });
  let sender = Address::repeat_byte(0x20);
  let caller_contract = Address::repeat_byte(0xaa);
  let callee_contract = Address::repeat_byte(0xbb);

  let mut db = MemoryDatabase::default();
  {
    let mut state = State::borrow_database(&mut db).unwrap();
    let init = chain
      .machine()
      .internal_contracts()
      .initialized_at_genesis();
    initialize_internal_contract_accounts(&mut state, init).unwrap();
    mint_balance(
      &mut state,
      &sender.with_evm_space(),
      U256::from(100) * U256::from(ONE_CFX_IN_DRIP),
    )
    .unwrap();
    state.commit_cache(false);
    state.apply_changes_to_storage(None).unwrap();
  }

  // Callee: LOG0(0,0), then REVERT with ABI-encoded Error("boom").
  let revert_payload = hex!(
    "08c379a0"
    "0000000000000000000000000000000000000000000000000000000000000020"
    "0000000000000000000000000000000000000000000000000000000000000004"
    "626f6f6d00000000000000000000000000000000000000000000000000000000"
  );
  let revert_payload_len = u8::try_from(revert_payload.len()).unwrap();
  let mut callee_code = vec![
    0x60,
    0x00,
    0x60,
    0x00,
    0xa0, // LOG0(0, 0)
    0x60,
    revert_payload_len,
    0x60,
    0x11, // payload offset = 5 + 7 + 5 = 17
    0x60,
    0x00,
    0x39, // CODECOPY
    0x60,
    revert_payload_len,
    0x60,
    0x00,
    0xfd, // REVERT
  ];
  callee_code.extend_from_slice(&revert_payload);

  // Caller: MSTORE(0, 0x12345678), LOG0(0,0) [pos 0], CALL(callee, data=0x12345678) [pos 1],
  // ignore child revert, LOG0(0,0) [pos 2], STOP.
  let mut caller_code = hex!(
    "6312345678600052"
    "60006000a0"
    "600060006004601c600073"
  )
  .to_vec();
  caller_code.extend_from_slice(callee_contract.as_bytes());
  caller_code.extend_from_slice(&hex!("61fffff15060006000a000"));

  let overrides = SimulationOverrides {
    state: StateOverrides::new(BTreeMap::from([
      (
        caller_contract,
        AccountOverride {
          code: Some(caller_code),
          ..Default::default()
        },
      ),
      (
        callee_contract,
        AccountOverride {
          code: Some(callee_code),
          ..Default::default()
        },
      ),
    ])),
    ..Default::default()
  };

  let request = TransactionRequest {
    from: Some(sender),
    nonce: None,
    gas: Some(U256::from(500_000u64)),
    action: Action::Call(caller_contract),
    value: U256::zero(),
    data: hex!("aabbccdd0102").to_vec(),
    chain_id: None,
    gas_price: None,
    max_fee_per_gas: None,
    max_priority_fee_per_gas: None,
    access_list: None,
    space: RequestSpace::Ethereum {
      authorization_list: None,
    },
  };

  let env = SimulationEnv {
    parent_epoch_height: 1,
    parent_hash: H256::from_low_u64_be(1),
    next_block_number: 2,
    author: sender,
    timestamp: 1_700_000_000,
    gas_limit: U256::from(30_000_000u64),
    base_price: chain.machine().params().init_base_price(),
    pos_view: 0,
    finalized_epoch: 0,
    genesis_hash_entries: Vec::new(),
  };

  let (trace, tx_gas_used) = Simulation::new(
    chain.machine().as_ref(),
    Box::new(db),
    env,
    SimulationRequest::new(request).unwrap(),
    overrides,
  )
  .unwrap()
  .trace_execution()
  .unwrap();

  assert!(tx_gas_used >= U256::from(21_000u64));
  assert!(
    trace
      .frames
      .iter()
      .all(|frame| frame.space == Space::Ethereum)
  );

  // Geth callTracer with logs: root keeps pos 0 & 2 logs; reverted child hides its log and decodes reason.
  let GethTraceOutput::Call(root) = GethTraceOutput::from_execution(
    &trace,
    tx_gas_used,
    GethTracer::Call(CallTracerConfig {
      only_top_call: false,
      with_log: true,
    }),
  ) else {
    panic!("expected Call output");
  };
  assert_eq!(root.kind, "CALL");
  assert_eq!(root.gas_used, tx_gas_used);
  assert!(root.error.is_none());
  assert_eq!(root.logs.len(), 2);
  assert_eq!(root.logs[0].position, U64::from(0));
  assert_eq!(root.logs[1].position, U64::from(2));
  assert_eq!(root.calls.len(), 1);
  let child = &root.calls[0];
  assert_eq!(child.to, Some(callee_contract));
  assert_eq!(child.error.as_deref(), Some("execution reverted"));
  assert_eq!(child.revert_reason.as_deref(), Some("boom"));
  assert!(child.logs.is_empty());

  // onlyTopCall suppresses child frames; 4byteTracer counts both selectors with payload lengths.
  let GethTraceOutput::Call(top_only) = GethTraceOutput::from_execution(
    &trace,
    tx_gas_used,
    GethTracer::Call(CallTracerConfig {
      only_top_call: true,
      with_log: false,
    }),
  ) else {
    panic!("expected Call output");
  };
  assert!(top_only.calls.is_empty());
  assert!(top_only.logs.is_empty());

  let GethTraceOutput::FourByte(counts) =
    GethTraceOutput::from_execution(&trace, tx_gas_used, GethTracer::FourByte)
  else {
    panic!("expected FourByte output");
  };
  assert_eq!(counts.get("0xaabbccdd-2"), Some(&1));
  assert_eq!(counts.get("0x12345678-0"), Some(&1));

  // eSpace Parity trace_call + localized traces: root valid=true, child valid=false at [0].
  let call_traces = espace_trace_call(&trace);
  assert_eq!(call_traces.trace.len(), 2);
  assert_eq!(call_traces.trace[0].trace_address, Vec::<usize>::new());
  assert_eq!(call_traces.trace[0].subtraces, 1);
  assert_eq!(call_traces.trace[1].trace_address, vec![0]);
  assert!(call_traces.trace[1].result.is_none());

  let localized = espace_localized_traces(
    &trace,
    EspaceTraceLocation {
      block_number: 2,
      block_hash: H256::from_low_u64_be(2),
      transaction_hash: H256::from_low_u64_be(3),
      transaction_position: 0,
    },
  );
  assert!(localized[0].valid);
  assert!(!localized[1].valid);
}

#[test]
fn formatters_propagate_ancestor_revert_across_create_selfdestruct_and_panic_reasons() {
  let panic_overflow = hex!(
    "4e487b71"
    "0000000000000000000000000000000000000000000000000000000000000011"
  );
  assert_eq!(
    decode_revert_reason(&panic_overflow).as_deref(),
    Some("panic: arithmetic underflow or overflow (0x11)")
  );

  // Reverted root CREATE2 with a succeeded Native SELFDESTRUCT and a cross-space eSpace child:
  // ancestor revert marks all emitted traces invalid, and Core traces filter out non-Native frames.
  let trace = ExecutionTrace {
    frames: vec![
      TraceFrame {
        space: Space::Native,
        kind: FrameKind::Create2,
        from: Address::repeat_byte(0x10),
        to: None,
        value: Some(U256::zero()),
        gas: U256::from(100_000u64),
        input: vec![0x60, 0x00],
        outcome: FrameOutcome::Reverted {
          gas_used: U256::from(5_000u64),
          gas_left: U256::from(95_000u64),
          output: panic_overflow.to_vec(),
          reason: decode_revert_reason(&panic_overflow),
        },
        logs: Vec::new(),
        children: vec![1, 2],
      },
      TraceFrame {
        space: Space::Native,
        kind: FrameKind::SelfDestruct,
        from: Address::repeat_byte(0x80),
        to: Some(Address::repeat_byte(0x10)),
        value: Some(U256::from(42u64)),
        gas: U256::zero(),
        input: Vec::new(),
        outcome: FrameOutcome::Success {
          gas_used: U256::zero(),
          gas_left: U256::zero(),
          output: Vec::new(),
        },
        logs: Vec::new(),
        children: Vec::new(),
      },
      TraceFrame {
        space: Space::Ethereum,
        kind: FrameKind::Call,
        from: Address::repeat_byte(0x22),
        to: Some(Address::repeat_byte(0x33)),
        value: Some(U256::zero()),
        gas: U256::from(10_000u64),
        input: Vec::new(),
        outcome: FrameOutcome::Success {
          gas_used: U256::from(1_000u64),
          gas_left: U256::from(9_000u64),
          output: Vec::new(),
        },
        logs: Vec::new(),
        children: Vec::new(),
      },
    ],
  };

  let core = core_localized_traces(
    &trace,
    CoreTraceLocation {
      epoch_number: 5,
      epoch_hash: H256::from_low_u64_be(5),
      block_hash: H256::from_low_u64_be(6),
      transaction_hash: H256::from_low_u64_be(7),
      transaction_position: 1,
    },
    Network::Test,
  );
  // Core filters to Space::Native and emits create -> suicide -> create_result, all invalid.
  let types: Vec<&str> = core.iter().map(|entry| entry.trace_type).collect();
  assert_eq!(types, vec!["create", "suicide", "create_result"]);
  assert!(core.iter().all(|entry| !entry.valid));
  assert!(matches!(
    core[0].action,
    CoreTraceAction::Create {
      space: Space::Native,
      ..
    }
  ));
  assert!(matches!(
    core[1].action,
    CoreTraceAction::SelfDestruct {
      space: Space::Native,
      ..
    }
  ));

  let espace = espace_localized_traces(
    &trace,
    EspaceTraceLocation {
      block_number: 5,
      block_hash: H256::from_low_u64_be(5),
      transaction_hash: H256::from_low_u64_be(7),
      transaction_position: 1,
    },
  );
  assert_eq!(espace.len(), 3);
  assert_eq!(espace[0].trace.trace_type, "create");
  assert_eq!(espace[1].trace.trace_type, "suicide");
  assert_eq!(espace[2].trace.trace_type, "call");
  assert!(espace.iter().all(|entry| !entry.valid));
}
