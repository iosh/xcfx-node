//! Encodes completed Core history queries without borrowing the Runtime.

use std::sync::Arc;

use cfx_addr::Network;
use cfx_parity_trace_types::LocalizedTrace;
use cfx_rpc_cfx_types::{
  RewardInfo,
  trace::{LocalizedBlockTrace, LocalizedTrace as RpcLocalizedTrace, LocalizedTransactionTrace},
};
use cfx_rpc_eth_types::trace::EpochTrace;
use cfx_types::{H256, U256};
use serde_json::{Value, json};

use xcfx_fork::service::ForkReadError;
use xcfx_node::{
  CoreEpochQueryError, StateError, StateSelectionError,
  query::{
    CoreBlock, CoreBlockQueryError, CoreBlockRewards, CoreBlockRewardsError, CoreBlockTrace,
    CoreDebugTransactions, CoreEpochReceipts, CoreEpochTrace, CoreReceipt, CoreTransaction,
    RuntimeTraceError,
  },
};

use crate::{
  error::{CheckedError, fork_error, processing_error, state_selection_error},
  operation::RpcResult,
  protocol::RpcError,
};

use super::{convert, error};

pub(super) fn encode_block_rewards(
  (result, network): (Result<CoreBlockRewards, CoreBlockRewardsError>, Network),
) -> RpcResult {
  let result = result.map_err(error::reward)?;
  let rewards: Vec<RewardInfo> = match result {
    CoreBlockRewards::Empty => Vec::new(),
    CoreBlockRewards::Local(view) => view
      .reward()
      .blocks()
      .iter()
      .map(|reward| RewardInfo {
        block_hash: reward.hash,
        author: convert::address(reward.author, network),
        total_reward: reward.total_reward,
        base_reward: reward.base_reward,
        tx_fee: reward.tx_fee,
      })
      .collect(),
    CoreBlockRewards::Fork(results) => results
      .iter()
      .cloned()
      .map(|mut result| {
        result.author = convert::address(result.author.hex_address, network);
        result
      })
      .collect(),
  };
  Ok(json!(rewards))
}

pub(super) fn encode_debug_epoch(
  (result, network): (Result<CoreDebugTransactions, CoreEpochQueryError>, Network),
) -> RpcResult {
  let transactions = result.map_err(error::epoch)?;
  Ok(json!(convert::debug_transactions(transactions, network)))
}

pub(super) fn encode_debug_block(
  (result, network): (
    Result<Option<CoreDebugTransactions>, ForkReadError>,
    Network,
  ),
) -> RpcResult {
  let transactions = result
    .map_err(fork_error)?
    .ok_or_else(RpcError::invalid_params)?;
  Ok(json!(convert::debug_transactions(transactions, network)))
}

pub(super) fn encode_block(
  (result, network): (Result<Option<CoreBlock>, CoreEpochQueryError>, Network),
  full: bool,
) -> RpcResult {
  result
    .map(|block| json!(block.map(|block| convert::block(block, network, full))))
    .map_err(error::epoch)
}

pub(super) fn encode_block_with_pivot(
  (result, network): (Result<CoreBlock, CoreBlockQueryError>, Network),
) -> RpcResult {
  result
    .map(|block| json!(convert::block(block, network, true)))
    .map_err(error::block)
}

pub(super) fn encode_transaction(
  (result, network): (Result<Option<CoreTransaction>, ForkReadError>, Network),
) -> RpcResult {
  result
    .map(|transaction| json!(transaction.map(|tx| convert::transaction(tx, network))))
    .map_err(fork_error)
}

pub(super) fn encode_receipt(
  (result, network): (Result<Option<CoreReceipt>, ForkReadError>, Network),
) -> RpcResult {
  result
    .map(|receipt| json!(receipt.map(|receipt| convert::receipt(receipt, network))))
    .map_err(fork_error)
}

pub(super) fn encode_epoch_receipts(
  (result, network): (
    Result<Option<CoreEpochReceipts>, StateSelectionError>,
    Network,
  ),
  include_espace: bool,
) -> RpcResult {
  result
    .map(|receipts| {
      json!(receipts.map(|receipts| convert::epoch_receipts(receipts, network, include_espace)))
    })
    .map_err(state_selection_error)
}

pub(super) fn encode_epoch_blocks(result: Result<Arc<[H256]>, CoreEpochQueryError>) -> RpcResult {
  result
    .map(|hashes| json!(hashes.as_ref()))
    .map_err(error::epoch)
}

pub(super) fn encode_pending_nonce(result: Result<U256, CheckedError<StateError>>) -> RpcResult {
  result.map(|nonce| json!(nonce)).map_err(error::state)
}

fn to_rpc_trace(trace: LocalizedTrace, network: Network) -> Result<RpcLocalizedTrace, RpcError> {
  RpcLocalizedTrace::from(trace, network).map_err(|message| processing_error(&message))
}

pub(super) fn encode_transaction_trace(
  (result, network): (
    Result<Option<Vec<LocalizedTrace>>, RuntimeTraceError>,
    Network,
  ),
) -> RpcResult {
  let Some(traces) = result.map_err(error::trace_error)? else {
    return Ok(Value::Null);
  };
  let mut encoded = Vec::with_capacity(traces.len());
  for trace in traces {
    encoded.push(json!(to_rpc_trace(trace, network)?));
  }
  Ok(Value::Array(encoded))
}

pub(super) fn encode_block_trace(
  (result, network): (Result<Option<CoreBlockTrace>, RuntimeTraceError>, Network),
) -> RpcResult {
  let Some(block) = result.map_err(error::trace_error)? else {
    return Ok(Value::Null);
  };
  let transaction_traces = block
    .transaction_traces
    .into_iter()
    .enumerate()
    .map(|(position, (hash, actions))| {
      LocalizedTransactionTrace::from(actions, hash, position, network)
    })
    .collect::<Result<_, _>>()
    .map_err(|message| processing_error(&message))?;
  Ok(json!(LocalizedBlockTrace {
    epoch_hash: block.epoch_hash,
    epoch_number: block.epoch_height.into(),
    block_hash: block.block_hash,
    transaction_traces,
  }))
}

pub(super) fn encode_epoch_trace(
  (result, network): (Result<Option<CoreEpochTrace>, RuntimeTraceError>, Network),
) -> RpcResult {
  let Some(epoch) = result.map_err(error::trace_error)? else {
    return Ok(Value::Null);
  };
  let core_traces = epoch
    .core_traces
    .into_iter()
    .map(|trace| to_rpc_trace(trace, network))
    .collect::<Result<_, _>>()?;
  Ok(json!(EpochTrace::new(core_traces, epoch.espace_traces)))
}
