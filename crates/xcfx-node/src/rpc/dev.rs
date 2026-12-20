mod convert;
mod error;
mod espace;
mod params;

use std::time::Duration;

use cfx_types::{H256, Space, U256};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
  config::MiningMode,
  node::{MineRequest, MineTiming},
};

use super::{error::state_error, operation::Operation, protocol, protocol::RpcError};
use error::CheckedError;
pub(super) use espace::EspaceDevRequest;
use params::{
  AccountAddress, BlockTransaction, CreateBlockParams, EvmMineInput, NumericU64, NumericU256,
  ResetOptions, TransactionInput,
};

#[derive(Deserialize)]
#[serde(bound(deserialize = "A: Deserialize<'de>, T: serde::de::DeserializeOwned"))]
pub(super) enum DevRequest<A, T> {
  #[serde(rename = "xcfx_mine", alias = "anvil_mine", alias = "hardhat_mine")]
  Mine(
    /// Number of blocks; defaults to one.
    #[serde(default)]
    Option<NumericU64>,
    /// Time offset added before each block in this request.
    #[serde(default)]
    Option<NumericU64>,
  ),
  #[serde(
    rename = "evm_mine",
    deserialize_with = "protocol::deserialize_optional"
  )]
  EvmMine(Option<EvmMineInput>),
  #[serde(
    rename = "xcfx_setAutomine",
    alias = "anvil_setAutomine",
    alias = "evm_setAutomine",
    deserialize_with = "protocol::deserialize_single"
  )]
  SetAutomine(bool),
  #[serde(
    rename = "xcfx_getAutomine",
    alias = "anvil_getAutomine",
    alias = "hardhat_getAutomine"
  )]
  GetAutomine,
  #[serde(
    rename = "xcfx_setIntervalMining",
    alias = "anvil_setIntervalMining",
    alias = "evm_setIntervalMining",
    deserialize_with = "protocol::deserialize_single"
  )]
  SetIntervalMining(NumericU64),
  #[serde(rename = "xcfx_getIntervalMining", alias = "anvil_getIntervalMining")]
  GetIntervalMining,
  #[serde(
    rename = "xcfx_snapshot",
    alias = "anvil_snapshot",
    alias = "evm_snapshot"
  )]
  Snapshot,
  #[serde(
    rename = "xcfx_revert",
    alias = "anvil_revert",
    alias = "evm_revert",
    deserialize_with = "protocol::deserialize_single"
  )]
  Revert(U256),
  #[serde(
    rename = "xcfx_reset",
    alias = "anvil_reset",
    alias = "hardhat_reset",
    deserialize_with = "protocol::deserialize_optional"
  )]
  Reset(Option<ResetOptions>),
  #[serde(
    rename = "xcfx_increaseTime",
    alias = "anvil_increaseTime",
    alias = "evm_increaseTime",
    deserialize_with = "protocol::deserialize_single"
  )]
  IncreaseTime(NumericU64),
  #[serde(
    rename = "xcfx_setNextBlockTimestamp",
    alias = "anvil_setNextBlockTimestamp",
    alias = "evm_setNextBlockTimestamp",
    deserialize_with = "protocol::deserialize_single"
  )]
  SetNextBlockTimestamp(NumericU64),
  #[serde(
    rename = "xcfx_setBlockTimestampInterval",
    alias = "anvil_setBlockTimestampInterval",
    deserialize_with = "protocol::deserialize_single"
  )]
  SetBlockTimestampInterval(NumericU64),
  #[serde(
    rename = "xcfx_removeBlockTimestampInterval",
    alias = "anvil_removeBlockTimestampInterval"
  )]
  RemoveBlockTimestampInterval,
  #[serde(
    rename = "xcfx_setBalance",
    alias = "anvil_setBalance",
    alias = "hardhat_setBalance"
  )]
  SetBalance(A, NumericU256),
  #[serde(
    rename = "xcfx_addBalance",
    alias = "anvil_addBalance",
    alias = "hardhat_addBalance"
  )]
  AddBalance(A, NumericU256),
  #[serde(
    rename = "xcfx_setNonce",
    alias = "anvil_setNonce",
    alias = "hardhat_setNonce",
    alias = "evm_setAccountNonce"
  )]
  SetNonce(A, NumericU256),
  #[serde(
    rename = "xcfx_impersonateAccount",
    alias = "anvil_impersonateAccount",
    alias = "hardhat_impersonateAccount",
    deserialize_with = "protocol::deserialize_single"
  )]
  ImpersonateAccount(A),
  #[serde(
    rename = "xcfx_stopImpersonatingAccount",
    alias = "anvil_stopImpersonatingAccount",
    alias = "hardhat_stopImpersonatingAccount",
    deserialize_with = "protocol::deserialize_single"
  )]
  StopImpersonatingAccount(A),
  #[serde(
    rename = "xcfx_autoImpersonateAccount",
    alias = "anvil_autoImpersonateAccount",
    alias = "hardhat_autoImpersonateAccount",
    deserialize_with = "protocol::deserialize_single"
  )]
  AutoImpersonateAccount(bool),
  #[serde(rename = "xcfx_nodeInfo")]
  NodeInfo,
  #[serde(
    rename = "xcfx_metadata",
    alias = "anvil_metadata",
    alias = "hardhat_metadata"
  )]
  Metadata,
  #[serde(
    rename = "xcfx_dropTransaction",
    alias = "anvil_dropTransaction",
    alias = "hardhat_dropTransaction",
    deserialize_with = "protocol::deserialize_single"
  )]
  DropTransaction(H256),
  #[serde(
    rename = "xcfx_dropAllTransactions",
    alias = "anvil_dropAllTransactions",
    alias = "hardhat_dropAllTransactions"
  )]
  DropAllTransactions,
  #[serde(
    rename = "xcfx_removePoolTransactions",
    alias = "anvil_removePoolTransactions",
    deserialize_with = "protocol::deserialize_single"
  )]
  RemovePoolTransactions(A),
  #[serde(
    rename = "xcfx_setCoinbase",
    alias = "anvil_setCoinbase",
    alias = "hardhat_setCoinbase",
    deserialize_with = "protocol::deserialize_single"
  )]
  SetCoinbase(A),
  #[serde(
    rename = "xcfx_rollback",
    alias = "anvil_rollback",
    deserialize_with = "protocol::deserialize_optional"
  )]
  Rollback(Option<NumericU64>),
  #[serde(rename = "xcfx_reorg", alias = "anvil_reorg")]
  Reorg(NumericU64, Vec<(BlockTransaction<T>, NumericU64)>),
  #[serde(
    rename = "xcfx_createBlock",
    deserialize_with = "protocol::deserialize_single"
  )]
  CreateBlock(CreateBlockParams<T>),
  #[serde(
    rename = "xcfx_setPivot",
    deserialize_with = "protocol::deserialize_single"
  )]
  SetPivot(H256),
  #[serde(
    rename = "xcfx_mineWithReferees",
    deserialize_with = "protocol::deserialize_single"
  )]
  MineWithReferees(Vec<H256>),
}

