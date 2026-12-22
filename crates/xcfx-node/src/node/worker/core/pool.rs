use cfx_types::{Address, AddressSpaceUtil, H256, U256};

use crate::{
  runtime::{CorePoolStatus, PoolAccountInfo, PoolTransactionInfo},
  state::StateResult,
};
use xcfx_execution::runtime_transaction::RuntimeTransaction;

use super::NodeCall;

impl NodeCall<'_, '_> {
  pub fn core_pool_status(&self) -> StateResult<CorePoolStatus> {
    self.runtime().core_pool_status()
  }

  pub fn core_pool_transaction_at_nonce(
    &self,
    address: Address,
    nonce: U256,
  ) -> Option<RuntimeTransaction> {
    self
      .runtime()
      .pool_transaction_at_nonce(address.with_native_space(), nonce)
      .cloned()
  }

  pub fn core_pending_nonce_range(&self, address: Address) -> Option<(U256, U256)> {
    self
      .runtime()
      .pool_pending_nonce_range(address.with_native_space())
  }

  pub fn core_pool_account_info(&self, address: Address) -> StateResult<PoolAccountInfo> {
    self
      .runtime()
      .pool_account_info(address.with_native_space())
  }

  pub fn core_pool_transaction_info(&self, hash: H256) -> StateResult<Option<PoolTransactionInfo>> {
    self.runtime().pool_transaction_info(hash)
  }
}
