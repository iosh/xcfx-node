use std::collections::BTreeMap;

use cfx_executor::{
  executive::ExecutionError, internal_contract::initialize_internal_contract_accounts,
  substate::Substate,
};
use cfx_parameters::consensus::ONE_CFX_IN_DRIP;
use cfx_types::{Address, AddressSpaceUtil, AddressWithSpace, H256, Space, U256};
use cfx_vm_types::Error as VmError;
use hex_literal::hex;
use primitives::{AccessListItem, Action, storage::STORAGE_LAYOUT_REGULAR_V0};
use xcfx_state::{State, balance::mint_balance};

use crate::{
  chain_spec::{ChainIds, ChainSpec},
  test_support::MemoryDatabase,
  transaction_request::{NativeTransactionType, RequestSpace, TransactionRequest},
};

use super::{
  AccessListResult, AccountOverride, Simulation, SimulationEnv, SimulationError, SimulationFailure,
  SimulationOverrides, SimulationRequest, StateOverrides, StorageOverride, TransactionEstimate,
};

const CORE_SENDER: Address = Address::repeat_byte(0x10);
const ESPACE_SENDER: Address = Address::repeat_byte(0x20);
const CORE_CONTRACT: Address = Address::repeat_byte(0x80);
const ESPACE_CONTRACT: Address = Address::repeat_byte(0xaa);

struct Fixture {
  chain: ChainSpec,
  snapshot: MemoryDatabase,
}

impl Fixture {
  fn new(setup: impl FnOnce(&mut State<'_>)) -> Self {
    let chain = ChainSpec::new(ChainIds {
      chain_id: 10,
      espace_chain_id: 10,
      network_id: 10,
    });
    let mut snapshot = MemoryDatabase::default();
    {
      let mut state = State::borrow_database(&mut snapshot).unwrap();
      let init = chain
        .machine()
        .internal_contracts()
        .initialized_at_genesis();
      initialize_internal_contract_accounts(&mut state, init).unwrap();
      let funding = U256::from(1_000) * U256::from(ONE_CFX_IN_DRIP);
      mint_balance(&mut state, &CORE_SENDER.with_native_space(), funding).unwrap();
      mint_balance(&mut state, &ESPACE_SENDER.with_evm_space(), funding).unwrap();
      setup(&mut state);
      state.commit_cache(false);
      state.apply_changes_to_storage(None).unwrap();
    }
    Self { chain, snapshot }
  }

  fn simulation(
    &self,
    request: TransactionRequest,
    overrides: SimulationOverrides,
  ) -> Simulation<'_> {
    let env = SimulationEnv {
      parent_epoch_height: 1,
      parent_hash: H256::from_low_u64_be(1),
      next_block_number: 2,
      author: CORE_SENDER,
      timestamp: 1_700_000_000,
      gas_limit: U256::from(30_000_000u64),
      base_price: self.chain.machine().params().init_base_price(),
      pos_view: 0,
      finalized_epoch: 0,
      genesis_hash_entries: Vec::new(),
    };
    Simulation::new(
      self.chain.machine().as_ref(),
      Box::new(self.snapshot.clone()),
      env,
      SimulationRequest::new(request).unwrap(),
      overrides,
    )
    .unwrap()
  }

  fn call(
    &self,
    request: TransactionRequest,
    overrides: SimulationOverrides,
  ) -> Result<Vec<u8>, SimulationError> {
    self.simulation(request, overrides).call()
  }

  fn estimate(&self, request: TransactionRequest) -> TransactionEstimate {
    self
      .simulation(request, SimulationOverrides::default())
      .estimate()
      .unwrap()
  }

  fn create_access_list(
    &self,
    request: TransactionRequest,
    overrides: SimulationOverrides,
  ) -> AccessListResult {
    self
      .simulation(request, overrides)
      .create_access_list()
      .unwrap()
  }

  fn committed_state(&self) -> State<'static> {
    State::from_database(Box::new(self.snapshot.clone())).unwrap()
  }
}

fn install_contract(
  state: &mut State<'_>,
  addr: AddressWithSpace,
  owner: Address,
  code: &[u8],
  storage: &[(u64, u64)],
) {
  let layout = Some(STORAGE_LAYOUT_REGULAR_V0);
  state
    .new_contract_with_admin(
      &addr,
      &owner,
      U256::zero(),
      layout,
      addr.space == Space::Native,
    )
    .unwrap();
  state
    .init_code(&addr, code.to_vec(), owner, H256::from_low_u64_be(1))
    .unwrap();
  let mut substate = Substate::new();
  for &(k, v) in storage {
    state
      .set_storage(
        &addr,
        slot(k).as_bytes().to_vec(),
        U256::from(v),
        owner,
        &mut substate,
      )
      .unwrap();
  }
}

