use std::collections::BTreeMap;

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
  collector::decode_revert_reason,
  geth::{CallTracerConfig, GethTraceOutput, GethTracer},
  parity::espace_trace_call,
};

#[test]
fn simulated_call_keeps_reverted_child_frames_but_discards_their_logs() {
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

  let call_traces = espace_trace_call(&trace);
  assert_eq!(call_traces.trace.len(), 2);
  assert_eq!(call_traces.trace[0].trace_address, Vec::<usize>::new());
  assert_eq!(call_traces.trace[0].subtraces, 1);
  assert_eq!(call_traces.trace[1].trace_address, vec![0]);
  assert!(call_traces.trace[1].result.is_none());
}

#[test]
fn decodes_solidity_arithmetic_panic() {
  let panic_overflow = hex!(
    "4e487b71"
    "0000000000000000000000000000000000000000000000000000000000000011"
  );
  assert_eq!(
    decode_revert_reason(&panic_overflow).as_deref(),
    Some("panic: arithmetic underflow or overflow (0x11)")
  );
}
