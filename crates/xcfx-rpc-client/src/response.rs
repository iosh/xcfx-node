//! Response DTOs and deserialization shims for upstream RPC types that only implement `Serialize`.

use cfx_rpc_eth_types::{Bytes, Header, Log, Receipt, Transaction, WrapTransaction};
use cfx_types::{Bloom, H64, H160, H256, U64, U256};
use serde::{Deserialize, Serialize};

/// Subset of `pos_getBlockByHash` fields required by Conflux callers.
/// Upstream PoS RPC types only implement serialization.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PosBlock {
  /// PoS consensus view, independent of Core epoch height.
  pub height: U64,
  pub pivot_decision: Option<PosPivotDecision>,
}

/// Core pivot block decision recorded inside a PoS block.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PosPivotDecision {
  pub block_hash: H256,
  pub height: U64,
}

/// Unvalidated fee-history columns received from the eSpace endpoint.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EthereumFeeHistoryResponse {
  pub oldest_block: U64,
  pub base_fee_per_gas: Vec<U256>,
  pub gas_used_ratio: Vec<f64>,
  pub reward: Vec<Vec<U256>>,
}

/// Unvalidated fee-history columns received from the Core Space endpoint.
/// Core uses epoch positions and has no upstream deserializer for this response.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreFeeHistoryResponse {
  pub oldest_epoch: U64,
  pub base_fee_per_gas: Vec<U256>,
  pub gas_used_ratio: Vec<f64>,
  pub reward: Vec<Vec<U256>>,
}

/// eSpace block envelope supporting both transaction hashes and full transactions.
/// Upstream `BlockTransactions` is not exported, so the envelope is defined locally.
#[derive(Debug, Deserialize, Serialize)]
pub struct EthereumBlock {
  #[serde(flatten, deserialize_with = "HeaderFields::deserialize")]
  pub header: Header,
  transactions: BlockTransactions,
  uncles: Vec<H256>,
}

impl EthereumBlock {
  pub fn from_hashes(header: Header, hashes: Vec<H256>) -> Self {
    Self {
      header,
      transactions: BlockTransactions::Hashes(hashes),
      uncles: Vec::new(),
    }
  }

  pub fn from_transactions(header: Header, transactions: Vec<Transaction>) -> Self {
    Self {
      header,
      transactions: BlockTransactions::Full(transactions),
      uncles: Vec::new(),
    }
  }

  pub fn transaction_count(&self) -> usize {
    match &self.transactions {
      BlockTransactions::Hashes(transactions) => transactions.len(),
      BlockTransactions::Full(transactions) => transactions.len(),
    }
  }

  pub fn transaction_hashes(&self) -> impl Iterator<Item = H256> + '_ {
    let (hashes, transactions): (&[H256], &[Transaction]) = match &self.transactions {
      BlockTransactions::Hashes(hashes) => (hashes, &[]),
      BlockTransactions::Full(transactions) => (&[], transactions),
    };
    hashes
      .iter()
      .copied()
      .chain(transactions.iter().map(|transaction| transaction.hash))
  }

  pub fn full_transactions(&self) -> Option<&[Transaction]> {
    match &self.transactions {
      BlockTransactions::Full(transactions) => Some(transactions),
      // An empty untagged JSON array also decodes as the hashes variant.
      BlockTransactions::Hashes(hashes) if hashes.is_empty() => Some(&[]),
      BlockTransactions::Hashes(_) => None,
    }
  }

  pub fn into_hashes(mut self) -> Self {
    self.transactions = match self.transactions {
      BlockTransactions::Full(transactions) => BlockTransactions::Hashes(
        transactions
          .into_iter()
          .map(|transaction| transaction.hash)
          .collect(),
      ),
      hashes @ BlockTransactions::Hashes(_) => hashes,
    };
    self
  }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(untagged)]
enum BlockTransactions {
  Hashes(Vec<H256>),
  Full(Vec<Transaction>),
}

#[derive(Debug, Deserialize)]
#[serde(transparent)]
pub(crate) struct EthereumReceiptResponse(
  #[serde(deserialize_with = "ReceiptFields::deserialize")] pub(crate) Receipt,
);

#[derive(Debug, Deserialize)]
#[serde(transparent)]
pub(crate) struct CoreDebugTransactionResponse(
  #[serde(deserialize_with = "WrapTransactionFields::deserialize")] pub(crate) WrapTransaction,
);

#[derive(Deserialize)]
#[serde(remote = "WrapTransaction", rename_all = "camelCase")]
enum WrapTransactionFields {
  NativeTransaction(cfx_rpc_cfx_types::Transaction),
  EthTransaction(Transaction),
}

// Upstream Header and Receipt serialize but do not implement Deserialize.
#[derive(Deserialize)]
#[serde(remote = "Header", rename_all = "camelCase")]
struct HeaderFields {
  hash: H256,
  parent_hash: H256,
  #[serde(rename = "sha3Uncles")]
  uncles_hash: H256,
  author: H160,
  miner: H160,
  state_root: H256,
  transactions_root: H256,
  receipts_root: H256,
  number: U64,
  gas_used: U256,
  gas_limit: U256,
  espace_gas_limit: U256,
  extra_data: Bytes,
  logs_bloom: Bloom,
  timestamp: U256,
  difficulty: U256,
  total_difficulty: U256,
  base_fee_per_gas: Option<U256>,
  size: U256,
  nonce: H64,
  mix_hash: H256,
}

#[derive(Deserialize)]
#[serde(remote = "Receipt", rename_all = "camelCase")]
struct ReceiptFields {
  #[serde(rename = "type")]
  transaction_type: Option<U64>,
  transaction_hash: H256,
  transaction_index: U256,
  block_hash: H256,
  from: H160,
  to: Option<H160>,
  block_number: U64,
  cumulative_gas_used: U256,
  gas_used: U256,
  gas_fee: U256,
  contract_address: Option<H160>,
  logs: Vec<Log>,
  logs_bloom: Bloom,
  #[serde(rename = "status")]
  status_code: U64,
  effective_gas_price: U256,
  tx_exec_error_msg: Option<String>,
  burnt_gas_fee: Option<U256>,
}
