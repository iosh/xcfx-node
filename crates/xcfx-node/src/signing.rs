mod accounts;
mod message;

pub use message::MessageSigningError;

pub use accounts::{
  AccountConfigError, AccountSource, DerivationPathPrefix, MnemonicAccountConfig, MnemonicPhrase,
};

use std::collections::{BTreeMap, BTreeSet};

use cfx_types::{Address, AddressSpaceUtil, AddressWithSpace, Space, U256};
use cfxkey::KeyPair;
use primitives::{SignedTransaction, Transaction};
use thiserror::Error;

/// Distinct signing keys resolved to the same address in one space.
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
#[error("address {address:?} is already associated with a different signing key")]
pub struct SigningKeyConflict {
  pub(crate) address: AddressWithSpace,
}

/// Stable, instance-owned signing keys.
///
/// The same key pair may be addressed in either Conflux space. Signing keys stay
/// outside Runtime checkpoints: restoring chain state must not copy, remove, or
/// replace private key material.
#[derive(Default)]
pub(crate) struct SigningKeys {
  keys: Vec<KeyPair>,
  by_address: BTreeMap<AddressWithSpace, usize>,
}

impl SigningKeys {
  fn len(&self) -> usize {
    self.keys.len()
  }

  pub(crate) fn add(&mut self, key_pair: KeyPair) -> Result<(), SigningKeyConflict> {
    let addresses = [
      key_pair.address().with_native_space(),
      key_pair.evm_address().with_evm_space(),
    ];

    for address in addresses {
      if let Some(index) = self.by_address.get(&address)
        && self.keys[*index] != key_pair
      {
        return Err(SigningKeyConflict { address });
      }
    }

    // Both addresses are installed together; a duplicate keeps its original position.
    if self.by_address.contains_key(&addresses[0]) {
      return Ok(());
    }

    let index = self.keys.len();
    self.keys.push(key_pair);
    for address in addresses {
      self.by_address.insert(address, index);
    }

    Ok(())
  }

  /// Returns addresses in the order their keys were first registered.
  pub(crate) fn addresses(&self, space: Space) -> impl Iterator<Item = Address> + '_ {
    self.keys.iter().map(move |key| match space {
      Space::Native => key.address(),
      Space::Ethereum => key.evm_address(),
    })
  }

  /// Builds equal initial balance allocations for every registered key in both Spaces.
  pub(crate) fn allocations(&self, balance: U256) -> BTreeMap<AddressWithSpace, U256> {
    [Space::Native, Space::Ethereum]
      .into_iter()
      .flat_map(|space| {
        self
          .addresses(space)
          .map(move |address| (address.with_space(space), balance))
      })
      .collect()
  }

  pub(crate) fn contains(&self, address: AddressWithSpace) -> bool {
    self.by_address.contains_key(&address)
  }

  fn key_pair(&self, address: AddressWithSpace) -> Option<&KeyPair> {
    self
      .by_address
      .get(&address)
      .map(|index| &self.keys[*index])
  }

  /// Borrows a registered key without exposing its secret material.
  pub(crate) fn transaction_signer(
    &self,
    address: AddressWithSpace,
  ) -> Option<TransactionSigner<'_>> {
    self.key_pair(address).map(|key| TransactionSigner {
      key,
      space: address.space,
    })
  }
}

/// An instance-owned key borrowed for a transaction in one Space.
pub(crate) struct TransactionSigner<'a> {
  key: &'a KeyPair,
  space: Space,
}

impl TransactionSigner<'_> {
  pub(crate) fn sign(self, transaction: Transaction) -> SignedTransaction {
    assert_eq!(
      transaction.space(),
      self.space,
      "transaction preparation preserves the signer's Space"
    );
    transaction.sign(self.key.secret())
  }
}

/// Ephemeral authorization for impersonated senders.
///
/// Authorization is independent of signing keys and Runtime checkpoints.
/// `reset` clears manual and automatic authorization; `revert` preserves both.
#[derive(Default)]
pub(crate) struct ImpersonationState {
  authorized: BTreeSet<AddressWithSpace>,
  auto_impersonation: bool,
}

impl ImpersonationState {
  pub(crate) fn authorize(&mut self, address: AddressWithSpace) -> bool {
    self.authorized.insert(address)
  }

  pub(crate) fn revoke(&mut self, address: AddressWithSpace) -> bool {
    self.authorized.remove(&address)
  }

  pub(crate) fn is_authorized(&self, address: AddressWithSpace) -> bool {
    self.auto_impersonation || self.authorized.contains(&address)
  }

  pub(crate) fn set_auto_impersonation(&mut self, enabled: bool) {
    self.auto_impersonation = enabled;
  }

  /// Lists explicit grants in address order, independently of the automatic mode.
  pub(crate) fn explicit_addresses(&self, space: Space) -> impl Iterator<Item = Address> + '_ {
    self
      .authorized
      .iter()
      .filter_map(move |address| (address.space == space).then_some(address.address))
  }

  pub(crate) fn clear(&mut self) {
    self.authorized.clear();
    self.auto_impersonation = false;
  }
}
