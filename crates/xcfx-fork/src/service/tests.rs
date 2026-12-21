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
use cfx_statedb::global_params::TOTAL_GLOBAL_PARAMS;
use cfx_types::{Address, AddressSpaceUtil, BigEndianHash, H256, Space, U256};
use hex_literal::hex;
use keccak_hash::keccak;
use primitives::StorageKey;
use serde_json::{Value, json};
use tokio::runtime::Handle;
use tower_service::Service;
use xcfx_rpc_client::{ConfluxRpcClient, CoreRpcClient, EspaceRpcClient};
use xcfx_state::{
  account::Account,
  database::{CodeEntry, StorageEntry},
};

use crate::{
  base::ForkBase,
  state::{ForkStateVersion, StateKey, StateValue},
  test_support::{base, unfinalized_base},
};

use super::{
  ForkCacheConfig, ForkCacheData, ForkReadError, ForkReadTask,
  cache::{ForkCache, SharedForkCache},
  rpc::{ForkRpc, MAX_SUBTASK_CONCURRENCY, RemoteReader, history::HistoryQuery},
};

pub(super) fn pivot(base: &ForkBase) -> Block {
  pivot_at(
    base,
    base.anchor.epoch_height,
    base.anchor.pivot_hash,
    base.anchor.pivot_block_number,
  )
}

fn pivot_at(base: &ForkBase, epoch: u64, hash: H256, block_number: u64) -> Block {
  Block {
    hash,
    parent_hash: H256::zero(),
    height: epoch.into(),
    miner: RpcAddress::try_from_h160(Address::zero(), Network::Id(base.anchor.network.network_id))
      .unwrap(),
    deferred_state_root: H256::zero(),
    deferred_receipts_root: H256::zero(),
    deferred_logs_bloom_hash: H256::zero(),
    blame: 0.into(),
    transactions_root: H256::zero(),
    epoch_number: Some(epoch.into()),
    block_number: Some(block_number.into()),
    gas_limit: base.anchor.header_gas_limit,
    gas_used: Some(U256::zero()),
    base_fee_per_gas: None,
    timestamp: base.anchor.timestamp.into(),
    difficulty: U256::one(),
    pow_quality: None,
    referee_hashes: vec![],
    adaptive: false,
    nonce: U256::zero(),
    transactions: BlockTransactions::Hashes(vec![]),
    size: None,
    custom: vec![],
    pos_reference: Some(base.anchor.pos_reference),
  }
}

pub(super) fn rpc(asserter: &Asserter) -> ForkRpc {
  rpc_with_base(base(), asserter, &Asserter::new())
}

fn rpc_with_base(base: ForkBase, core: &Asserter, espace: &Asserter) -> ForkRpc {
  ForkRpc::from_parts(
    Arc::new(base),
    ConfluxRpcClient::new(
      CoreRpcClient::new(RpcClient::mocked(core.clone())),
      EspaceRpcClient::new(RpcClient::mocked(espace.clone())),
    ),
  )
}

fn reader(source: ForkRpc) -> RemoteReader {
  reader_with_cache(
    source,
    Arc::new(Mutex::new(ForkCache::new(ForkCacheConfig::default()))),
  )
}

