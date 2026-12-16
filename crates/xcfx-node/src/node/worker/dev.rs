//! Development controls executed within one worker operation.

use std::fmt;

use cfx_rpc_cfx_types::{RpcAddress, address::UnexpectedRpcAddressNetwork};
use cfx_types::{Address, AddressSpaceUtil, AddressWithSpace, H256, U256};
use thiserror::Error;

use crate::{
  state::StateResult,
  state_overlay::{
    StateControl, StateControlBatch, StateControlPreparationError, StateControlValidationError,
  },
};

use super::NodeCall;

/// A decoded account address whose Core network is checked by the executing node.
pub(crate) enum AccountAddress {
  Native(RpcAddress),
  Ethereum(Address),
}

impl From<RpcAddress> for AccountAddress {
  fn from(address: RpcAddress) -> Self {
    Self::Native(address)
  }
}

impl From<Address> for AccountAddress {
  fn from(address: Address) -> Self {
    Self::Ethereum(address)
  }
}

#[derive(Error)]
pub(crate) enum AccountControlError {
  #[error("{0}")]
  Network(UnexpectedRpcAddressNetwork),
  #[error(transparent)]
  Validation(#[from] StateControlValidationError),
  #[error("state control preparation failed")]
  Preparation(#[from] StateControlPreparationError),
}

impl fmt::Debug for AccountControlError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self, formatter)
  }
}

impl NodeCall<'_, '_> {
  fn account_address(
    &self,
    address: AccountAddress,
  ) -> Result<AddressWithSpace, UnexpectedRpcAddressNetwork> {
    match address {
      AccountAddress::Native(address) => Ok(self.native_address(address)?.with_native_space()),
      AccountAddress::Ethereum(address) => Ok(address.with_evm_space()),
    }
  }

  pub(crate) fn drop_transaction(self, hash: H256) -> StateResult<Option<H256>> {
    self.worker.node.runtime_mut().drop_transaction(hash)
  }

  pub(crate) fn drop_account_transactions(
    self,
    address: AccountAddress,
  ) -> Result<(), UnexpectedRpcAddressNetwork> {
    let address = self.account_address(address)?;
    self
      .worker
      .node
      .runtime_mut()
      .drop_account_transactions(address);
    Ok(())
  }

  pub(crate) fn drop_all_transactions(self) {
    self.worker.node.runtime_mut().drop_all_transactions();
  }

  pub(crate) fn set_author(
    self,
    address: AccountAddress,
  ) -> Result<(), UnexpectedRpcAddressNetwork> {
    let author = self.account_address(address)?.address;
    self.worker.node.runtime_mut().set_author(author);
    Ok(())
  }

  pub(crate) fn set_balance(
    self,
    address: AccountAddress,
    balance: U256,
  ) -> Result<(), AccountControlError> {
    let address = self
      .account_address(address)
      .map_err(AccountControlError::Network)?;
    let batch = StateControlBatch::new(vec![StateControl::SetBalance { address, balance }])?;
    Ok(self.apply_state_controls(&batch)?)
  }

  pub(crate) fn add_balance(
    self,
    address: AccountAddress,
    amount: U256,
  ) -> Result<(), AccountControlError> {
    let address = self
      .account_address(address)
      .map_err(AccountControlError::Network)?;
    let batch = StateControlBatch::new(vec![StateControl::Mint {
      to: address,
      amount,
    }])?;
    Ok(self.apply_state_controls(&batch)?)
  }

  pub(crate) fn set_nonce(
    self,
    address: AccountAddress,
    nonce: U256,
  ) -> Result<(), AccountControlError> {
    let address = self
      .account_address(address)
      .map_err(AccountControlError::Network)?;
    let batch = StateControlBatch::new(vec![StateControl::SetNonce { address, nonce }])?;
    Ok(self.apply_state_controls(&batch)?)
  }

  pub(crate) fn set_espace_code(
    self,
    address: Address,
    code: Vec<u8>,
  ) -> Result<(), StateControlPreparationError> {
    let batch = StateControlBatch::set_espace_code(address, code);
    self.apply_state_controls(&batch)
  }

  pub(crate) fn set_espace_storage(
    self,
    address: Address,
    slot: H256,
    value: U256,
  ) -> Result<(), StateControlPreparationError> {
    let batch = StateControlBatch::set_espace_storage(address, slot, value);
    self.apply_state_controls(&batch)
  }

  pub(crate) fn apply_state_controls(
    self,
    batch: &StateControlBatch,
  ) -> Result<(), StateControlPreparationError> {
    self
      .worker
      .node
      .runtime_mut()
      .apply_state_control_batch(batch)?;
    *self.auto_mine |= !batch.is_empty();
    Ok(())
  }

  pub(crate) fn impersonate_account(
    self,
    address: AccountAddress,
  ) -> Result<(), UnexpectedRpcAddressNetwork> {
    let address = self.account_address(address)?;
    self.worker.node.runtime_mut().impersonate_account(address);
    Ok(())
  }

  pub(crate) fn stop_impersonating_account(
    self,
    address: AccountAddress,
  ) -> Result<(), UnexpectedRpcAddressNetwork> {
    let address = self.account_address(address)?;
    self
      .worker
      .node
      .runtime_mut()
      .stop_impersonating_account(address);
    Ok(())
  }

  pub(crate) fn set_auto_impersonation(self, enabled: bool) {
    self
      .worker
      .node
      .runtime_mut()
      .set_auto_impersonation(enabled);
  }
}
