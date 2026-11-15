//! Development controls registered only on the eSpace endpoint.

use cfx_rpc_eth_types::Bytes;
use cfx_types::{Address, BigEndianHash, H256, U256};
use serde::Deserialize;
use serde_json::Value;

use crate::rpc::operation::Operation;

use super::error;

#[derive(Deserialize)]
pub(in crate::rpc) enum EspaceDevRequest {
  #[serde(
    rename = "xcfx_setCode",
    alias = "anvil_setCode",
    alias = "hardhat_setCode"
  )]
  SetCode(Address, Bytes),
  #[serde(
    rename = "xcfx_setStorageAt",
    alias = "anvil_setStorageAt",
    alias = "hardhat_setStorageAt"
  )]
  SetStorageAt(Address, U256, H256),
}

impl EspaceDevRequest {
  pub(in crate::rpc) fn into_operation(self) -> Operation {
    match self {
      Self::SetCode(address, code) => Operation::on_node(
        move |node| node.set_espace_code(address, code.0),
        |result| {
          result
            .map(|()| Value::Null)
            .map_err(error::state_control_preparation)
        },
      ),
      Self::SetStorageAt(address, slot, value) => {
        let slot = H256::from_uint(&slot);
        let value = value.into_uint();
        Operation::on_node(
          move |node| node.set_espace_storage(address, slot, value),
          |result| {
            result
              .map(|()| Value::Bool(true))
              .map_err(error::state_control_preparation)
          },
        )
      }
    }
  }
}
