use std::{
  sync::{Arc, Mutex},
  task::{Context, Poll},
};

use alloy_json_rpc::RequestPacket;
use alloy_rpc_client::RpcClient;
use alloy_transport::mock::{Asserter, MockTransport};
use cfx_addr::Network;
use cfx_parameters::internal_contract_addresses::SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS;
use cfx_rpc_cfx_types::{Block, BlockTransactions, Bytes, RpcAddress};
use cfx_types::{Address, AddressSpaceUtil, H256, Space, U256};
use hex_literal::hex;
use keccak_hash::keccak;
use primitives::StorageKey;
use serde_json::{Value, json};
use tower_service::Service;
use xcfx_rpc_client::{ConfluxRpcClient, CoreRpcClient, EspaceRpcClient};
use xcfx_state::database::StorageEntry;

use crate::{
  base::ForkBase,
  state::{StateKey, StateValue},
  test_support::base,
};

use super::{ForkReadError, rpc::ForkRpc};

pub(super) fn pivot(base: &ForkBase) -> Block {
  Block {
    hash: base.pivot_hash,
    parent_hash: H256::zero(),
    height: base.epoch_height.into(),
    miner: RpcAddress::try_from_h160(Address::zero(), Network::Id(base.network.network_id))
      .unwrap(),
    deferred_state_root: H256::zero(),
    deferred_receipts_root: H256::zero(),
    deferred_logs_bloom_hash: H256::zero(),
    blame: 0.into(),
    transactions_root: H256::zero(),
    epoch_number: Some(base.epoch_height.into()),
    block_number: Some(base.pivot_block_number.into()),
    gas_limit: base.header_gas_limit,
    gas_used: Some(U256::zero()),
    base_fee_per_gas: None,
    timestamp: base.timestamp.into(),
    difficulty: U256::one(),
    pow_quality: None,
    referee_hashes: vec![],
    adaptive: false,
    nonce: U256::zero(),
    transactions: BlockTransactions::Hashes(vec![]),
    size: None,
    custom: vec![],
    pos_reference: Some(base.pos_reference),
  }
}

pub(super) fn rpc(asserter: &Asserter) -> ForkRpc {
  ForkRpc::from_parts(
    Arc::new(base()),
    ConfluxRpcClient::new(
      CoreRpcClient::new(RpcClient::mocked(asserter.clone())),
      EspaceRpcClient::new(RpcClient::mocked(Asserter::new())),
    ),
  )
}

#[derive(Clone)]
struct RecordingTransport {
  inner: MockTransport,
  requests: Arc<Mutex<Vec<Value>>>,
}

impl Service<RequestPacket> for RecordingTransport {
  type Response = <MockTransport as Service<RequestPacket>>::Response;
  type Error = <MockTransport as Service<RequestPacket>>::Error;
  type Future = <MockTransport as Service<RequestPacket>>::Future;

  fn poll_ready(&mut self, context: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
    self.inner.poll_ready(context)
  }

  fn call(&mut self, request: RequestPacket) -> Self::Future {
    self
      .requests
      .lock()
      .unwrap()
      .push(serde_json::to_value(&request).unwrap());
    self.inner.call(request)
  }
}

fn bool_result(value: u8) -> Bytes {
  let mut word = vec![0; 32];
  word[31] = value;
  word.into()
}

#[tokio::test]
async fn all_address_sponsorship_does_not_invent_personal_entries() {
  let responses = Asserter::new();
  let rpc = rpc(&responses);
  let header = pivot(&rpc.base);
  let contract = Address::from([0x80; 20]);
  responses.push_success(&Some(header.clone()));
  responses.push_success(&bool_result(1));
  responses.push_success(&Some(header));
  let personal = rpc
    .state_value(StateKey::SponsorWhitelist {
      contract,
      user: Address::from([0x10; 20]),
    })
    .await
    .unwrap();
  assert!(matches!(personal, Some(StateValue::HiddenWhitelistEntry)));
  assert!(responses.read_q().is_empty());
}

