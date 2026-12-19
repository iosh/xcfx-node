use std::sync::Arc;

use cfx_types::{
  Address, AddressSpaceUtil, AddressWithSpace, CreateContractAddressType, H256, Space, U256,
  address_util::AddressUtil, cal_contract_address,
};
use keccak_hash::keccak;
use primitives::{
  Action, SignedTransaction, Transaction, TransactionStatus, TransactionWithSignature,
};
use rlp::{Encodable, RlpStream};

// Identifies the versioned Runtime encoding for impersonated transactions.
const IMPERSONATED_TRANSACTION_TAG: &[u8] = b"xcfx-node/impersonated/v1";

/// Root creation address for a successful transaction, using its Space's rules.
pub fn created_contract_address(
  transaction: &Transaction,
  sender: Address,
  status: TransactionStatus,
) -> Option<Address> {
  if status != TransactionStatus::Success || transaction.action() != Action::Create {
    return None;
  }

  let kind = match transaction.space() {
    Space::Native => CreateContractAddressType::FromSenderNonceAndCodeHash,
    Space::Ethereum => CreateContractAddressType::FromSenderNonce,
  };
  let (mut created, _) =
    cal_contract_address(kind, &sender, transaction.nonce(), transaction.data());
  if transaction.space() == Space::Native {
    created.set_contract_type_bits();
  }
  Some(created)
}

fn encode_impersonated_transaction(transaction: &Transaction, sender: Address) -> Vec<u8> {
  let payload = TransactionWithSignature::new_unsigned(transaction.clone());
  let payload = rlp::encode(&payload);
  let mut encoded = RlpStream::new_list(4);

  encoded.append(&IMPERSONATED_TRANSACTION_TAG);
  encoded.append(&payload);
  encoded.append(&sender);
  encoded.append(&transaction.space());

  encoded.out().to_vec()
}

pub(crate) fn fake_sign_for_execution(
  transaction: Transaction,
  sender: Address,
) -> SignedTransaction {
  let sender = sender.with_space(transaction.space());

  match transaction {
    Transaction::Native(transaction) => transaction.fake_sign_rpc(sender),
    Transaction::Ethereum(transaction) => transaction.fake_sign_rpc(sender),
  }
}

#[derive(Clone, Debug)]
struct RecoveredTransaction(Arc<SignedTransaction>);

impl RecoveredTransaction {
  fn new(mut transaction: SignedTransaction) -> Self {
    // Raw decoding caches wire length; block selection and queries need the
    // RLP item length used by a block body.
    transaction.transaction.rlp_size = Some(transaction.transaction.rlp_bytes().len());

    Self(Arc::new(transaction))
  }

  fn as_ref(&self) -> &SignedTransaction {
    self.0.as_ref()
  }

  fn into_arc(self) -> Arc<SignedTransaction> {
    self.0
  }
}

#[derive(Clone, Debug)]
struct ImpersonatedTransaction {
  transaction: Arc<Transaction>,
  sender: Address,
  hash: H256,
  selection_size: usize,
}

impl ImpersonatedTransaction {
  fn new(transaction: Arc<Transaction>, sender: Address) -> Self {
    let encoded = encode_impersonated_transaction(transaction.as_ref(), sender);
    let selection_size = encoded.len();
    let hash = keccak(encoded);

    Self {
      transaction,
      sender,
      hash,
      selection_size,
    }
  }

  fn transaction(&self) -> &Transaction {
    self.transaction.as_ref()
  }

  fn sender(&self) -> Address {
    self.sender
  }

  fn hash(&self) -> H256 {
    self.hash
  }
}

#[derive(Clone, Debug)]
struct SystemTransaction(Arc<SignedTransaction>);

impl SystemTransaction {
  fn as_ref(&self) -> &SignedTransaction {
    self.0.as_ref()
  }

  fn into_arc(self) -> Arc<SignedTransaction> {
    self.0
  }
}

/// Provenance of a [`RuntimeTransaction`] inside the local execution runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransactionOrigin {
  Signed,
  Impersonated,
  System,
}

#[derive(Clone, Debug)]
enum RuntimeTransactionKind {
  Signed(RecoveredTransaction),
  Impersonated(ImpersonatedTransaction),
  System(SystemTransaction),
}

/// Transaction carried through pool admission, selection, block execution, and persistence.
#[derive(Clone, Debug)]
pub struct RuntimeTransaction(RuntimeTransactionKind);

impl RuntimeTransaction {
  /// Wraps a transaction whose signature and sender have been established by the caller.
  pub fn from_recovered_signature(transaction: SignedTransaction) -> Self {
    Self(RuntimeTransactionKind::Signed(RecoveredTransaction::new(
      transaction,
    )))
  }

  /// Wraps a payload after the caller establishes its Runtime admission context.
  /// New submissions must check impersonation authorization; trusted replay may
  /// restore an already-admitted transaction without rechecking current state.
  pub fn from_impersonated(transaction: Transaction, sender: Address) -> Self {
    Self(RuntimeTransactionKind::Impersonated(
      ImpersonatedTransaction::new(Arc::new(transaction), sender),
    ))
  }

  /// Wraps a transaction constructed by a controlled system path.
  pub fn from_system(transaction: Arc<SignedTransaction>) -> Self {
    Self(RuntimeTransactionKind::System(SystemTransaction(
      transaction,
    )))
  }

