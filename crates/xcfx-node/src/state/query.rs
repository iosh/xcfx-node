//! Read-only field and Native public-state queries over one immutable state version.

use std::sync::Arc;

use cfx_executor::internal_contract::storage_point_prop;
use cfx_parameters::{
  genesis::{genesis_contract_address_four_year, genesis_contract_address_two_year},
  internal_contract_addresses::{
    SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS, SYSTEM_STORAGE_ADDRESS,
  },
  staking::{BLOCKS_PER_YEAR, DRIPS_PER_STORAGE_COLLATERAL_UNIT},
};
use cfx_statedb::global_params::*;
use cfx_types::{Address, AddressSpaceUtil, AddressWithSpace, BigEndianHash, H256, U256, U512};
use primitives::{DepositInfo, VoteStakeInfo};
use xcfx_fork::{
  native_state::{
    AccountInfo, BalanceCheckRequest, BalanceCheckResult, PosEconomics, SponsorInfo,
    StorageCollateralInfo, TokenSupplyInfo, VoteParams,
  },
  service::ForkClient,
  state::{ForkStateVersion, StateKey},
};
use xcfx_state::{
  account::{Account, SponsorInfo as AccountSponsorInfo},
  database::{Database, MptDatabase},
};

use super::{StateError, StateResult, StateVersion, mpt::MptStateCandidate};

impl StateVersion {
  /// Returns all three physical storage roots; an incomplete Fork has no such commitment.
  pub(crate) fn native_storage_root(&self, address: Address) -> Option<primitives::StorageRoot> {
    match self {
      Self::Mpt(version) => Some(version.storage_root(address.with_native_space())),
      Self::Fork(_) => None,
    }
  }

  /// Reads a committed balance without constructing an execution State.
  ///
  /// # Errors
  /// Propagates state decoding and required fixed-base reads.
  pub(crate) fn balance(&self, address: &AddressWithSpace) -> StateResult<U256> {
    match self {
      Self::Mpt(version) => Ok(version.open_database().get_account_balance(address)?),
      Self::Fork(version) => Ok(version.balance(address)?),
    }
  }

  /// Reads the state's nonce without considering the transaction pool.
  ///
  /// # Errors
  /// Propagates state decoding and required fixed-base reads.
  pub(crate) fn native_nonce(&self, address: Address) -> StateResult<U256> {
    match self {
      Self::Mpt(version) => Ok(
        version
          .open_database()
          .get_account(&address.with_native_space())?
          .map_or(U256::zero(), |account| account.nonce),
      ),
      Self::Fork(version) => Ok(version.native_nonce(address)?),
    }
  }

  /// Reads code bytes without requiring remote collateral-owner metadata.
  ///
  /// # Errors
  /// Propagates state decoding, remote reads, and a remote code-hash mismatch.
  pub(crate) fn native_code(&self, address: Address) -> StateResult<Arc<Vec<u8>>> {
    match self {
      Self::Mpt(version) => {
        let database = version.open_database();
        let address = address.with_native_space();
        let Some(account) = database.get_account(&address)? else {
          return Ok(Arc::default());
        };
        Ok(
          database
            .get_code(&address, &account.code_hash)?
            .map(|code| code.code().clone())
            .unwrap_or_default(),
        )
      }
      Self::Fork(version) => Ok(version.native_code(address)?),
    }
  }

  /// Preserves storage-entry absence, including local deletion and range clears.
  ///
  /// # Errors
  /// Propagates state decoding and required fixed-base reads.
  pub(crate) fn native_storage(
    &self,
    address: Address,
    position: H256,
  ) -> StateResult<Option<H256>> {
    match self {
      Self::Mpt(version) => Ok(
        version
          .open_database()
          .get_storage_entry(&address.with_native_space(), position.as_bytes())?
          .map(|entry| H256::from_uint(&entry.value())),
      ),
      Self::Fork(version) => Ok(version.native_storage_slot(address, position)?),
    }
  }

