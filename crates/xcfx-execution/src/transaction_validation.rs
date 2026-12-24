//! Transaction admission, packing validation, and raw decoding over protocol rules.

pub use cfx_executor::transaction_validation::PackingCheckResult;

use cfx_executor::{
  machine::Machine,
  spec::TransitionsEpochHeight,
  transaction_validation::{
    LocalValidationMode, ValidationContext as ExecutorValidationContext, ValidationMode,
    validate_transaction_common,
  },
};
use cfx_parameters::{block::MAX_BLOCK_SIZE_IN_BYTES, consensus::TRANSACTION_DEFAULT_EPOCH_BOUND};
use cfx_types::{AllChainID, Space, U256};
use cfx_vm_types::Spec;
use primitives::{
  BlockNumber, TransactionWithSignature,
  block::BlockHeight,
  transaction::{SignedTransaction, TransactionError},
};

use crate::runtime_transaction::RuntimeTransaction;

/// Non-skipped executions must consume a nonce; the executor cannot increment
/// an account nonce at `u64::MAX`.
pub(crate) const MAX_EXECUTABLE_NONCE: U256 = U256([u64::MAX - 1, 0, 0, 0]);

/// Protocol inputs required to validate a transaction at one chain view.
pub struct TransactionValidationContext<'a> {
  chain_id: AllChainID,
  height: BlockHeight,
  transitions: &'a TransitionsEpochHeight,
  transaction_epoch_bound: u64,
  spec: Spec,
}

impl<'a> TransactionValidationContext<'a> {
  /// Constructs a validation context whose VM [`Spec`] and transition heights
  /// are derived consistently from the same `(block_number, epoch_height)`.
  pub fn new(machine: &'a Machine, block_number: BlockNumber, epoch_height: BlockHeight) -> Self {
    let params = machine.params();
    Self {
      chain_id: AllChainID::new(
        params.chain_id(epoch_height, Space::Native),
        params.chain_id(epoch_height, Space::Ethereum),
      ),
      height: epoch_height,
      transitions: &params.transition_heights,
      transaction_epoch_bound: TRANSACTION_DEFAULT_EPOCH_BOUND,
      spec: machine.spec(block_number, epoch_height),
    }
  }

  fn validate_signed_with_mode(
    &self,
    transaction: &TransactionWithSignature,
    mode: LocalValidationMode,
  ) -> Result<(), TransactionError> {
    validate_transaction_common(
      transaction,
      &ExecutorValidationContext {
        chain_id: self.chain_id,
        height: self.height,
        transitions: self.transitions,
        transaction_epoch_bound: self.transaction_epoch_bound,
        max_nonce: Some(MAX_EXECUTABLE_NONCE),
        mode: ValidationMode::Local(mode, &self.spec),
      },
    )
  }

  fn validate_signed_for_pool_admission(
    &self,
    transaction: &TransactionWithSignature,
  ) -> Result<(), TransactionError> {
    self.validate_signed_with_mode(transaction, LocalValidationMode::MaybeLater)
  }

  /// Validates a transaction for transaction-pool admission (`MaybeLater` mode).
  pub fn validate_for_pool_admission(
    &self,
    transaction: &RuntimeTransaction,
  ) -> Result<(), TransactionError> {
    if transaction.selection_size() > MAX_BLOCK_SIZE_IN_BYTES {
      return Err(TransactionError::TooBig);
    }

    transaction.with_signed_transaction(|signed| self.validate_signed_for_pool_admission(signed))
  }

  /// Validates a transaction for immediate block packing (`Full` mode).
  pub fn validate_for_packing(
    &self,
    transaction: &RuntimeTransaction,
  ) -> Result<(), TransactionError> {
    if transaction.selection_size() > MAX_BLOCK_SIZE_IN_BYTES {
      return Err(TransactionError::TooBig);
    }

    transaction.with_signed_transaction(|signed| {
      self.validate_signed_with_mode(signed, LocalValidationMode::Full)
    })
  }

  /// Classifies a pooled transaction as immediately packable, future-pending, or invalid to drop.
  pub fn check_for_packing(&self, transaction: &RuntimeTransaction) -> PackingCheckResult {
    if transaction.selection_size() > MAX_BLOCK_SIZE_IN_BYTES {
      return PackingCheckResult::Drop;
    }

    transaction.with_signed_transaction(|signed| {
      if self
        .validate_signed_with_mode(signed, LocalValidationMode::Full)
        .is_ok()
      {
        PackingCheckResult::Pack
      } else if self.validate_signed_for_pool_admission(signed).is_ok() {
        PackingCheckResult::Pending
      } else {
        PackingCheckResult::Drop
      }
    })
  }
}