  pub fn origin(&self) -> TransactionOrigin {
    match self.0 {
      RuntimeTransactionKind::Signed(_) => TransactionOrigin::Signed,
      RuntimeTransactionKind::Impersonated(_) => TransactionOrigin::Impersonated,
      RuntimeTransactionKind::System(_) => TransactionOrigin::System,
    }
  }

  pub fn is_impersonated(&self) -> bool {
    matches!(self.0, RuntimeTransactionKind::Impersonated(_))
  }

  pub fn is_system(&self) -> bool {
    matches!(self.0, RuntimeTransactionKind::System(_))
  }

  pub fn sender(&self) -> Address {
    match &self.0 {
      RuntimeTransactionKind::Signed(transaction) => transaction.as_ref().sender,
      RuntimeTransactionKind::Impersonated(transaction) => transaction.sender(),
      RuntimeTransactionKind::System(transaction) => transaction.as_ref().sender,
    }
  }

  /// Returns the stable identity hash used by this local Runtime.
  ///
  /// For an impersonated transaction this is not a standard Conflux wire hash.
  pub fn hash(&self) -> H256 {
    match &self.0 {
      RuntimeTransactionKind::Signed(transaction) => transaction.as_ref().hash(),
      RuntimeTransactionKind::Impersonated(transaction) => transaction.hash(),
      RuntimeTransactionKind::System(transaction) => transaction.as_ref().hash(),
    }
  }

  pub fn space(&self) -> Space {
    self.transaction().space()
  }

  pub fn sender_with_space(&self) -> AddressWithSpace {
    self.sender().with_space(self.space())
  }

  pub fn nonce(&self) -> &U256 {
    self.transaction().nonce()
  }

  pub fn gas(&self) -> &U256 {
    self.transaction().gas()
  }

  pub fn gas_price(&self) -> &U256 {
    self.transaction().gas_price()
  }

  pub fn value(&self) -> &U256 {
    self.transaction().value()
  }

  pub fn storage_limit(&self) -> Option<u64> {
    self.transaction().storage_limit()
  }

  /// Returns the size charged by local block selection.
  ///
  /// Signed/System transactions use their block-body encoding. An impersonated
  /// transaction uses its canonical local envelope; the temporary signed view
  /// used by validation/execution is a separate adapter detail.
  pub fn selection_size(&self) -> usize {
    match &self.0 {
      RuntimeTransactionKind::Signed(transaction) => transaction.as_ref().rlp_size(),
      RuntimeTransactionKind::System(transaction) => transaction.as_ref().rlp_size(),
      RuntimeTransactionKind::Impersonated(transaction) => transaction.selection_size,
    }
  }

  pub fn transaction(&self) -> &Transaction {
    match &self.0 {
      RuntimeTransactionKind::Signed(transaction) => &transaction.as_ref().unsigned,
      RuntimeTransactionKind::Impersonated(transaction) => transaction.transaction(),
      RuntimeTransactionKind::System(transaction) => &transaction.as_ref().unsigned,
    }
  }

  /// Returns the signed protocol transaction when this transaction carries one.
  ///
  /// Impersonated transactions intentionally have no real signature.
  pub fn signed_transaction(&self) -> Option<&SignedTransaction> {
    match &self.0 {
      RuntimeTransactionKind::Signed(transaction) => Some(transaction.as_ref()),
      RuntimeTransactionKind::Impersonated(_) => None,
      RuntimeTransactionKind::System(transaction) => Some(transaction.as_ref()),
    }
  }

  /// Consumes this transaction and returns its signed protocol representation, if present.
  pub fn into_signed_transaction(self) -> Option<Arc<SignedTransaction>> {
    match self.0 {
      RuntimeTransactionKind::Signed(transaction) => Some(transaction.into_arc()),
      RuntimeTransactionKind::Impersonated(_) => None,
      RuntimeTransactionKind::System(transaction) => Some(transaction.into_arc()),
    }
  }

  /// Returns the wire representation used by read-only transaction queries.
  /// Impersonated signatures are placeholders: these bytes do not preserve the
  /// Runtime hash or authorize the Runtime sender when submitted as a raw transaction.
  pub fn query_raw(&self) -> Vec<u8> {
    match &self.0 {
      RuntimeTransactionKind::Signed(transaction) => transaction
        .as_ref()
        .transaction
        .transaction
        .rlp_bytes()
        .to_vec(),
      RuntimeTransactionKind::System(transaction) => transaction
        .as_ref()
        .transaction
        .transaction
        .rlp_bytes()
        .to_vec(),
      RuntimeTransactionKind::Impersonated(transaction) => {
        primitives::transaction::TransactionWithSignatureSerializePart {
          unsigned: transaction.transaction().clone(),
          v: 0,
          r: U256::one(),
          s: U256::one(),
        }
        .rlp_bytes()
        .to_vec()
      }
    }
  }

  /// Gives a controlled caller an executor-compatible signed view.
  ///
  /// For an impersonated transaction the view is constructed on the stack and
  /// cannot escape the callback. It must not be used as a Runtime hash, block
  /// body, query raw bytes, or proof of a real signature.
  pub fn with_signed_transaction<T>(&self, callback: impl FnOnce(&SignedTransaction) -> T) -> T {
    match &self.0 {
      RuntimeTransactionKind::Signed(transaction) => callback(transaction.as_ref()),
      RuntimeTransactionKind::System(transaction) => callback(transaction.as_ref()),
      RuntimeTransactionKind::Impersonated(transaction) => {
        let signed =
          fake_sign_for_execution(transaction.transaction().clone(), transaction.sender());
        callback(&signed)
      }
    }
  }
}
