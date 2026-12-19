//! Normalized transaction input, before an operation selects defaults or fees.

mod build;

pub use build::{TransactionFees, TransactionFields, TransactionTemplate, TransactionType};

use cfx_types::{Address, AddressSpaceUtil, AddressWithSpace, Space, U256};
use primitives::{AccessList, Action, AuthorizationList};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeTransactionType {
  Legacy,
  AccessList,
  DynamicFee,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EthereumTransactionType {
  Legacy,
  AccessList,
  DynamicFee,
  Authorization,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RequestSpace {
  Native {
    transaction_type: NativeTransactionType,
    storage_limit: Option<u64>,
    epoch_height: Option<u64>,
  },
  Ethereum {
    authorization_list: Option<AuthorizationList>,
  },
}

/// Field presence is part of the input: an omitted fee, gas limit or list is
/// different from an explicit zero or empty list. Preparation borrows this value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransactionRequest {
  pub from: Option<Address>,
  pub nonce: Option<U256>,
  pub gas: Option<U256>,
  pub action: Action,
  pub value: U256,
  pub data: Vec<u8>,
  pub chain_id: Option<u32>,
  pub gas_price: Option<U256>,
  pub max_fee_per_gas: Option<U256>,
  pub max_priority_fee_per_gas: Option<U256>,
  pub access_list: Option<AccessList>,
  pub space: RequestSpace,
}

impl TransactionRequest {
  pub fn space(&self) -> Space {
    match self.space {
      RequestSpace::Native { .. } => Space::Native,
      RequestSpace::Ethereum { .. } => Space::Ethereum,
    }
  }

  pub fn from(&self) -> Option<AddressWithSpace> {
    self.from.map(|address| address.with_space(self.space()))
  }

  pub fn has_dynamic_fees(&self) -> bool {
    self.max_fee_per_gas.is_some() || self.max_priority_fee_per_gas.is_some()
  }

  pub fn authorization_list(&self) -> Option<&AuthorizationList> {
    match &self.space {
      RequestSpace::Ethereum { authorization_list } => authorization_list.as_ref(),
      RequestSpace::Native { .. } => None,
    }
  }

  pub fn storage_limit(&self) -> Option<u64> {
    match self.space {
      RequestSpace::Native { storage_limit, .. } => storage_limit,
      RequestSpace::Ethereum { .. } => None,
    }
  }
}