fn call_tx(space: Space, to: Address, data: Vec<u8>) -> TransactionRequest {
  let (from, request_space) = match space {
    Space::Native => (
      CORE_SENDER,
      RequestSpace::Native {
        transaction_type: NativeTransactionType::Legacy,
        storage_limit: None,
        epoch_height: None,
      },
    ),
    Space::Ethereum => (
      ESPACE_SENDER,
      RequestSpace::Ethereum {
        authorization_list: None,
      },
    ),
  };
  TransactionRequest {
    from: Some(from),
    nonce: None,
    gas: None,
    action: Action::Call(to),
    value: U256::zero(),
    data,
    chain_id: None,
    gas_price: None,
    max_fee_per_gas: None,
    max_priority_fee_per_gas: None,
    access_list: None,
    space: request_space,
  }
}

fn overrides(
  accounts: impl IntoIterator<Item = (Address, AccountOverride)>,
) -> SimulationOverrides {
  SimulationOverrides {
    state: StateOverrides::new(accounts.into_iter().collect()),
    ..Default::default()
  }
}

fn slot(n: u64) -> H256 {
  let mut bytes = [0u8; 32];
  bytes[24..].copy_from_slice(&n.to_be_bytes());
  H256(bytes)
}

fn word(n: u64) -> Vec<u8> {
  slot(n).as_bytes().to_vec()
}

#[test]
fn call_overrides_and_state_isolation() {
  // sum = SLOAD(0) + SLOAD(1); SSTORE(0, sum); return sum.
  let sum_and_mutate = hex!("600054600154018060005560005260206000f3");
  let fx = Fixture::new(|state| {
    install_contract(
      state,
      ESPACE_CONTRACT.with_evm_space(),
      Address::zero(),
      &sum_and_mutate,
      &[(0, 10), (1, 32)],
    );
  });
  let req = || call_tx(Space::Ethereum, ESPACE_CONTRACT, Vec::new());

  // Baseline sees committed storage (10 + 32) and never persists its internal SSTORE.
  assert_eq!(
    fx.call(req(), SimulationOverrides::default()).unwrap(),
    word(42)
  );
  let committed = fx.committed_state();
  assert_eq!(
    committed
      .storage_at(&ESPACE_CONTRACT.with_evm_space(), slot(0).as_bytes())
      .unwrap(),
    U256::from(10)
  );

  // Diff preserves omitted slot 1 (100 + 32); Replace masks omitted slots to 0 (100 + 0).
  let storage_ov = |storage| {
    overrides([(
      ESPACE_CONTRACT,
      AccountOverride {
        storage: Some(storage),
        ..Default::default()
      },
    )])
  };
  let patch = BTreeMap::from([(slot(0), slot(100))]);
  assert_eq!(
    fx.call(req(), storage_ov(StorageOverride::Diff(patch.clone())))
      .unwrap(),
    word(132)
  );
  assert_eq!(
    fx.call(req(), storage_ov(StorageOverride::Replace(patch)))
      .unwrap(),
    word(100)
  );

  // Core code override propagates revert payload and unwind error chain without polluting state.
  // ABI-encoded Error("boom"): selector + offset(0x20) + len(4) + "boom".
  let payload = hex!(
    "08c379a0"
    "0000000000000000000000000000000000000000000000000000000000000020"
    "0000000000000000000000000000000000000000000000000000000000000004"
    "626f6f6d00000000000000000000000000000000000000000000000000000000"
  );
  let payload_len = u8::try_from(payload.len()).unwrap();
  let mut revert_code = vec![
    0x60,
    payload_len,
    0x60,
    0x0c,
    0x60,
    0x00,
    0x39,
    0x60,
    payload_len,
    0x60,
    0x00,
    0xfd,
  ];
  revert_code.extend_from_slice(&payload);
  let core_ov = overrides([(
    CORE_CONTRACT,
    AccountOverride {
      code: Some(revert_code),
      ..Default::default()
    },
  )]);
  let err = fx
    .call(call_tx(Space::Native, CORE_CONTRACT, Vec::new()), core_ov)
    .unwrap_err();
  let SimulationError::Execution(failure) = err else {
    panic!("expected execution failure, got {err:?}");
  };
  let SimulationFailure::Execution {
    error: ExecutionError::VmError(VmError::Reverted),
    output,
    errors,
  } = *failure
  else {
    panic!("expected VM revert, got {failure:?}");
  };
  assert_eq!(output, payload);
  assert!(
    errors
      .expect("Core unwind errors")
      .iter()
      .any(|(addr, msg)| *addr == CORE_CONTRACT && msg.contains("boom"))
  );
  assert!(
    committed
      .code(&CORE_CONTRACT.with_native_space())
      .unwrap()
      .is_none()
  );
}