impl<A: Into<AccountAddress>, T: Into<TransactionInput>> DevRequest<A, T> {
  pub(super) fn into_operation(self, space: Space) -> Operation {
    match self {
      Self::Mine(blocks, interval) => {
        let blocks = blocks.map_or(1, |value| value.0);
        let timing = interval.map_or(MineTiming::Default, |value| MineTiming::Interval(value.0));
        Operation::on_node(
          move |node| node.mine(MineRequest { blocks, timing }),
          |outcome| error::mining_result(outcome).map(|()| Value::Null),
        )
      }
      Self::EvmMine(input) => {
        let (blocks, timestamp) = match input {
          None => (1, None),
          Some(EvmMineInput::Timestamp(timestamp)) => (1, Some(timestamp.0)),
          Some(EvmMineInput::Options { timestamp, blocks }) => (
            blocks.map_or(1, |value| value.0),
            timestamp.map(|value| value.0),
          ),
        };
        let timing = timestamp.map_or(MineTiming::Default, MineTiming::Timestamp);
        Operation::on_node(
          move |node| node.mine(MineRequest { blocks, timing }),
          |outcome| error::mining_result(outcome).map(|()| json!("0x0")),
        )
      }
      Self::SetAutomine(enabled) => {
        Operation::on_node(move |node| node.set_automine(enabled), |_| Ok(Value::Null))
      }
      Self::GetAutomine => Operation::on_node(
        |node| node.mining_mode(),
        |mode| Ok(json!(mode == MiningMode::Auto)),
      ),
      Self::SetIntervalMining(interval) => Operation::on_node(
        move |node| node.set_interval_mining(Duration::from_secs(interval.0)),
        |result| {
          result
            .map(|_| Value::Null)
            .map_err(|_| RpcError::invalid_params())
        },
      ),
      Self::GetIntervalMining => Operation::on_node(
        |node| node.mining_mode(),
        |mode| {
          Ok(match mode {
            MiningMode::Interval(period) => json!(period.as_secs()),
            _ => Value::Null,
          })
        },
      ),
      Self::Snapshot => Operation::on_node(
        |node| node.create_checkpoint().sequence(),
        |sequence| Ok(json!(U256::from(sequence))),
      ),
      Self::Revert(id) => Operation::on_node(
        move |node| {
          if id > U256::from(u64::MAX) {
            return false;
          }

          node.revert_to_checkpoint_sequence(id.as_u64())
        },
        |reverted| Ok(json!(reverted)),
      ),
      Self::Reset(options) => match options.and_then(|options| options.forking) {
        None => Operation::on_node(|node| node.reset(), |()| Ok(Value::Null)),
        Some(forking) => Operation::on_node(
          move |node| node.reset_to_fork(forking.0),
          |result| result.map(|()| Value::Null).map_err(error::reset),
        ),
      },
      Self::IncreaseTime(increment) => Operation::on_node(
        move |node| node.increase_time(increment.0),
        |result| {
          result
            .map(|offset| json!(offset))
            .map_err(|_| RpcError::invalid_params())
        },
      ),
      Self::SetNextBlockTimestamp(timestamp) => Operation::on_node(
        move |node| node.set_next_block_timestamp(timestamp.0),
        |result| {
          result
            .map(|()| Value::Null)
            .map_err(|_| RpcError::invalid_params())
        },
      ),
      Self::SetBlockTimestampInterval(interval) => Operation::on_node(
        move |node| node.set_block_timestamp_interval(interval.0),
        |()| Ok(Value::Null),
      ),
      Self::RemoveBlockTimestampInterval => Operation::on_node(
        |node| node.remove_block_timestamp_interval(),
        |removed| Ok(json!(removed)),
      ),
      Self::SetBalance(address, balance) => {
        let address = address.into();
        Operation::on_node(
          move |node| {
            let address = address.into_address_with_space(&node.network())?;
            node
              .set_balance(address, balance.0)
              .map_err(CheckedError::Inner)
          },
          |result| result.map(|()| Value::Null).map_err(error::state_control),
        )
      }
      Self::AddBalance(address, amount) => {
        let address = address.into();
        Operation::on_node(
          move |node| {
            let address = address.into_address_with_space(&node.network())?;
            node
              .add_balance(address, amount.0)
              .map_err(CheckedError::Inner)
          },
          |result| result.map(|()| Value::Null).map_err(error::state_control),
        )
      }
      Self::SetNonce(address, nonce) => {
        let address = address.into();
        Operation::on_node(
          move |node| {
            let address = address.into_address_with_space(&node.network())?;
            node
              .set_nonce(address, nonce.0)
              .map_err(CheckedError::Inner)
          },
          |result| result.map(|()| Value::Null).map_err(error::state_control),
        )
      }
      Self::ImpersonateAccount(address) => {
        let address = address.into();
        Operation::on_node(
          move |node| {
            let address = address.into_address_with_space(&node.network())?;
            node.impersonate_account(address);
            Ok(())
          },
          |result: Result<(), cfx_rpc_cfx_types::address::UnexpectedRpcAddressNetwork>| {
            result.map(|()| Value::Null).map_err(error::invalid)
          },
        )
      }
      Self::StopImpersonatingAccount(address) => {
        let address = address.into();
        Operation::on_node(
          move |node| {
            let address = address.into_address_with_space(&node.network())?;
            node.stop_impersonating_account(address);
            Ok(())
          },
          |result: Result<(), cfx_rpc_cfx_types::address::UnexpectedRpcAddressNetwork>| {
            result.map(|()| Value::Null).map_err(error::invalid)
          },
        )
      }
      Self::AutoImpersonateAccount(enabled) => Operation::on_node(
        move |node| node.set_auto_impersonation(enabled),
        |()| Ok(Value::Null),
      ),
      Self::NodeInfo => Operation::on_node(
        |node| node.info(),
        |info| Ok(json!(convert::node_info(info))),
      ),
      Self::Metadata => Operation::on_node(
        |node| node.metadata(),
        move |info| Ok(json!(convert::metadata(info, space))),
      ),
      Self::DropTransaction(hash) => Operation::on_node(
        move |node| node.drop_transaction(hash),
        |result| {
          result
            .map(|hash| json!(hash))
            .map_err(|error| state_error(error.into()))
        },
      ),
      Self::DropAllTransactions => {
        Operation::on_node(|node| node.drop_all_transactions(), |()| Ok(Value::Null))
      }
      Self::RemovePoolTransactions(address) => {
        let address = address.into();
        Operation::on_node(
          move |node| {
            let address = address.into_address_with_space(&node.network())?;
            node.drop_account_transactions(address);
            Ok(())
          },
          |result: Result<(), cfx_rpc_cfx_types::address::UnexpectedRpcAddressNetwork>| {
            result.map(|()| Value::Null).map_err(error::invalid)
          },
        )
      }
      Self::SetCoinbase(address) => {
        let address = address.into();
        Operation::on_node(
          move |node| {
            let address = address.into_address(&node.network())?;
            node.set_author(address);
            Ok(())
          },
          |result: Result<(), cfx_rpc_cfx_types::address::UnexpectedRpcAddressNetwork>| {
            result.map(|()| Value::Null).map_err(error::invalid)
          },
        )
      }
      Self::Rollback(depth) => Operation::on_node(
        move |node| {
          let network = node.network();
          (node.rollback(depth.map_or(1, |depth| depth.0)), network)
        },
        move |(result, network)| {
          result
            .map(|()| Value::Null)
            .map_err(|error| error::reorg(error, space, network))
        },
      ),
      Self::Reorg(depth, transactions) => {
        let transactions: Vec<_> = transactions
          .into_iter()
          .map(|(transaction, offset)| (transaction.into_input(), offset.0))
          .collect();
        Operation::on_node(
          move |node| {
            let network = node.network();
            let result = transactions
              .into_iter()
              .map(|(transaction, offset)| Ok((transaction.into_block_input(&network)?, offset)))
              .collect::<Result<Vec<_>, _>>()
              .map_err(CheckedError::Network)
              .and_then(|transactions| {
                node
                  .reorg(depth.0, transactions, space)
                  .map_err(CheckedError::Inner)
              });
            (result, network)
          },
          move |(result, network)| {
            result
              .map(|()| Value::Null)
              .map_err(|error| error::reorg_execution(error, space, network))
          },
        )
      }
      Self::CreateBlock(params) => {
        let CreateBlockParams {
          parent,
          referees,
          transactions,
          timestamp,
        } = params;
        let transactions: Vec<_> = transactions
          .into_iter()
          .map(BlockTransaction::into_input)
          .collect();
        let timestamp = timestamp.map(|timestamp| timestamp.0);
        Operation::on_node(
          move |node| {
            let network = node.network();
            let result = transactions
              .into_iter()
              .map(|transaction| transaction.into_block_input(&network))
              .collect::<Result<Vec<_>, _>>()
              .map_err(CheckedError::Network)
              .and_then(|transactions| {
                node
                  .create_branch_block(parent, referees, transactions, timestamp, space)
                  .map_err(CheckedError::Inner)
              });
            (result, network)
          },
          move |(result, network)| {
            result
              .map(|hash| json!(hash))
              .map_err(|error| error::checked_reorg(error, space, network))
          },
        )
      }
      Self::SetPivot(hash) => Operation::on_node(
        move |node| {
          let network = node.network();
          (node.switch_pivot(hash), network)
        },
        move |(result, network)| {
          result
            .map(|change| json!(convert::chain_change(&change)))
            .map_err(|error| error::reorg(error, space, network))
        },
      ),
      Self::MineWithReferees(referees) => Operation::on_node(
        move |node| {
          let network = node.network();
          (node.mine_with_referees(referees), network)
        },
        move |(result, network)| {
          result
            .map(|hash| json!(hash))
            .map_err(|error| error::reorg(error, space, network))
        },
      ),
    }
  }
}
