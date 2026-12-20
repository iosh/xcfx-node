//! Development controls executed within one worker operation.

use std::fmt;

use cfx_types::{Address, AddressWithSpace, H256, U256};
use thiserror::Error;

use crate::{
  state::StateResult,
  state_overlay::{
    StateControl, StateControlBatch, StateControlPreparationError, StateControlValidationError,
  },
};

use super::NodeCall;

#[derive(Error)]
pub enum StateControlError {
  #[error(transparent)]
  Validation(#[from] StateControlValidationError),
  #[error("state control preparation failed")]
  Preparation(#[from] StateControlPreparationError),
}

impl fmt::Debug for StateControlError {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    fmt::Display::fmt(self, formatter)
  }
}

impl NodeCall<'_, '_> {
  pub fn drop_transaction(&mut self, hash: H256) -> StateResult<Option<H256>> {
    self.worker.node.runtime_mut().drop_transaction(hash)
  }

  pub fn drop_account_transactions(&mut self, address: AddressWithSpace) {
    self
      .worker
      .node
      .runtime_mut()
      .drop_account_transactions(address);
  }

  pub fn drop_all_transactions(&mut self) {
    self.worker.node.runtime_mut().drop_all_transactions();
  }

  pub fn set_author(&mut self, author: Address) {
    self.worker.node.runtime_mut().set_author(author);
  }

  pub fn set_balance(
    &mut self,
    address: AddressWithSpace,
    balance: U256,
  ) -> Result<(), StateControlError> {
    let batch = StateControlBatch::new(vec![StateControl::SetBalance { address, balance }])?;
    Ok(self.apply_state_controls(&batch)?)
  }

  pub fn add_balance(
    &mut self,
    address: AddressWithSpace,
    amount: U256,
  ) -> Result<(), StateControlError> {
    let batch = StateControlBatch::new(vec![StateControl::Mint {
      to: address,
      amount,
    }])?;
    Ok(self.apply_state_controls(&batch)?)
  }

  pub fn set_nonce(
    &mut self,
    address: AddressWithSpace,
    nonce: U256,
  ) -> Result<(), StateControlError> {
    let batch = StateControlBatch::new(vec![StateControl::SetNonce { address, nonce }])?;
    Ok(self.apply_state_controls(&batch)?)
  }

  pub fn set_espace_code(
    &mut self,
    address: Address,
    code: Vec<u8>,
  ) -> Result<(), StateControlPreparationError> {
    let batch = StateControlBatch::set_espace_code(address, code);
    self.apply_state_controls(&batch)
  }

  pub fn set_espace_storage(
    &mut self,
    address: Address,
    slot: H256,
    value: U256,
  ) -> Result<(), StateControlPreparationError> {
    let batch = StateControlBatch::set_espace_storage(address, slot, value);
    self.apply_state_controls(&batch)
  }

  pub(crate) fn apply_state_controls(
    &mut self,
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

  pub fn impersonate_account(&mut self, address: AddressWithSpace) {
    self.worker.node.runtime_mut().impersonate_account(address);
  }

  pub fn stop_impersonating_account(&mut self, address: AddressWithSpace) {
    self
      .worker
      .node
      .runtime_mut()
      .stop_impersonating_account(address);
  }

  pub fn set_auto_impersonation(&mut self, enabled: bool) {
    self
      .worker
      .node
      .runtime_mut()
      .set_auto_impersonation(enabled);
  }
}