#[tokio::test]
async fn personal_whitelist_is_exact_when_the_base_global_entry_is_off() {
  for present in [false, true] {
    let responses = Asserter::new();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let transport = RecordingTransport {
      inner: MockTransport::new(responses.clone()),
      requests: Arc::clone(&requests),
    };
    let rpc = ForkRpc::from_parts(
      Arc::new(base()),
      ConfluxRpcClient::new(
        CoreRpcClient::new(RpcClient::new(transport, true)),
        EspaceRpcClient::new(RpcClient::mocked(Asserter::new())),
      ),
    );
    let header = pivot(&rpc.base);
    responses.push_success(&Some(header.clone()));
    responses.push_success(&bool_result(0));
    responses.push_success(&bool_result(u8::from(present)));
    responses.push_success(&Some(header));
    let value = rpc
      .state_value(StateKey::SponsorWhitelist {
        contract: Address::from([0x80; 20]),
        user: Address::from([0x10; 20]),
      })
      .await
      .unwrap();
    assert_eq!(
      value.map(|value| value.storage()),
      present.then(|| StorageEntry::with_unknown_owner(U256::one()))
    );
    assert!(responses.read_q().is_empty());

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for request in [requests.first().unwrap(), requests.last().unwrap()] {
      assert_eq!(request["method"], "cfx_getBlockByEpochNumber");
      assert_eq!(request["params"], json!(["0x7", false]));
    }
    let builtin = RpcAddress::try_from_h160(
      SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS,
      Network::Id(rpc.base.network.network_id),
    )
    .unwrap();
    for (request, signature, arguments) in [
      (
        &requests[1],
        "isAllWhitelisted(address)",
        hex!("0000000000000000000000008080808080808080808080808080808080808080").as_slice(),
      ),
      (
        &requests[2],
        "isWhitelisted(address,address)",
        hex!(
          "0000000000000000000000008080808080808080808080808080808080808080
         0000000000000000000000001010101010101010101010101010101010101010"
        )
        .as_slice(),
      ),
    ] {
      assert_eq!(request["method"], "cfx_call");
      assert_eq!(
        request["params"][0]["to"],
        serde_json::to_value(&builtin).unwrap()
      );
      assert_eq!(
        request["params"][1],
        json!({"blockHash": rpc.base.pivot_hash, "requirePivot": true})
      );
      let data: Bytes = serde_json::from_value(request["params"][0]["data"].clone()).unwrap();
      let data = data.into_vec();
      assert_eq!(&data[..4], &keccak_hash::keccak(signature).as_bytes()[..4]);
      assert_eq!(&data[4..], arguments);
    }
  }
}

#[tokio::test]
async fn whitelist_rpc_and_abi_errors_are_not_absence() {
  let responses = Asserter::new();
  let rpc = rpc(&responses);
  let key = StateKey::SponsorWhitelist {
    contract: Address::from([0x80; 20]),
    user: Address::zero(),
  };
  responses.push_success(&Some(pivot(&rpc.base)));
  responses.push_failure_msg("unavailable state");
  assert!(matches!(
    rpc.state_value(key).await,
    Err(ForkReadError::Rpc(_))
  ));

  responses.push_success(&Some(pivot(&rpc.base)));
  responses.push_success(&bool_result(2));
  assert!(matches!(
    rpc.state_value(key).await,
    Err(ForkReadError::InvalidResponse(_))
  ));
}