#[test]
fn estimate_matches_executable_gas_and_core_collateral() {
  // SSTORE(0, CALLDATALOAD(0)); STOP
  let store_word = hex!("60003560005500");
  let fx = Fixture::new(|state| {
    install_contract(
      state,
      CORE_CONTRACT.with_native_space(),
      CORE_SENDER,
      &store_word,
      &[],
    );
    install_contract(
      state,
      ESPACE_CONTRACT.with_evm_space(),
      Address::zero(),
      &store_word,
      &[],
    );
  });

  // Core: writing a fresh slot requires >= 64 bytes of collateral and executes at the estimate.
  let core_base = call_tx(Space::Native, CORE_CONTRACT, word(7));
  let core_est = fx.estimate(core_base.clone());
  assert!(core_est.gas_limit >= U256::from(21_000));
  assert!(core_est.storage_limit >= 64);

  let core_with = |storage_limit| TransactionRequest {
    gas: Some(core_est.gas_limit),
    gas_price: Some(U256::from(1_000_000_000u64)),
    space: RequestSpace::Native {
      transaction_type: NativeTransactionType::Legacy,
      storage_limit: Some(storage_limit),
      epoch_height: None,
    },
    ..core_base.clone()
  };
  fx.call(
    core_with(core_est.storage_limit),
    SimulationOverrides::default(),
  )
  .unwrap();

  let err = fx
    .call(
      core_with(core_est.storage_limit - 1),
      SimulationOverrides::default(),
    )
    .unwrap_err();
  let SimulationError::Execution(failure) = err else {
    panic!("expected execution failure, got {err:?}");
  };
  assert!(matches!(
    *failure,
    SimulationFailure::Execution {
      error: ExecutionError::VmError(VmError::ExceedStorageLimit),
      ..
    }
  ));

  // eSpace: storage_limit is zero and the estimated gas_limit executes cleanly.
  let espace_base = call_tx(Space::Ethereum, ESPACE_CONTRACT, word(9));
  let espace_est = fx.estimate(espace_base.clone());
  assert_eq!(espace_est.storage_limit, 0);
  assert!(espace_est.gas_limit >= U256::from(21_000));
  let espace_exec = TransactionRequest {
    gas: Some(espace_est.gas_limit),
    gas_price: Some(U256::from(20_000_000_000u64)),
    ..espace_base
  };
  fx.call(espace_exec, SimulationOverrides::default())
    .unwrap();

  // Unbounded simulation gas that overflows U256 after forwarding/headroom returns Limit, not panic.
  let burner = Address::repeat_byte(0xcc);
  let caller = Address::repeat_byte(0xdd);
  let mut caller_code = hex!("6000600060006000600073").to_vec();
  caller_code.extend_from_slice(burner.as_bytes());
  caller_code.extend_from_slice(&hex!("5af15000"));
  let overflow_ov = overrides([
    (
      burner,
      AccountOverride {
        code: Some(vec![0xfe]),
        ..Default::default()
      },
    ),
    (
      caller,
      AccountOverride {
        code: Some(caller_code),
        ..Default::default()
      },
    ),
  ]);
  let max_gas_req = TransactionRequest {
    gas: Some(U256::MAX),
    ..call_tx(Space::Ethereum, caller, Vec::new())
  };
  assert!(matches!(
    fx.simulation(max_gas_req, overflow_ov).estimate(),
    Err(SimulationError::Limit(_))
  ));
}

#[test]
fn create_access_list_tracks_cold_targets_and_excludes_warm() {
  let fx = Fixture::new(|_| {});
  let contract_b = Address::repeat_byte(0xbb);
  let identity_precompile = Address::from_low_u64_be(4);

  // B: return SLOAD(5).
  let code_b = hex!("60055460005260206000f3").to_vec();
  // A: SLOAD(2) on self, STATICCALL precompile 0x04, STATICCALL contract_b.
  let mut code_a = hex!("600254506000600060006000600461fffffa50602060006000600073").to_vec();
  code_a.extend_from_slice(contract_b.as_bytes());
  code_a.extend_from_slice(&hex!("61fffffa5060206000f3"));

  let ov = overrides([
    (
      ESPACE_CONTRACT,
      AccountOverride {
        code: Some(code_a),
        ..Default::default()
      },
    ),
    (
      contract_b,
      AccountOverride {
        code: Some(code_b),
        storage: Some(StorageOverride::Diff(BTreeMap::from([(
          slot(5),
          slot(0x99),
        )]))),
        ..Default::default()
      },
    ),
  ]);

  let result = fx.create_access_list(call_tx(Space::Ethereum, ESPACE_CONTRACT, Vec::new()), ov);
  assert!(result.error.is_none());
  assert!(result.gas_used > U256::zero());
  assert_eq!(
    result.access_list,
    vec![
      AccessListItem {
        address: ESPACE_CONTRACT,
        storage_keys: vec![slot(2)],
      },
      AccessListItem {
        address: contract_b,
        storage_keys: vec![slot(5)],
      },
    ]
  );
  assert!(
    !result
      .access_list
      .iter()
      .any(|item| item.address == ESPACE_SENDER || item.address == identity_precompile)
  );

  // Public library boundaries return errors instead of panicking.
  let native_err = fx
    .simulation(
      call_tx(Space::Native, CORE_CONTRACT, Vec::new()),
      SimulationOverrides::default(),
    )
    .create_access_list()
    .unwrap_err();
  assert!(matches!(native_err, SimulationError::InvalidInput(_)));

  let invalid_auth_create = TransactionRequest {
    action: Action::Create,
    space: RequestSpace::Ethereum {
      authorization_list: Some(Vec::new()),
    },
    ..call_tx(Space::Ethereum, ESPACE_CONTRACT, Vec::new())
  };
  assert!(matches!(
    SimulationRequest::new(invalid_auth_create),
    Err(SimulationError::InvalidInput(_))
  ));
}
