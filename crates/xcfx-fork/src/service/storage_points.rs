//! A temporary sponsorship change distinguishes otherwise-hidden CIP-107 state.

use cfx_parameters::{
  consensus::ONE_CFX_IN_DRIP,
  internal_contract_addresses::{
    CONTEXT_CONTRACT_ADDRESS, SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS,
  },
};
use cfx_rpc_cfx_types::TransactionRequest;
use cfx_types::{Address, U256, U512};
use keccak_hash::keccak;
use xcfx_state::account::Account;

use crate::base::ForkBase;

use super::ForkReadError;

/// Probe transaction constructed to detect whether a Core contract has initialized CIP-107 storage points.
pub struct InitializationProbe {
  request: TransactionRequest,
  uninitialized_balance: U256,
  initialized_balance: U256,
}

impl InitializationProbe {
  pub fn new(
    base: &ForkBase,
    account: &Account,
    prop: U256,
    sponsor_contract_balance: U256,
  ) -> Result<Self, ForkReadError> {
    if prop.is_zero() {
      return Err(ForkReadError::Unsupported(
        "storage-point initialization at a zero conversion ratio",
      ));
    }
    let denominator =
      U256::from(ONE_CFX_IN_DRIP)
        .checked_add(prop)
        .ok_or(ForkReadError::InvalidResponse(
          "storage-point conversion ratio",
        ))?;
    let balance = account.sponsor_info.sponsor_balance_for_collateral;
    let collateral = account.collateral_for_storage;

    // ceil((D + R) / R) guarantees at least one converted drip. Include
    // the builtin's existing balance, which its setter consumes as well.
    let ratio = U512::from(prop);
    let increment = (U512::from(denominator) + ratio - U512::one()) / ratio;
    let required = U512::from(balance) + U512::from(collateral) + increment;
    let total = U256::try_from(required.max(U512::from(sponsor_contract_balance)))
      .map_err(|_| ForkReadError::InvalidResponse("initialization probe funding"))?;
    let value = total - sponsor_contract_balance;
    let uninitialized_balance = total - collateral;
    let increase = uninitialized_balance - balance;
    // Match the upstream setter's U256 intermediates, not just its final quotient.
    let converted = increase
      .checked_mul(prop)
      .ok_or(ForkReadError::InvalidResponse(
        "initialization probe conversion",
      ))?
      / denominator;
    let initialized_balance = uninitialized_balance - converted;

    let target = address_word(account.address().address);
    let sponsor = SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS;
    let mut code = ProbeCode::default();
    code.query(CONTEXT_CONTRACT_ADDRESS, "epochNumber()", &[]);
    code.require_word(U256::from(base.anchor.epoch_height) + U256::one(), b"EPOCH");
    code.query(
      CONTEXT_CONTRACT_ADDRESS,
      "epochHash(uint256)",
      &[U256::from(base.anchor.epoch_height)],
    );
    code.require_word(
      U256::from_big_endian(base.anchor.pivot_hash.as_bytes()),
      b"PIVOT",
    );
    code.query(sponsor, "getSponsorForCollateral(address)", &[target]);
    code.require_word(
      address_word(account.sponsor_info.sponsor_for_collateral),
      b"SPONSOR",
    );
    code.op(0x30); // ADDRESS
    code.push(address_word(account.sponsor_info.sponsor_for_collateral));
    code.op(0x14); // EQ
    code.op(0x15); // ISZERO: require the replacement-sponsor branch.
    code.require(b"CALLER");
    code.query(
      sponsor,
      "getSponsoredBalanceForCollateral(address)",
      &[target],
    );
    code.require_word(balance, b"BALANCE");
    code.push(address_word(sponsor));
    code.op(0x31); // BALANCE
    code.require_word(sponsor_contract_balance, b"FUNDS");
    code.pay(sponsor, "setSponsorForCollateral(address)", &[target]);
    code.query(
      sponsor,
      "getSponsoredBalanceForCollateral(address)",
      &[target],
    );

    // A zero first word prevents the returned creation code from starting
    // with the forbidden 0xef prefix, regardless of the observed balance.
    code.push(U256::from(32));
    code.op(0x52); // MSTORE: observed balance.
    code.store(0, U256::zero());
    code.push(U256::from(64));
    code.push(U256::zero());
    code.op(0xf3); // RETURN

    Ok(Self {
      // cfx_call funds an omitted sender in its private state. Leave gas,
      // gas price and storage limit to the remote call's normal defaults.
      request: TransactionRequest {
        value: Some(value),
        data: Some(code.0.into()),
        ..Default::default()
      },
      uninitialized_balance,
      initialized_balance,
    })
  }

  pub fn request(&self) -> &TransactionRequest {
    &self.request
  }

  pub fn decode(&self, output: &[u8]) -> Result<bool, ForkReadError> {
    if output.len() != 64 || output[..32].iter().any(|byte| *byte != 0) {
      return Err(ForkReadError::InvalidResponse(
        "initialization probe output",
      ));
    }
    let balance = U256::from_big_endian(&output[32..]);
    if balance == self.uninitialized_balance {
      Ok(false)
    } else if balance == self.initialized_balance {
      Ok(true)
    } else {
      Err(ForkReadError::InvalidResponse(
        "initialization probe balance",
      ))
    }
  }
}