  pub(crate) fn native_reader(&self) -> NativeStateReader<'_> {
    let backend = match self {
      Self::Mpt(version) => ReaderBackend::Mpt(version.open_database()),
      Self::Fork(version) => ReaderBackend::Fork(version),
    };

    NativeStateReader { backend }
  }
}

enum ReaderBackend<'a> {
  Mpt(MptDatabase<MptStateCandidate>),
  Fork(&'a ForkStateVersion),
}

/// Read-only Native public-field access over one immutable state version.
pub(crate) struct NativeStateReader<'a> {
  backend: ReaderBackend<'a>,
}

fn corrupt_state_error(message: &'static str) -> StateError {
  StateError::Backend(cfx_statedb::Error::Msg(message.into()))
}

impl NativeStateReader<'_> {
  /// Returns the base client only when the account is inherited and absent from
  /// the read cache and offline seed. Cached/seeded accounts fall through to
  /// `account_record` with zero remote RPCs.
  fn uncached_inherited_account_client(
    &self,
    address: Address,
  ) -> StateResult<Option<&ForkClient>> {
    match &self.backend {
      ReaderBackend::Fork(version) if version.inherits_native_account(address) => {
        let client = version.client();
        if client
          .cached_state_value(&StateKey::Account(address.with_native_space()))?
          .is_some()
        {
          return Ok(None);
        }
        Ok(Some(client))
      }
      _ => Ok(None),
    }
  }

  fn account_record(&self, address: Address) -> StateResult<Option<Account>> {
    match &self.backend {
      ReaderBackend::Mpt(database) => Ok(database.get_account(&address.with_native_space())?),
      ReaderBackend::Fork(version) => Ok(version.native_account(address)?),
    }
  }

  fn balance(&self, address: Address) -> StateResult<U256> {
    match &self.backend {
      ReaderBackend::Mpt(database) => {
        Ok(database.get_account_balance(&address.with_native_space())?)
      }
      ReaderBackend::Fork(version) => Ok(version.balance(&address.with_native_space())?),
    }
  }

  fn global_parameter<K: GlobalParamKey>(&self) -> StateResult<U256> {
    match &self.backend {
      ReaderBackend::Mpt(database) => Ok(
        database
          .get_global_param(K::STORAGE_KEY)?
          .unwrap_or_default(),
      ),
      ReaderBackend::Fork(version) => Ok(version.global_parameter::<K>()?),
    }
  }

  fn storage(&self, address: Address, key: &[u8]) -> StateResult<U256> {
    match &self.backend {
      ReaderBackend::Mpt(database) => Ok(
        database
          .get_storage_entry(&address.with_native_space(), key)?
          .map_or(U256::zero(), |entry| entry.value()),
      ),
      ReaderBackend::Fork(version) => Ok(version.native_internal_storage(address, key)?),
    }
  }

  pub(crate) fn admin(&self, address: Address) -> StateResult<Option<Address>> {
    if let Some(client) = self.uncached_inherited_account_client(address)? {
      return Ok(client.core_admin_at(address, client.base().anchor.epoch_height)?);
    }

    Ok(self.account_record(address)?.map(|account| account.admin))
  }

  pub(crate) fn sponsor_info(&self, address: Address) -> StateResult<SponsorInfo> {
    if let Some(client) = self.uncached_inherited_account_client(address)? {
      return Ok(client.core_sponsor_info_at(address, client.base().anchor.epoch_height)?);
    }

    let sponsor = self
      .account_record(address)?
      .map(|account| account.sponsor_info)
      .unwrap_or_default();
    let drips_per_storage_unit = *DRIPS_PER_STORAGE_COLLATERAL_UNIT;

    Ok(SponsorInfo {
      sponsor_for_gas: sponsor.sponsor_for_gas,
      sponsor_for_collateral: sponsor.sponsor_for_collateral,
      sponsor_gas_bound: sponsor.sponsor_gas_bound,
      sponsor_balance_for_gas: sponsor.sponsor_balance_for_gas,
      sponsor_balance_for_collateral: sponsor.sponsor_balance_for_collateral,
      available_storage_points: sponsor.storage_points.unused() / drips_per_storage_unit,
      used_storage_points: sponsor.storage_points.used() / drips_per_storage_unit,
    })
  }

  pub(crate) fn staking_balance(&self, address: Address) -> StateResult<U256> {
    if let Some(client) = self.uncached_inherited_account_client(address)? {
      return Ok(client.core_staking_balance_at(address, client.base().anchor.epoch_height)?);
    }

    Ok(
      self
        .account_record(address)?
        .map_or(U256::zero(), |account| account.staking_balance),
    )
  }

  pub(crate) fn collateral_for_storage(&self, address: Address) -> StateResult<U256> {
    if let Some(client) = self.uncached_inherited_account_client(address)? {
      return Ok(
        client.core_collateral_for_storage_at(address, client.base().anchor.epoch_height)?,
      );
    }

    Ok(
      self
        .account_record(address)?
        .map_or(U256::zero(), |account| account.collateral_for_storage),
    )
  }

  pub(crate) fn account(&self, address: Address) -> StateResult<AccountInfo> {
    if let Some(client) = self.uncached_inherited_account_client(address)? {
      return Ok(client.core_account_at(address, client.base().anchor.epoch_height)?);
    }

    let account = self
      .account_record(address)?
      .unwrap_or_else(|| Account::new_empty(&address.with_native_space()));

    // Fork import splits one bounded public total into token collateral and
    // used points. Local transitions preserve the same account invariant; return
    // a backend error instead of panicking on corrupted persisted state.
    let collateral_for_storage = account
      .collateral_for_storage
      .checked_add(account.sponsor_info.storage_points.used())
      .ok_or_else(|| corrupt_state_error("account collateral exceeds U256"))?;

    Ok(AccountInfo {
      address,
      balance: account.balance,
      nonce: account.nonce,
      code_hash: account.code_hash,
      staking_balance: account.staking_balance,
      collateral_for_storage,
      accumulated_interest_return: account.accumulated_interest_return,
      admin: account.admin,
    })
  }

  pub(crate) fn deposit_list(&self, address: Address) -> StateResult<Vec<DepositInfo>> {
    let deposits = match &self.backend {
      ReaderBackend::Mpt(database) => database.get_deposit_list(&address.with_native_space())?,
      ReaderBackend::Fork(version) => version.deposit_list(address)?,
    };

    Ok(deposits.unwrap_or_default().0)
  }

  pub(crate) fn vote_list(&self, address: Address) -> StateResult<Vec<VoteStakeInfo>> {
    let votes = match &self.backend {
      ReaderBackend::Mpt(database) => database.get_vote_list(&address.with_native_space())?,
      ReaderBackend::Fork(version) => version.vote_list(address)?,
    };

    Ok(votes.unwrap_or_default().0)
  }

  pub(crate) fn interest_rate(&self) -> StateResult<U256> {
    self.global_parameter::<InterestRate>()
  }

  pub(crate) fn accumulated_interest_rate(&self) -> StateResult<U256> {
    self.global_parameter::<AccumulateInterestRate>()
  }

  pub(crate) fn fee_burnt(&self) -> StateResult<U256> {
    self.global_parameter::<TotalBurnt1559>()
  }

  pub(crate) fn pos_economics(&self) -> StateResult<PosEconomics> {
    let last_distribute_block = u64::try_from(self.global_parameter::<LastDistributeBlock>()?)
      .map_err(|_| corrupt_state_error("PoS distribution block exceeds u64"))?;

    Ok(PosEconomics {
      total_pos_staking_tokens: self.global_parameter::<TotalPosStaking>()?,
      distributable_pos_interest: self.global_parameter::<DistributablePoSInterest>()?,
      last_distribute_block,
    })
  }

  pub(crate) fn supply_info(&self) -> StateResult<TokenSupplyInfo> {
    let total_issued = self.global_parameter::<TotalIssued>()?;
    let two_year_locked = self.balance(genesis_contract_address_two_year().address)?;
    let four_year_locked = self.balance(genesis_contract_address_four_year().address)?;

    let total_circulating = total_issued
      .checked_sub(two_year_locked)
      .and_then(|remaining| remaining.checked_sub(four_year_locked))
      .ok_or_else(|| corrupt_state_error("locked supply exceeds total issuance"))?;

    Ok(TokenSupplyInfo {
      total_circulating,
      total_issued,
      total_staking: self.global_parameter::<TotalStaking>()?,
      total_collateral: self.global_parameter::<TotalStorage>()?,
      total_espace_tokens: self.global_parameter::<TotalEvmToken>()?,
    })
  }

  pub(crate) fn collateral_info(&self) -> StateResult<StorageCollateralInfo> {
    let drips_per_storage_unit = *DRIPS_PER_STORAGE_COLLATERAL_UNIT;

    Ok(StorageCollateralInfo {
      total_storage_tokens: self.global_parameter::<TotalStorage>()?,
      converted_storage_points: self.global_parameter::<ConvertedStoragePoints>()?
        / drips_per_storage_unit,
      used_storage_points: self.global_parameter::<UsedStoragePoints>()? / drips_per_storage_unit,
    })
  }

  pub(crate) fn vote_params(&self) -> StateResult<VoteParams> {
    Ok(VoteParams {
      pow_base_reward: self.global_parameter::<PowBaseReward>()?,
      interest_rate: self.global_parameter::<InterestRate>()? / U256::from(BLOCKS_PER_YEAR),
      storage_point_prop: self.storage(SYSTEM_STORAGE_ADDRESS, &storage_point_prop())?,
      base_fee_share_prop: self.global_parameter::<BaseFeeProp>()?,
    })
  }

  fn is_whitelisted(&self, contract: Address, account: Address) -> StateResult<bool> {
    // A whitelist key concatenates the contract and user addresses; a zero
    // user grants access to every account.
    let mut key = [0; 40];
    key[..20].copy_from_slice(contract.as_bytes());

    if !self
      .storage(SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS, &key)?
      .is_zero()
    {
      return Ok(true);
    }

    key[20..].copy_from_slice(account.as_bytes());
    Ok(
      !self
        .storage(SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS, &key)?
        .is_zero(),
    )
  }

  pub(crate) fn check_balance(
    &self,
    request: BalanceCheckRequest,
  ) -> StateResult<BalanceCheckResult> {
    let balance = self.balance(request.account)?;
    let sponsor = self
      .account_record(request.contract)?
      .map(|account| account.sponsor_info)
      .unwrap_or_default();
    let is_whitelisted = self.is_whitelisted(request.contract, request.account)?;

    Ok(check_transaction_balance(
      request,
      balance,
      &sponsor,
      is_whitelisted,
    ))
  }
}