/// Decode, validate, and recover the sender of a raw transaction.
pub fn decode_and_validate_raw_transaction(
  raw: &[u8],
  context: &TransactionValidationContext<'_>,
) -> Result<RuntimeTransaction, TransactionError> {
  // Reject oversized input before RLP decoding.
  if raw.len() > MAX_BLOCK_SIZE_IN_BYTES {
    return Err(TransactionError::TooBig);
  }

  let transaction = TransactionWithSignature::from_raw(raw)?;
  context.validate_signed_for_pool_admission(&transaction)?;
  let public = transaction.recover_public()?;

  let transaction =
    RuntimeTransaction::from_recovered_signature(SignedTransaction::new(public, transaction));
  // Typed transactions carry an outer RLP byte-string prefix inside a block body,
  // so `selection_size()` can exceed `raw.len()` by a few bytes.
  if transaction.selection_size() > MAX_BLOCK_SIZE_IN_BYTES {
    return Err(TransactionError::TooBig);
  }

  Ok(transaction)
}

#[cfg(test)]
mod tests {
  use cfx_parameters::consensus::TRANSACTION_DEFAULT_EPOCH_BOUND;
  use cfx_types::{Address, U256};
  use cfxkey::{Generator, Random};
  use primitives::{
    Action, Transaction,
    transaction::{
      Eip155Transaction, EthereumTransaction, NativeTransaction, TransactionError,
      TypedNativeTransaction,
    },
  };
  use rlp::Encodable;

  use crate::{
    chain_spec::{ChainIds, ChainSpec},
    runtime_transaction::RuntimeTransaction,
  };

  use super::{
    PackingCheckResult, TransactionValidationContext, decode_and_validate_raw_transaction,
  };

  #[test]
  fn validates_signed_raw_decoding_and_impersonated_packing_lifecycle() {
    let ids = ChainIds {
      chain_id: 1029,
      espace_chain_id: 1030,
      network_id: 1029,
    };
    let spec = ChainSpec::new(ids);
    let current_height = TRANSACTION_DEFAULT_EPOCH_BOUND + 50;
    let ctx = TransactionValidationContext::new(spec.machine(), current_height, current_height);

    // Real signed eSpace tx round-trips through raw decode & sender recovery, and rejects wrong chain_id.
    let keypair = Random.generate().unwrap();
    let signed = Transaction::Ethereum(EthereumTransaction::Eip155(Eip155Transaction {
      nonce: U256::zero(),
      gas_price: U256::from(1_000_000_000u64),
      gas: U256::from(21_000u64),
      action: Action::Call(Address::repeat_byte(0x22)),
      value: U256::zero(),
      data: Vec::new(),
      chain_id: Some(ids.espace_chain_id),
    }))
    .sign(keypair.secret());
    let raw = signed.transaction.transaction.rlp_bytes();
    let decoded = decode_and_validate_raw_transaction(&raw, &ctx).unwrap();
    assert_eq!(decoded.sender(), signed.sender);
    assert_eq!(decoded.hash(), signed.hash());
    assert!(matches!(
      ctx.check_for_packing(&decoded),
      PackingCheckResult::Pack
    ));

    let wrong_chain_raw = Transaction::Ethereum(EthereumTransaction::Eip155(Eip155Transaction {
      nonce: U256::zero(),
      gas_price: U256::from(1_000_000_000u64),
      gas: U256::from(21_000u64),
      action: Action::Call(Address::repeat_byte(0x22)),
      value: U256::zero(),
      data: Vec::new(),
      chain_id: Some(ids.espace_chain_id + 1),
    }))
    .sign(keypair.secret())
    .transaction
    .transaction
    .rlp_bytes();
    assert!(matches!(
      decode_and_validate_raw_transaction(&wrong_chain_raw, &ctx),
      Err(TransactionError::ChainIdMismatch { .. })
    ));

    // Impersonated Core tx preserves epoch-height Pack / Pending / Drop transitions without leaking a signed tx.
    let sender = Address::repeat_byte(0x11);
    let make_core = |epoch_height| {
      RuntimeTransaction::from_impersonated(
        Transaction::Native(TypedNativeTransaction::Cip155(NativeTransaction {
          nonce: U256::zero(),
          gas_price: U256::from(1_000_000_000u64),
          gas: U256::from(21_000u64),
          action: Action::Call(Address::repeat_byte(0x12)),
          value: U256::zero(),
          storage_limit: 0,
          epoch_height,
          chain_id: ids.chain_id,
          data: Vec::new(),
        })),
        sender,
      )
    };

    let packable = make_core(current_height);
    assert!(packable.signed_transaction().is_none());
    assert!(ctx.validate_for_pool_admission(&packable).is_ok());
    assert!(matches!(
      ctx.check_for_packing(&packable),
      PackingCheckResult::Pack
    ));

    let future = make_core(current_height + TRANSACTION_DEFAULT_EPOCH_BOUND + 1);
    assert!(ctx.validate_for_pool_admission(&future).is_ok());
    assert!(matches!(
      ctx.check_for_packing(&future),
      PackingCheckResult::Pending
    ));

    let expired = make_core(0);
    assert!(ctx.validate_for_pool_admission(&expired).is_err());
    assert!(matches!(
      ctx.check_for_packing(&expired),
      PackingCheckResult::Drop
    ));
  }
}