pub(super) fn address_word(address: Address) -> U256 {
  U256::from_big_endian(address.as_bytes())
}

/// Encodes the fixed-width arguments used by these builtin queries.
pub(super) fn calldata(signature: &str, arguments: &[U256]) -> Vec<u8> {
  let mut data = Vec::with_capacity(4 + arguments.len() * 32);
  data.extend_from_slice(&keccak(signature.as_bytes()).as_bytes()[..4]);
  for argument in arguments {
    data.extend_from_slice(&argument.to_big_endian());
  }
  data
}

// Only emits the fixed constructor above; this is not a general VM assembler.
#[derive(Default)]
struct ProbeCode(Vec<u8>);

impl ProbeCode {
  fn op(&mut self, opcode: u8) {
    self.0.push(opcode);
  }

  fn push(&mut self, value: U256) {
    let bytes = value.to_big_endian();
    let start = bytes.iter().position(|byte| *byte != 0).unwrap_or(31);
    self.op(0x5f + (32 - start) as u8);
    self.0.extend_from_slice(&bytes[start..]);
  }

  fn store(&mut self, offset: usize, value: U256) {
    self.push(value);
    self.push(offset.into());
    self.op(0x52); // MSTORE
  }

  fn input(&mut self, signature: &str, arguments: &[U256]) -> usize {
    let data = calldata(signature, arguments);
    for (index, chunk) in data.chunks(32).enumerate() {
      let mut word = [0; 32];
      word[..chunk.len()].copy_from_slice(chunk);
      self.store(index * 32, U256::from_big_endian(&word));
    }
    data.len()
  }

  fn query(&mut self, address: Address, signature: &str, arguments: &[U256]) {
    let length = self.input(signature, arguments);
    self.push(32.into());
    self.push(128.into());
    self.push(length.into());
    self.push(U256::zero());
    self.push(address_word(address));
    self.op(0x5a); // GAS
    self.op(0xfa); // STATICCALL
    self.require(b"QUERY");
    self.op(0x3d); // RETURNDATASIZE
    self.require_word(32.into(), b"RETURN");
    self.push(128.into());
    self.op(0x51); // MLOAD
  }

  fn pay(&mut self, address: Address, signature: &str, arguments: &[U256]) {
    let length = self.input(signature, arguments);
    self.push(U256::zero());
    self.push(U256::zero());
    self.push(length.into());
    self.push(U256::zero());
    self.op(0x34); // CALLVALUE
    self.push(address_word(address));
    self.op(0x5a); // GAS
    self.op(0xf1); // CALL
    self.require(b"SPONSOR_SET");
  }

  fn require_word(&mut self, expected: U256, reason: &[u8]) {
    self.push(expected);
    self.op(0x14); // EQ
    self.require(reason);
  }

  fn require(&mut self, reason: &[u8]) {
    self.op(0x61); // PUSH2: jump past the reverting branch on success.
    let offset = self.0.len();
    self.0.extend_from_slice(&[0, 0]);
    self.op(0x57); // JUMPI
    let mut message = [0; 32];
    message[..reason.len()].copy_from_slice(reason);
    self.store(0, U256::from_big_endian(&message));
    self.push(reason.len().into());
    self.push(U256::zero());
    self.op(0xfd); // REVERT
    let target = u16::try_from(self.0.len()).expect("the fixed probe fits a PUSH2 jump");
    self.0[offset..offset + 2].copy_from_slice(&target.to_be_bytes());
    self.op(0x5b); // JUMPDEST
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::test_support::base;
  use cfx_types::AddressSpaceUtil;
  use xcfx_state::account::StoragePointsState;

  fn test_account() -> Account {
    let mut account = Account::new_empty(&Address::from([0x80; 20]).with_native_space());
    account.code_hash = keccak([0x00]);
    account.sponsor_info.sponsor_for_collateral = Address::from([0x11; 20]);
    account.sponsor_info.storage_points = StoragePointsState::Unknown;
    account
  }

  #[test]
  fn ambiguous_overflowing_and_malformed_probe_results_are_errors() {
    let mut account = test_account();
    let ratio: U256 = ONE_CFX_IN_DRIP.into();
    assert!(matches!(
      InitializationProbe::new(&base(), &account, U256::zero(), U256::zero()),
      Err(ForkReadError::Unsupported(_))
    ));
    assert!(matches!(
      InitializationProbe::new(&base(), &account, U256::MAX, U256::zero()),
      Err(ForkReadError::InvalidResponse(_))
    ));
    assert!(matches!(
      InitializationProbe::new(&base(), &account, ratio, U256::MAX),
      Err(ForkReadError::InvalidResponse(_))
    ));
    account.sponsor_info.sponsor_balance_for_collateral = U256::MAX;
    assert!(matches!(
      InitializationProbe::new(&base(), &account, ratio, U256::zero()),
      Err(ForkReadError::InvalidResponse(_))
    ));

    let probe = InitializationProbe::new(&base(), &test_account(), ratio, U256::zero()).unwrap();
    for bytes in [vec![], vec![0; 32], vec![0; 64], vec![1; 64], vec![0; 96]] {
      assert!(probe.decode(&bytes).is_err());
    }
  }
}
