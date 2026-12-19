//! Assembly of protocol transactions from resolved fields.

use cfx_types::{AddressWithSpace, Space, U256};
use primitives::{
  Action, Transaction,
  transaction::{
    Cip1559Transaction, Cip2930Transaction, Eip155Transaction, Eip1559Transaction,
    Eip2930Transaction, Eip7702Transaction, EthereumTransaction, NativeTransaction,
    TypedNativeTransaction,
  },
};

use super::{EthereumTransactionType, NativeTransactionType, TransactionRequest};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransactionType {
  Native(NativeTransactionType),
  Ethereum(EthereumTransactionType),
}

impl TransactionType {
  pub fn space(self) -> Space {
    match self {
      Self::Native(_) => Space::Native,
      Self::Ethereum(_) => Space::Ethereum,
    }
  }

  pub fn has_dynamic_fee(self) -> bool {
    matches!(
      self,
      Self::Native(NativeTransactionType::DynamicFee)
        | Self::Ethereum(
          EthereumTransactionType::DynamicFee | EthereumTransactionType::Authorization
        )
    )
  }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransactionFees {
  /// A fixed price for legacy/access-list transactions, otherwise the fee cap.
  pub gas_price: U256,
  pub priority_fee: U256,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransactionFields {
  pub sender: AddressWithSpace,
  pub nonce: U256,
  pub chain_id: u32,
  pub epoch_height: u64,
  pub fees: TransactionFees,
}

/// An immutable preparation result shared by submission estimation and final
/// assembly. Only gas and Core storage limits remain for the owning operation.
#[derive(Debug)]
pub struct TransactionTemplate<'a> {
  request: &'a TransactionRequest,
  transaction_type: TransactionType,
  fields: TransactionFields,
}

impl<'a> TransactionTemplate<'a> {
  /// Constructs an assembly template for an already-validated request.
  pub fn new(
    request: &'a TransactionRequest,
    transaction_type: TransactionType,
    fields: TransactionFields,
  ) -> Self {
    assert_eq!(
      request.space(),
      transaction_type.space(),
      "transaction request space must match transaction type space"
    );
    assert_eq!(
      fields.sender.space,
      request.space(),
      "transaction sender space must match transaction request space"
    );
    assert!(
      !matches!(
        transaction_type,
        TransactionType::Ethereum(EthereumTransactionType::Authorization)
      ) || matches!(request.action, Action::Call(_)),
      "authorization list transactions require a destination address"
    );

    Self {
      request,
      transaction_type,
      fields,
    }
  }

  pub fn request(&self) -> &TransactionRequest {
    self.request
  }

  pub fn sender(&self) -> AddressWithSpace {
    self.fields.sender
  }

  pub fn nonce(&self) -> U256 {
    self.fields.nonce
  }

  pub fn build(&self, gas: U256, storage_limit: u64) -> Transaction {
    let TransactionFields {
      nonce,
      chain_id,
      epoch_height,
      fees,
      ..
    } = self.fields;
    let TransactionFees {
      gas_price,
      priority_fee,
    } = fees;
    let action = self.request.action;
    let value = self.request.value;
    let data = self.request.data.clone();
    let access_list = self.request.access_list.clone().unwrap_or_default();
    match self.transaction_type {
      TransactionType::Native(transaction_type) => Transaction::Native(match transaction_type {
        NativeTransactionType::Legacy => TypedNativeTransaction::Cip155(NativeTransaction {
          nonce,
          gas,
          gas_price,
          action,
          value,
          data,
          chain_id,
          epoch_height,
          storage_limit,
        }),
        NativeTransactionType::AccessList => TypedNativeTransaction::Cip2930(Cip2930Transaction {
          nonce,
          gas,
          gas_price,
          action,
          value,
          data,
          chain_id,
          epoch_height,
          storage_limit,
          access_list,
        }),
        NativeTransactionType::DynamicFee => TypedNativeTransaction::Cip1559(Cip1559Transaction {
          nonce,
          gas,
          max_fee_per_gas: gas_price,
          max_priority_fee_per_gas: priority_fee,
          action,
          value,
          data,
          chain_id,
          epoch_height,
          storage_limit,
          access_list,
        }),
      }),
      TransactionType::Ethereum(transaction_type) => {
        Transaction::Ethereum(match transaction_type {
          // The upstream Eip155 payload is the legacy RLP format; supplying a
          // chain ID enables its replay protection.
          EthereumTransactionType::Legacy => EthereumTransaction::Eip155(Eip155Transaction {
            nonce,
            gas,
            gas_price,
            action,
            value,
            data,
            chain_id: Some(chain_id),
          }),
          EthereumTransactionType::AccessList => EthereumTransaction::Eip2930(Eip2930Transaction {
            nonce,
            gas,
            gas_price,
            action,
            value,
            data,
            chain_id,
            access_list,
          }),
          EthereumTransactionType::DynamicFee => EthereumTransaction::Eip1559(Eip1559Transaction {
            nonce,
            gas,
            max_fee_per_gas: gas_price,
            max_priority_fee_per_gas: priority_fee,
            action,
            value,
            data,
            chain_id,
            access_list,
          }),
          EthereumTransactionType::Authorization => {
            let Action::Call(destination) = action else {
              unreachable!("TransactionTemplate::new requires a Call destination for EIP-7702")
            };
            EthereumTransaction::Eip7702(Eip7702Transaction {
              nonce,
              gas,
              max_fee_per_gas: gas_price,
              max_priority_fee_per_gas: priority_fee,
              destination,
              value,
              data,
              chain_id,
              access_list,
              authorization_list: self
                .request
                .authorization_list()
                .cloned()
                .unwrap_or_default(),
            })
          }
        })
      }
    }
  }
}
