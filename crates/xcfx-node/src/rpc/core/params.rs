//! Core wire input normalization; instance-dependent network checks run on the worker.

use cfx_addr::Network;
use cfx_rpc_cfx_types::{
  BlockHashOrEpochNumber, EpochNumber, RpcAddress, TransactionRequest as RpcTransactionRequest,
  access_list::to_primitive_access_list,
  address::{UnexpectedRpcAddressNetwork, check_rpc_address_network},
};
use cfx_types::Address;
use primitives::Action;
use serde::{
  Deserialize,
  de::{Error as _, value::Error},
};

use crate::runtime::{EpochSelector, StateSelector};
use xcfx_execution::transaction_request::{
  NativeTransactionType, RequestSpace, TransactionRequest,
};

pub(super) fn check_address(
  address: RpcAddress,
  expected: &Network,
) -> Result<Address, UnexpectedRpcAddressNetwork> {
  check_rpc_address_network(Some(address.network), expected)?;
  Ok(address.hex_address)
}

pub(super) fn state_selector(selector: Option<BlockHashOrEpochNumber>) -> StateSelector {
  match selector {
    Some(BlockHashOrEpochNumber::BlockHashWithOption {
      hash,
      require_pivot,
    }) => StateSelector::Hash {
      hash,
      require_pivot: require_pivot.unwrap_or(true),
    },
    Some(BlockHashOrEpochNumber::EpochNumber(epoch)) => StateSelector::Epoch(epoch_selector(epoch)),
    None => StateSelector::Epoch(EpochSelector::LatestState),
  }
}

pub(super) fn epoch_selector(epoch: EpochNumber) -> EpochSelector {
  match epoch {
    EpochNumber::Num(height) => EpochSelector::Number(height.as_u64()),
    EpochNumber::Earliest => EpochSelector::Earliest,
    EpochNumber::LatestMined => EpochSelector::LatestMined,
    EpochNumber::LatestState => EpochSelector::LatestState,
    EpochNumber::LatestConfirmed => EpochSelector::Confirmed,
    EpochNumber::LatestFinalized => EpochSelector::Finalized,
    EpochNumber::LatestCheckpoint => EpochSelector::Checkpoint,
  }
}

/// Normalized Core transaction request carrying its decoded CIP-37 network until
/// the executing node validates it against the active network ID.
#[derive(Deserialize)]
#[serde(try_from = "RpcTransactionRequest")]
pub(in crate::rpc) struct CoreTransactionRequest {
  request: TransactionRequest,
  network: Option<Network>,
}

impl CoreTransactionRequest {
  pub(in crate::rpc) fn into_request(
    self,
    expected: &Network,
  ) -> Result<TransactionRequest, UnexpectedRpcAddressNetwork> {
    check_rpc_address_network(self.network, expected)?;
    Ok(self.request)
  }
}

impl TryFrom<RpcTransactionRequest> for CoreTransactionRequest {
  type Error = Error;

  fn try_from(value: RpcTransactionRequest) -> Result<Self, Self::Error> {
    let mut network = None;

    for address in value.from.iter().chain(value.to.iter()) {
      if network.is_some_and(|network| network != address.network) {
        return Err(Error::custom(
          "Core transaction addresses use different networks",
        ));
      }
      network = Some(address.network);
    }

    let kind = value
      .transaction_type
      .map(|value| value.as_u64())
      .unwrap_or_else(|| {
        if value.max_fee_per_gas.is_some() || value.max_priority_fee_per_gas.is_some() {
          2
        } else if value.access_list.is_some() {
          1
        } else {
          0
        }
      });

    let transaction_type = match kind {
      0 => NativeTransactionType::Legacy,
      1 => NativeTransactionType::AccessList,
      2 => NativeTransactionType::DynamicFee,
      _ => return Err(Error::custom("unsupported Core transaction type")),
    };

    let request = TransactionRequest {
      from: value.from.map(|address| address.hex_address),
      nonce: value.nonce,
      gas: value.gas,
      action: value
        .to
        .map_or(Action::Create, |address| Action::Call(address.hex_address)),
      value: value.value.unwrap_or_default(),
      data: value.data.unwrap_or_default().into_vec(),
      // Core node signing and simulation derive these fields from the node and selected epoch.
      chain_id: None,
      gas_price: value.gas_price,
      max_fee_per_gas: value.max_fee_per_gas,
      max_priority_fee_per_gas: value.max_priority_fee_per_gas,
      access_list: value.access_list.map(to_primitive_access_list),
      space: RequestSpace::Native {
        transaction_type,
        storage_limit: value.storage_limit.map(|limit| limit.as_u64()),
        epoch_height: None,
      },
    };

    Ok(Self { request, network })
  }
}