fn check_transaction_balance(
  request: BalanceCheckRequest,
  balance: U256,
  sponsor: &AccountSponsorInfo,
  is_whitelisted: bool,
) -> BalanceCheckResult {
  let gas_cost = request.gas_limit.full_mul(request.gas_price);
  let storage_cost = U256::from(request.storage_limit).full_mul(*DRIPS_PER_STORAGE_COLLATERAL_UNIT);

  let will_pay_tx_fee = !is_whitelisted
    || sponsor.sponsor_for_gas.is_zero()
    || gas_cost > U512::from(sponsor.sponsor_gas_bound)
    || gas_cost > U512::from(sponsor.sponsor_balance_for_gas);

  let collateral_balance = U512::from(sponsor.sponsor_balance_for_collateral)
    + U512::from(sponsor.storage_points.unused());
  let will_pay_collateral = !is_whitelisted
    || sponsor.sponsor_for_collateral.is_zero()
    || storage_cost > collateral_balance;

  let required_balance = match (will_pay_tx_fee, will_pay_collateral) {
    (false, false) => U512::zero(),
    (true, false) => gas_cost,
    (false, true) => storage_cost,
    (true, true) => gas_cost + storage_cost,
  };

  BalanceCheckResult {
    will_pay_tx_fee,
    will_pay_collateral,
    is_balance_enough: U512::from(balance) >= required_balance,
  }
}