#[test]
fn whitelist_keys_are_recognized_only_in_the_native_builtin() {
  let builtin = SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS;
  let contract = Address::from([0x80; 20]);
  let user = Address::from([0x10; 20]);
  let key = [contract.as_bytes(), user.as_bytes()].concat();
  assert_eq!(
    StateKey::try_from(StorageKey::new_storage_key(&builtin, &key).with_native_space()).unwrap(),
    StateKey::SponsorWhitelist { contract, user }
  );
  assert!(matches!(
    StateKey::try_from(StorageKey::new_storage_key(&builtin, &key).with_space(Space::Ethereum)),
    Err(ForkReadError::Unsupported(_))
  ));
  assert!(matches!(
    StateKey::try_from(StorageKey::new_storage_key(&contract, &key).with_native_space()),
    Err(ForkReadError::Unsupported(_))
  ));
  assert!(matches!(
    StateKey::try_from(StorageKey::new_storage_key(&builtin, &[0; 32]).with_native_space()),
    Ok(StateKey::Storage { .. })
  ));
  assert!(matches!(
    StateKey::try_from(StorageKey::AccountKey(&[0; 19]).with_native_space()),
    Err(ForkReadError::Unsupported(_))
  ));
  assert!(matches!(
    StateKey::try_from(
      StorageKey::CodeKey {
        address_bytes: &[0; 20],
        code_hash_bytes: &[0; 31],
      }
      .with_native_space()
    ),
    Err(ForkReadError::Unsupported(_))
  ));
}

#[tokio::test]
async fn espace_state_reads_encode_canonical_block_id_and_reject_future_history() {
  let responses = Asserter::new();
  let requests = Arc::new(Mutex::new(Vec::new()));
  let transport = RecordingTransport {
    inner: MockTransport::new(responses.clone()),
    requests: Arc::clone(&requests),
  };
  let rpc = ForkRpc::from_parts(
    Arc::new(base()),
    ConfluxRpcClient::new(
      CoreRpcClient::new(RpcClient::mocked(Asserter::new())),
      EspaceRpcClient::new(RpcClient::new(transport, true)),
    ),
  );
  let address = Address::from([0x22; 20]).with_evm_space();
  let code = vec![0x60, 0x00];
  let slot = H256::from_low_u64_be(5);

  responses.push_success(&U256::from(100));
  responses.push_success(&U256::from(7));
  responses.push_success(&cfx_rpc_eth_types::Bytes(code.clone()));
  let account = rpc
    .state_value(StateKey::Account(address))
    .await
    .unwrap()
    .unwrap();
  assert_eq!(account.account().balance, U256::from(100));
  assert_eq!(account.account().nonce, U256::from(7));
  assert_eq!(account.account().code_hash, keccak(&code));

  responses.push_success(&H256::from_low_u64_be(42));
  let storage = rpc
    .state_value(StateKey::Storage { address, slot })
    .await
    .unwrap()
    .unwrap();
  assert_eq!(storage.storage().value(), U256::from(42));

  let expected_block = json!({
    "blockHash": rpc.base.pivot_hash,
    "requireCanonical": true,
  });
  {
    let recorded = requests.lock().unwrap();
    let methods: Vec<_> = recorded
      .iter()
      .map(|req| req["method"].as_str().unwrap())
      .collect();
    assert_eq!(
      methods,
      vec![
        "eth_getBalance",
        "eth_getTransactionCount",
        "eth_getCode",
        "eth_getStorageAt",
      ]
    );
    for req in recorded.iter() {
      assert_eq!(
        req["params"].as_array().unwrap().last(),
        Some(&expected_block)
      );
    }
  }

  let future_epoch = rpc.base.epoch_height + 1;
  assert!(matches!(
    rpc.block_hashes(future_epoch).await,
    Err(ForkReadError::Unsupported(_))
  ));
}

#[tokio::test]
async fn a_pivot_change_discards_the_whitelist_result() {
  let responses = Asserter::new();
  let rpc = rpc(&responses);
  let mut header = pivot(&rpc.base);
  responses.push_success(&Some(header.clone()));
  responses.push_success(&bool_result(1));
  header.hash = H256::zero();
  responses.push_success(&Some(header));
  let result = rpc
    .state_value(StateKey::SponsorWhitelist {
      contract: Address::from([0x80; 20]),
      user: Address::zero(),
    })
    .await;
  assert!(matches!(result, Err(ForkReadError::InvalidResponse(_))));
}
