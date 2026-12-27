//! eSpace block, transaction, and receipt queries, plus reads from shared state positions.

use std::sync::Arc;

use cfx_rpc_eth_types::{Receipt as EthereumReceipt, Transaction as EthereumTransaction};
use cfx_types::{Address, AddressSpaceUtil, BigEndianHash, H256, Space, U256};
use primitives::block::BlockHeight;
use xcfx_state::State;

use crate::chain::{EspaceBlockView, EspaceTransactionView};
use xcfx_execution::runtime_transaction::RuntimeTransaction;
use xcfx_fork::service::{ForkClient, ForkReadError, HistoryBlockId};
use xcfx_rpc_client::EthereumBlock;

use super::{EpochSelector, NodeRuntime, StateQueryError, StateSelector, StateSource};

#[derive(Clone, Copy, Debug)]
pub enum EspaceBlockSelector {
  Epoch(EpochSelector),
  Hash(H256),
}

/// An eSpace receipt captured during one node operation. Local results pin their
/// epoch; remote results have already passed the fixed-prefix history checks.
#[derive(Clone)]
pub enum EspaceReceipt {
  Local(EspaceTransactionView),
  Fork(Arc<EthereumReceipt>),
}

pub enum EspaceBlock {
  Local(EspaceBlockView),
  Fork(Arc<EthereumBlock>),
}

pub enum EspaceTransaction {
  Pool(RuntimeTransaction),
  Local(EspaceTransactionView),
  Fork(Arc<EthereumTransaction>),
}

pub enum EspaceBlockReceipts {
  Local(EspaceBlockView),
  Fork(Arc<[EthereumReceipt]>),
}

pub(in crate::runtime) enum EspaceBlockTarget<'a> {
  Local(EspaceBlockView),
  Fork {
    client: &'a ForkClient,
    selector: HistoryBlockId,
  },
}

impl NodeRuntime {
  /// Selects an executed eSpace block, including optimistic epochs. A block hash
  /// must identify an active pivot; known detached blocks never fall back remotely.
  pub(in crate::runtime) fn espace_block_target(
    &self,
    selector: EspaceBlockSelector,
  ) -> Option<EspaceBlockTarget<'_>> {
    let initial = self.reset_state.origin_record();
    let height = match selector {
      EspaceBlockSelector::Epoch(epoch) => self.epoch_height(epoch),
      EspaceBlockSelector::Hash(hash) => {
        if hash == initial.epoch_id() {
          initial.epoch_height()
        } else if let Some(block) = self.runtime_state.history.mined_block_by_hash(&hash) {
          if block.epoch_id() != hash {
            return None;
          }
          block.epoch_height()
        } else {
          if self.runtime_state.graph.block(&hash).is_some() {
            return None;
          }
          return initial.fork_client().map(|client| EspaceBlockTarget::Fork {
            client,
            selector: HistoryBlockId::Hash(hash),
          });
        }
      }
    };