fn reader_with_cache(source: ForkRpc, cache: SharedForkCache) -> RemoteReader {
  RemoteReader::new(
    source,
    cache,
    Arc::new(tokio::sync::Semaphore::new(MAX_SUBTASK_CONCURRENCY)),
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
  let remote = reader(rpc(&responses));
  let contract = Address::from([0x80; 20]);
  // Finalized base skips surrounding pivot revalidation.
  responses.push_success(&bool_result(1));
  let personal = remote
    .state_value(StateKey::SponsorWhitelist {
      contract,
      user: Address::from([0x10; 20]),
    })
    .await
    .unwrap()
    .value;
  assert!(matches!(personal, Some(StateValue::HiddenWhitelistEntry)));
  assert!(responses.read_q().is_empty());
}

#[tokio::test]
async fn unfinalized_personal_whitelist_validates_around_calls_and_encodes_pivot() {
  for present in [false, true] {
    let responses = Asserter::new();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let transport = RecordingTransport {
      inner: MockTransport::new(responses.clone()),
      requests: Arc::clone(&requests),
    };
    let remote = reader(ForkRpc::from_parts(
      Arc::new(unfinalized_base()),
      ConfluxRpcClient::new(
        CoreRpcClient::new(RpcClient::new(transport, true)),
        EspaceRpcClient::new(RpcClient::mocked(Asserter::new())),
      ),
    ));
    let header = pivot(&remote.base);
    responses.push_success(&Some(header.clone()));
    responses.push_success(&bool_result(0));
    responses.push_success(&bool_result(u8::from(present)));
    responses.push_success(&Some(header));

    let value = remote
      .state_value(StateKey::SponsorWhitelist {
        contract: Address::from([0x80; 20]),
        user: Address::from([0x10; 20]),
      })
      .await
      .unwrap()
      .value;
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
      Network::Id(remote.base.anchor.network.network_id),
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
        json!({"blockHash": remote.base.anchor.pivot_hash, "requirePivot": true})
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
  let remote = reader(rpc(&responses));
  let key = StateKey::SponsorWhitelist {
    contract: Address::from([0x80; 20]),
    user: Address::zero(),
  };
  responses.push_failure_msg("unavailable state");
  assert!(matches!(
    remote.state_value(key).await,
    Err(ForkReadError::Rpc(_))
  ));

  responses.push_success(&bool_result(2));
  assert!(matches!(
    remote.state_value(key).await,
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
async fn espace_state_reads_encode_canonical_block_id_and_backfill_code() {
  let responses = Asserter::new();
  let requests = Arc::new(Mutex::new(Vec::new()));
  let transport = RecordingTransport {
    inner: MockTransport::new(responses.clone()),
    requests: Arc::clone(&requests),
  };
  let fork_rpc = ForkRpc::from_parts(
    Arc::new(base()),
    ConfluxRpcClient::new(
      CoreRpcClient::new(RpcClient::mocked(Asserter::new())),
      EspaceRpcClient::new(RpcClient::new(transport, true)),
    ),
  );
  let address = Address::from([0x22; 20]).with_evm_space();
  let code = vec![0x60, 0x00];
  let code_hash = keccak(&code);
  let slot = H256::from_low_u64_be(5);

  responses.push_success(&U256::from(100));
  responses.push_success(&U256::from(7));
  responses.push_success(&cfx_rpc_eth_types::Bytes(code.clone()));
  responses.push_success(&H256::from_low_u64_be(42));

  let (client, mut task) = ForkReadTask::spawn(
    fork_rpc,
    &Handle::current(),
    ForkCacheConfig::default(),
    None,
  );

  let expected_code = code.clone();
  tokio::task::spawn_blocking(move || {
    let account = client
      .state_value(StorageKey::new_account_key(&address.address).with_evm_space())
      .unwrap()
      .unwrap();
    let acc = account.account();
    assert_eq!(acc.balance, U256::from(100));
    assert_eq!(acc.nonce, U256::from(7));
    assert_eq!(acc.code_hash, code_hash);

    // Subsequent code and balance reads hit the in-memory fast path without extra RPCs.
    let cached_code = client
      .state_value(StorageKey::new_code_key(&address.address, &code_hash).with_evm_space())
      .unwrap()
      .unwrap();
    assert_eq!(
      cached_code.code().code().as_slice(),
      expected_code.as_slice()
    );
    assert_eq!(client.balance(&address).unwrap(), U256::from(100));

    let storage = client
      .state_value(StorageKey::new_storage_key(&address.address, slot.as_bytes()).with_evm_space())
      .unwrap()
      .unwrap();
    assert_eq!(storage.storage().value(), U256::from(42));
  })
  .await
  .unwrap();

  let expected_block = json!({
    "blockHash": base().anchor.pivot_hash,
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

  task.shutdown().await.unwrap();
}

#[tokio::test]
async fn unfinalized_pivot_change_discards_both_core_and_espace_reads() {
  // Core read on unfinalized anchor
  let core_responses = Asserter::new();
  let core_remote = reader(rpc_with_base(
    unfinalized_base(),
    &core_responses,
    &Asserter::new(),
  ));
  let mut header = pivot(&core_remote.base);
  core_responses.push_success(&Some(header.clone()));
  core_responses.push_success(&bool_result(1));
  header.hash = H256::zero();
  core_responses.push_success(&Some(header));
  let result = core_remote
    .state_value(StateKey::SponsorWhitelist {
      contract: Address::from([0x80; 20]),
      user: Address::zero(),
    })
    .await;
  assert!(matches!(result, Err(ForkReadError::InvalidResponse(_))));

  // eSpace read on unfinalized anchor follows the exact same base validation policy.
  let core_responses = Asserter::new();
  let espace_responses = Asserter::new();
  let espace_remote = reader(rpc_with_base(
    unfinalized_base(),
    &core_responses,
    &espace_responses,
  ));
  let mut header = pivot(&espace_remote.base);
  core_responses.push_success(&Some(header.clone()));
  espace_responses.push_success(&U256::from(123));
  header.hash = H256::zero();
  core_responses.push_success(&Some(header));
  let result = espace_remote
    .balance(Address::from([0x22; 20]).with_evm_space())
    .await;
  assert!(matches!(result, Err(ForkReadError::InvalidResponse(_))));
}

#[tokio::test]
async fn historical_pivot_cache_only_caches_finalized_anchors() {
  let hist_hash = H256::from_low_u64_be(0x555);

  // Finalized anchor: anchor epoch avoids RPC; historical epochs populate the shared cache.
  let responses = Asserter::new();
  let finalized = reader(rpc(&responses));
  let anchor_pivot = finalized
    .fetch_historical_pivot(finalized.base.anchor.epoch_height)
    .await
    .unwrap();
  assert_eq!(anchor_pivot.hash, finalized.base.anchor.pivot_hash);
  responses.push_success(&Some(pivot_at(&finalized.base, 5, hist_hash, 9)));
  let first = finalized.fetch_historical_pivot(5).await.unwrap();
  assert_eq!(finalized.fetch_historical_pivot(5).await.unwrap(), first);
  assert!(responses.read_q().is_empty());

  // Unfinalized anchor: must never write historical pivots into shared cache mid-flight.
  let responses = Asserter::new();
  let unfinalized_cache = Arc::new(Mutex::new(ForkCache::new(ForkCacheConfig::default())));
  let unfinalized = reader_with_cache(
    rpc_with_base(unfinalized_base(), &responses, &Asserter::new()),
    Arc::clone(&unfinalized_cache),
  );
  responses.push_success(&Some(pivot_at(&unfinalized.base, 5, hist_hash, 9)));
  responses.push_success(&Some(pivot_at(&unfinalized.base, 5, hist_hash, 9)));
  assert_eq!(
    unfinalized.fetch_historical_pivot(5).await.unwrap().hash,
    hist_hash
  );
  assert!(
    unfinalized_cache
      .lock()
      .unwrap()
      .historical_pivot(5)
      .is_none()
  );
  assert_eq!(
    unfinalized.fetch_historical_pivot(5).await.unwrap().hash,
    hist_hash
  );
  assert!(responses.read_q().is_empty());
}

#[tokio::test]
async fn offline_seed_serves_native_nonce_code_storage_and_balance() {
  let addr = Address::from([0x80; 20]);
  let addr_space = addr.with_native_space();
  let code = vec![0x60, 0x01, 0x60, 0x00, 0xf3];
  let code_hash = keccak(&code);
  let slot = H256::from_low_u64_be(9);

  let mut account = Account::new_empty(&addr_space);
  account.balance = U256::from(500);
  account.nonce = U256::from(11);
  account.code_hash = code_hash;

  let mut seeded = ForkCacheData::default();
  seeded.state_values.insert(
    StateKey::Account(addr_space),
    Some(StateValue::Account(Arc::new(account))),
  );
  seeded.state_values.insert(
    StateKey::Code {
      address: addr_space,
      hash: code_hash,
    },
    Some(StateValue::Code(CodeEntry::with_unknown_owner(Arc::new(
      code.clone(),
    )))),
  );
  seeded.state_values.insert(
    StateKey::Storage {
      address: addr_space,
      slot,
    },
    Some(StateValue::Storage(StorageEntry::with_unknown_owner(
      U256::from(0xbeef),
    ))),
  );

  let (client, mut task) = ForkReadTask::spawn_offline(
    Arc::new(base()),
    &Handle::current(),
    ForkCacheConfig::default(),
    seeded,
  );
  let version = ForkStateVersion::new(client, [U256::zero(); TOTAL_GLOBAL_PARAMS]);

  tokio::task::spawn_blocking(move || {
    assert_eq!(version.balance(&addr_space).unwrap(), U256::from(500));
    assert_eq!(version.native_nonce(addr).unwrap(), U256::from(11));
    assert_eq!(
      version.native_code(addr).unwrap().as_slice(),
      code.as_slice()
    );
    assert_eq!(
      version.native_storage_slot(addr, slot).unwrap(),
      Some(H256::from_uint(&U256::from(0xbeef)))
    );
  })
  .await
  .unwrap();
  task.shutdown().await.unwrap();
}

#[tokio::test]
async fn debug_block_distinguishes_skipped_blocks_from_orphans() {
  let responses = Asserter::new();
  let remote = reader(rpc(&responses));
  let block_hash = H256::from_low_u64_be(0xdead);
  let block = pivot_at(
    &remote.base,
    remote.base.anchor.epoch_height,
    block_hash,
    11,
  );

  // Case 1: Block is absent from ordered block hashes, but present in skipped blocks -> empty list.
  responses.push_success(&Some(block.clone()));
  responses.push_success(&vec![remote.base.anchor.pivot_hash]);
  responses.push_success(&vec![block_hash]);
  let skipped = remote
    .history(HistoryQuery::CoreDebugBlock { hash: block_hash })
    .await
    .unwrap();
  assert!(matches!(
    skipped,
    super::rpc::history::HistoryResult::CoreDebugTransactions(Some(txs)) if txs.is_empty()
  ));

  // Case 2: Block is absent from both ordered and skipped blocks (orphan/reorg) -> None.
  responses.push_success(&Some(block));
  responses.push_success(&vec![remote.base.anchor.pivot_hash]);
  responses.push_success(&Vec::<H256>::new());
  let orphan = remote
    .history(HistoryQuery::CoreDebugBlock { hash: block_hash })
    .await
    .unwrap();
  assert!(matches!(
    orphan,
    super::rpc::history::HistoryResult::CoreDebugTransactions(None)
  ));
  assert!(responses.read_q().is_empty());
}

#[tokio::test]
async fn native_code_with_cached_account_verifies_hash_and_backfills_cache() {
  let addr = Address::from([0x81; 20]);
  let addr_space = addr.with_native_space();
  let expected_code = vec![0x60, 0x05, 0x60, 0x00, 0xf3];

  let mut account = Account::new_empty(&addr_space);
  account.code_hash = keccak(&expected_code);
  let mut seeded = ForkCacheData::default();
  seeded.state_values.insert(
    StateKey::Account(addr_space),
    Some(StateValue::Account(Arc::new(account))),
  );

  // Mismatched remote bytecode is rejected; matching bytecode is verified and cached for 0-RPC reuse.
  let responses = Asserter::new();
  responses.push_success(&Bytes::new(vec![0xfe]));
  responses.push_success(&Bytes::new(expected_code.clone()));
  let (client, mut task) = ForkReadTask::spawn_with_cache(
    rpc(&responses),
    &Handle::current(),
    ForkCacheConfig::default(),
    seeded,
    None,
  );
  let version = ForkStateVersion::new(client, [U256::zero(); TOTAL_GLOBAL_PARAMS]);
  tokio::task::spawn_blocking(move || {
    assert!(matches!(
      version.native_code(addr),
      Err(ForkReadError::InvalidResponse(_))
    ));
    assert_eq!(
      version.native_code(addr).unwrap().as_slice(),
      expected_code.as_slice()
    );
    assert_eq!(
      version.native_code(addr).unwrap().as_slice(),
      expected_code.as_slice()
    );
  })
  .await
  .unwrap();
  assert!(responses.read_q().is_empty());
  task.shutdown().await.unwrap();
}