    if let Some(client) = initial.fork_client()
      && height <= client.base().anchor.epoch_height
    {
      return Some(EspaceBlockTarget::Fork {
        client,
        selector: HistoryBlockId::Epoch(height),
      });
    }
    self
      .runtime_state
      .history
      .epoch_at_height(height)?
      .espace_block()
      .map(EspaceBlockTarget::Local)
  }

  pub(in crate::runtime) fn espace_block_height(
    &self,
    selector: EspaceBlockSelector,
  ) -> Result<Option<BlockHeight>, ForkReadError> {
    match self.espace_block_target(selector) {
      None => Ok(None),
      Some(EspaceBlockTarget::Local(block)) => Ok(Some(block.epoch_height())),
      Some(EspaceBlockTarget::Fork { client, selector }) => match selector {
        HistoryBlockId::Epoch(height) | HistoryBlockId::Number(height) => Ok(Some(height)),
        HistoryBlockId::Hash(hash) => client.epoch_by_hash(hash, true),
      },
    }
  }

  pub(crate) fn espace_block(
    &self,
    selector: EspaceBlockSelector,
    full_transactions: bool,
  ) -> Result<Option<EspaceBlock>, ForkReadError> {
    match self.espace_block_target(selector) {
      None => Ok(None),
      Some(EspaceBlockTarget::Local(block)) => Ok(Some(EspaceBlock::Local(block))),
      Some(EspaceBlockTarget::Fork { client, selector }) => Ok(
        client
          .espace_block(selector, full_transactions)?
          .map(EspaceBlock::Fork),
      ),
    }
  }

  pub(crate) fn espace_transaction_by_block_and_index(
    &self,
    selector: EspaceBlockSelector,
    index: usize,
  ) -> Result<Option<EspaceTransaction>, ForkReadError> {
    match self.espace_block_target(selector) {
      None => Ok(None),
      Some(EspaceBlockTarget::Local(block)) => {
        Ok(block.transaction_at(index).map(EspaceTransaction::Local))
      }
      Some(EspaceBlockTarget::Fork { client, selector }) => Ok(
        client
          .espace_transaction_by_block_and_index(selector, index)?
          .map(EspaceTransaction::Fork),
      ),
    }
  }

  pub(crate) fn espace_block_receipts(
    &self,
    selector: EspaceBlockSelector,
  ) -> Result<Option<EspaceBlockReceipts>, ForkReadError> {
    match self.espace_block_target(selector) {
      None => Ok(None),
      Some(EspaceBlockTarget::Local(block)) => Ok(Some(EspaceBlockReceipts::Local(block))),
      Some(EspaceBlockTarget::Fork { client, selector }) => Ok(
        client
          .espace_block_receipts(selector)?
          .map(EspaceBlockReceipts::Fork),
      ),
    }
  }

  /// Pool and local identities shadow remote history, including other-Space entries.
  pub(crate) fn espace_transaction_by_hash(
    &self,
    hash: H256,
  ) -> Result<Option<EspaceTransaction>, ForkReadError> {
    if let Some(transaction) = self.pool_transaction_by_hash(hash) {
      return Ok(
        (transaction.space() == Space::Ethereum)
          .then(|| EspaceTransaction::Pool(transaction.clone())),
      );
    }
    let history = &self.runtime_state.history;
    if let Some(transaction) = history.mined_espace_transaction_by_hash(&hash) {
      return Ok(Some(EspaceTransaction::Local(transaction)));
    }
    if history.contains_mined_transaction(&hash) {
      return Ok(None);
    }
    match self.reset_state.origin_record().fork_client() {
      Some(client) => Ok(
        client
          .espace_transaction_by_hash(hash)?
          .map(EspaceTransaction::Fork),
      ),
      None => Ok(None),
    }
  }

  /// Completes pool, local, and fixed-prefix receipt lookup without borrowing Runtime.
  /// Pool entries and unavailable local receipts never fall back to remote IO.
  pub(crate) fn espace_transaction_receipt_by_hash(
    &self,
    hash: H256,
  ) -> Result<Option<EspaceReceipt>, ForkReadError> {
    if self.pool_transaction_by_hash(hash).is_some() {
      return Ok(None);
    }
    let history = &self.runtime_state.history;
    if let Some(transaction) = history.mined_espace_transaction_by_hash(&hash) {
      return Ok(
        (transaction.block().epoch_height() <= history.latest_state_height())
          .then_some(EspaceReceipt::Local(transaction)),
      );
    }
    if history.contains_mined_transaction(&hash) {
      return Ok(None);
    }
    match self.reset_state.origin_record().fork_client() {
      Some(client) => Ok(
        client
          .espace_receipt_by_hash(hash)?
          .map(EspaceReceipt::Fork),
      ),
      None => Ok(None),
    }
  }

  /// Finds a pool entry, otherwise the last active local projection match.
  /// Phantom sender/nonce duplicates are valid; remote history is not scanned.
  pub(crate) fn espace_transaction_by_sender_and_nonce(
    &self,
    sender: Address,
    nonce: U256,
  ) -> Option<EspaceTransaction> {
    if let Some(pooled) = self
      .runtime_state
      .transaction_pool
      .transactions_in_nonce_range(sender.with_evm_space(), nonce..=nonce)
      .next()
    {
      return Some(EspaceTransaction::Pool(pooled.transaction().clone()));
    }
    self
      .runtime_state
      .history
      .mined_espace_transaction_by_sender_and_nonce(sender, nonce)
      .map(EspaceTransaction::Local)
  }

  /// Local state begins at the funded Fork Base; earlier fields use its fixed remote prefix.
  /// State selection preserves numeric visibility and the existing stable-tag rules.
  pub(crate) fn espace_balance_at(
    &self,
    address: Address,
    selector: StateSelector,
  ) -> Result<U256, StateQueryError> {
    match self.state_source(selector)? {
      StateSource::Local(epoch) => Ok(epoch.state().version.balance(&address.with_evm_space())?),
      StateSource::Fork {
        client,
        epoch_height,
      } => Ok(client.espace_balance_at(address, epoch_height)?),
    }
  }

  pub(crate) fn espace_nonce_at(
    &self,
    address: Address,
    selector: StateSelector,
  ) -> Result<U256, StateQueryError> {
    match self.state_source(selector)? {
      StateSource::Local(epoch) => Ok(
        State::from_database(epoch.state().version.open_database())?
          .nonce(&address.with_evm_space())?,
      ),
      StateSource::Fork {
        client,
        epoch_height,
      } => Ok(client.espace_nonce_at(address, epoch_height)?),
    }
  }

  pub(crate) fn espace_pending_nonce(&self, address: Address) -> crate::state::StateResult<U256> {
    self.pending_nonce(address.with_evm_space())
  }

  pub(crate) fn espace_code_at(
    &self,
    address: Address,
    selector: StateSelector,
  ) -> Result<Arc<Vec<u8>>, StateQueryError> {
    match self.state_source(selector)? {
      StateSource::Local(epoch) => Ok(
        State::from_database(epoch.state().version.open_database())?
          .code(&address.with_evm_space())?
          .unwrap_or_default(),
      ),
      StateSource::Fork {
        client,
        epoch_height,
      } => Ok(client.espace_code_at(address, epoch_height)?),
    }
  }

  pub(crate) fn espace_storage_at(
    &self,
    address: Address,
    position: H256,
    selector: StateSelector,
  ) -> Result<H256, StateQueryError> {
    match self.state_source(selector)? {
      StateSource::Local(epoch) => {
        // A development write can leave a slot after default account fields
        // have been omitted from storage. Read the slot independently.
        let value = epoch
          .state()
          .version
          .open_database()
          .get_storage_entry(&address.with_evm_space(), position.as_bytes())?
          .map_or(U256::zero(), |entry| entry.value());
        Ok(H256::from_uint(&value))
      }
      StateSource::Fork {
        client,
        epoch_height,
      } => Ok(client.espace_storage_at(address, position, epoch_height)?),
    }
  }
}
