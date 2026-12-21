//! Fixed-base state reads (accounts, code, storage, sponsor whitelist, CIP-107 probes, globals).

use std::sync::Arc;

use cfx_parameters::{
  internal_contract_addresses::{
    SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS, SYSTEM_STORAGE_ADDRESS,
  },
  staking::DRIPS_PER_STORAGE_COLLATERAL_UNIT,
};
use cfx_rpc_cfx_types::TransactionRequest;
use cfx_statedb::global_params::*;
use cfx_types::{Address, AddressSpaceUtil, AddressUtil, AddressWithSpace, H256, Space, U256};
use keccak_hash::{KECCAK_EMPTY, keccak};
use primitives::{DepositList, VoteStakeList, account::StoragePoints};
use xcfx_rpc_client::EpochOrPivot;
use xcfx_state::{
  account::{Account, SponsorInfo, StoragePointsState},
  database::{CodeEntry, StorageEntry},
};

use crate::{
  service::{
    ForkReadError,
    storage_points::{InitializationProbe, address_word, calldata},
  },
  state::{StateKey, StateValue},
};

use super::{ForkRpc, RemoteReader};

/// Result of a remote state-value read, optionally carrying side-loaded entries
/// (such as eSpace bytecode fetched while assembling an account record) for cache backfill.
pub(in crate::service) struct FetchedStateValue {
  pub(in crate::service) value: Option<StateValue>,
  pub(in crate::service) backfill_code: Option<(StateKey, StateValue)>,
}

/// Result of a CIP-107 initialization check, optionally carrying the Core account
/// fetched when the cache did not already hold it.
pub(in crate::service) struct FetchedStoragePointsInitialization {
  pub(in crate::service) initialized: bool,
  pub(in crate::service) fetched_account: Option<Option<StateValue>>,
}

impl FetchedStateValue {
  fn plain(value: Option<StateValue>) -> Self {
    Self {
      value,
      backfill_code: None,
    }
  }
}

impl ForkRpc {
  /// Required initial state, read concurrently before the service starts and retained by
  /// the initial state version.
  pub async fn global_parameters(&self) -> Result<[U256; TOTAL_GLOBAL_PARAMS], ForkReadError> {
    self.validate_base_if_unfinalized().await?;
    let core = self.rpc.core();
    let (interest, accumulated, supply, pos, vote, burnt, collateral) = tokio::try_join!(
      core.cfx_get_interest_rate(self.base_epoch()),
      core.cfx_get_accumulate_interest_rate(self.base_epoch()),
      core.cfx_get_supply_info(self.base_epoch()),
      core.cfx_get_pos_economics(self.base_epoch()),
      core.cfx_get_params_from_vote(self.base_epoch()),
      core.cfx_get_fee_burnt(self.base_epoch()),
      core.cfx_get_collateral_info(self.base_epoch()),
    )?;
    if collateral.total_storage_tokens != supply.total_collateral {
      return Err(ForkReadError::InvalidResponse("global storage collateral"));
    }
    let mut values = [U256::zero(); TOTAL_GLOBAL_PARAMS];
    values[InterestRate::ID] = interest;
    values[AccumulateInterestRate::ID] = accumulated;
    values[TotalIssued::ID] = supply.total_issued;
    values[TotalStaking::ID] = supply.total_staking;
    values[TotalStorage::ID] = supply.total_collateral;
    values[TotalEvmToken::ID] = supply.total_espace_tokens;
    values[UsedStoragePoints::ID] = points_upper_bound(collateral.used_storage_points)?;
    values[ConvertedStoragePoints::ID] = points_upper_bound(collateral.converted_storage_points)?;
    values[TotalPosStaking::ID] = pos.total_pos_staking_tokens;
    values[DistributablePoSInterest::ID] = pos.distributable_pos_interest;
    values[LastDistributeBlock::ID] = pos.last_distribute_block.as_u64().into();
    values[PowBaseReward::ID] = vote.pow_base_reward;
    values[TotalBurnt1559::ID] = burnt;
    values[BaseFeeProp::ID] = vote.base_fee_share_prop;
    self.validate_base_if_unfinalized().await?;
    Ok(values)
  }
}

impl RemoteReader {
  pub(in crate::service) async fn balance(
    &self,
    address: AddressWithSpace,
  ) -> Result<U256, ForkReadError> {
    self.validate_base_if_unfinalized().await?;
    let value = match address.space {
      Space::Native => {
        self
          .rpc
          .core()
          .cfx_get_balance(
            self.core_address(address.address),
            EpochOrPivot::pivot(self.base.anchor.pivot_hash),
          )
          .await?
      }
      Space::Ethereum => {
        self
          .rpc
          .espace()
          .eth_get_balance(address.address, self.base_espace_block())
          .await?
      }
    };
    self.validate_base_if_unfinalized().await?;
    Ok(value)
  }

  /// Reads one fixed-base state value, consistently applying the base-validation policy
  /// to both Core and eSpace.
  pub(in crate::service) async fn state_value(
    &self,
    key: StateKey,
  ) -> Result<FetchedStateValue, ForkReadError> {
    self.validate_base_if_unfinalized().await?;
    let fetched = match key {
      StateKey::Account(address) => self.account(address).await?,
      StateKey::Code { address, hash } => FetchedStateValue::plain(self.code(address, hash).await?),
      StateKey::Storage { address, slot } => {
        FetchedStateValue::plain(self.storage(address, slot).await?)
      }
      StateKey::SponsorWhitelist { contract, user } => {
        FetchedStateValue::plain(self.sponsor_whitelist(contract, user).await?)
      }
      StateKey::DepositList(address) => {
        let entries = self
          .rpc
          .core()
          .cfx_get_deposit_list(self.core_address(address), self.base_epoch())
          .await?;
        FetchedStateValue::plain(
          (!entries.is_empty()).then(|| StateValue::DepositList(Arc::new(DepositList(entries)))),
        )
      }
      StateKey::VoteList(address) => {
        let entries = self
          .rpc
          .core()
          .cfx_get_vote_list(self.core_address(address), self.base_epoch())
          .await?;
        FetchedStateValue::plain(
          (!entries.is_empty()).then(|| StateValue::VoteList(Arc::new(VoteStakeList(entries)))),
        )
      }
    };
    self.validate_base_if_unfinalized().await?;
    Ok(fetched)
  }

  /// Resolves only the inherited flag; it never returns replacement account amounts.
  pub(in crate::service) async fn storage_points_initialized(
    &self,
    address: Address,
    cached_account: Option<Arc<Account>>,
  ) -> Result<FetchedStoragePointsInitialization, ForkReadError> {
    self.validate_base_if_unfinalized().await?;
    let (account, fetched_account) = match cached_account {
      Some(account) => (Some(account), None),
      None => {
        let value = self.account(address.with_native_space()).await?.value;
        let account = match &value {
          Some(StateValue::Account(account)) => Some(Arc::clone(account)),
          None => None,
          Some(_) => unreachable!("an account read must return account data"),
        };
        (account, Some(value))
      }
    };
    let initialized = match account {
      None => false,
      Some(account) => match account.sponsor_info.storage_points.initialization() {
        Some(initialized) => initialized,
        None => {
          let (params, sponsor_balance) = tokio::try_join!(
            self.rpc.core().cfx_get_params_from_vote(self.base_epoch()),
            self.rpc.core().cfx_get_balance(
              self.core_address(SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS),
              EpochOrPivot::pivot(self.base.anchor.pivot_hash),
            ),
          )?;
          let probe = InitializationProbe::new(
            &self.base,
            &account,
            params.storage_point_prop,
            sponsor_balance,
          )?;
          let output = self
            .rpc
            .core()
            .cfx_call(
              probe.request(),
              EpochOrPivot::pivot(self.base.anchor.pivot_hash),
            )
            .await?
            .into_vec();
          probe.decode(&output)?
        }
      },
    };
    self.validate_base_if_unfinalized().await?;
    Ok(FetchedStoragePointsInitialization {
      initialized,
      fetched_account,
    })
  }

  async fn sponsor_whitelist(
    &self,
    contract: Address,
    user: Address,
  ) -> Result<Option<StateValue>, ForkReadError> {
    let all = self
      .whitelist_query("isAllWhitelisted(address)", &[address_word(contract)])
      .await?;
    let present = if user.is_zero() {
      all
    } else if all {
      return Ok(Some(StateValue::HiddenWhitelistEntry));
    } else {
      self
        .whitelist_query(
          "isWhitelisted(address,address)",
          &[address_word(contract), address_word(user)],
        )
        .await?
    };
    Ok(
      present.then_some(StateValue::Storage(StorageEntry::with_unknown_owner(
        U256::one(),
      ))),
    )
  }

  async fn whitelist_query(
    &self,
    signature: &str,
    arguments: &[U256],
  ) -> Result<bool, ForkReadError> {
    let request = TransactionRequest {
      to: Some(self.core_address(SPONSOR_WHITELIST_CONTROL_CONTRACT_ADDRESS)),
      data: Some(calldata(signature, arguments).into()),
      ..Default::default()
    };
    let output = self
      .rpc
      .core()
      .cfx_call(&request, EpochOrPivot::pivot(self.base.anchor.pivot_hash))
      .await?
      .into_vec();
    if output.len() != 32 || output[..31].iter().any(|byte| *byte != 0) || output[31] > 1 {
      return Err(ForkReadError::InvalidResponse(
        "sponsor whitelist ABI result",
      ));
    }
    Ok(output[31] == 1)
  }

  async fn account(&self, address: AddressWithSpace) -> Result<FetchedStateValue, ForkReadError> {
    let mut account = Account::new_empty(&address);
    if address.space == Space::Ethereum {
      let espace = self.rpc.espace();
      let block = self.base_espace_block();
      let (balance, nonce, code) = tokio::try_join!(
        espace.eth_get_balance(address.address, block),
        espace.eth_get_transaction_count(address.address, block),
        espace.eth_get_code(address.address, block),
      )?;
      let code = code.0;
      if balance.is_zero() && nonce.is_zero() && code.is_empty() {
        return Ok(FetchedStateValue::plain(None));
      }
      let code_hash = keccak(&code);
      account.balance = balance;
      account.nonce = nonce;
      account.code_hash = code_hash;
      let backfill_code = (!code.is_empty()).then(|| {
        (
          StateKey::Code {
            address,
            hash: code_hash,
          },
          StateValue::Code(CodeEntry::new(Arc::new(code), Address::zero())),
        )
      });
      return Ok(FetchedStateValue {
        value: Some(StateValue::Account(Arc::new(account))),
        backfill_code,
      });
    }

    let core = self.rpc.core();
    let rpc_address = self.core_address(address.address);
    let admin = core
      .cfx_get_admin(rpc_address.clone(), self.base_epoch())
      .await?;
    let Some(admin) = admin else {
      return Ok(FetchedStateValue::plain(None));
    };

    let is_contract_addr = address.address.is_contract_address();
    let (remote, collateral, maybe_sponsor) = if is_contract_addr {
      let (remote, collateral, sponsor) = tokio::try_join!(
        core.cfx_get_account(rpc_address.clone(), self.base_epoch()),
        core.cfx_get_collateral_for_storage(rpc_address.clone(), self.base_epoch()),
        core.cfx_get_sponsor_info(rpc_address.clone(), self.base_epoch()),
      )?;
      (remote, collateral, Some(sponsor))
    } else {
      let (remote, collateral) = tokio::try_join!(
        core.cfx_get_account(rpc_address.clone(), self.base_epoch()),
        core.cfx_get_collateral_for_storage(rpc_address.clone(), self.base_epoch()),
      )?;
      (remote, collateral, None)
    };

    if remote.address.hex_address != address.address
      || remote.admin.hex_address != admin.hex_address
    {
      return Err(ForkReadError::InvalidResponse(
        "Core account identity or admin",
      ));
    }
    let used_points = remote
      .collateral_for_storage
      .checked_sub(collateral)
      .ok_or(ForkReadError::InvalidResponse(
        "account collateral is below token collateral",
      ))?;
    account.balance = remote.balance;
    account.nonce = remote.nonce;
    account.code_hash = remote.code_hash;
    account.staking_balance = remote.staking_balance;
    account.collateral_for_storage = collateral;
    account.accumulated_interest_return = remote.accumulated_interest_return;
    account.admin = admin.hex_address;

    let has_code = account.code_hash != KECCAK_EMPTY && !account.code_hash.is_zero();
    if is_contract_addr || has_code {
      let sponsor = match maybe_sponsor {
        Some(sponsor) => sponsor,
        None => {
          core
            .cfx_get_sponsor_info(rpc_address, self.base_epoch())
            .await?
        }
      };
      let unit = *DRIPS_PER_STORAGE_COLLATERAL_UNIT;
      if sponsor.used_storage_points != used_points / unit {
        return Err(ForkReadError::InvalidResponse(
          "account used storage points",
        ));
      }
      let unused = sponsor
        .available_storage_points
        .checked_mul(unit)
        .ok_or(ForkReadError::InvalidResponse("available storage points"))?;
      let storage_points = if unused.is_zero() && used_points.is_zero() {
        StoragePointsState::Unknown
      } else {
        StoragePointsState::Initialized(StoragePoints {
          unused,
          used: used_points,
        })
      };
      account.sponsor_info = SponsorInfo {
        sponsor_for_gas: sponsor.sponsor_for_gas.hex_address,
        sponsor_for_collateral: sponsor.sponsor_for_collateral.hex_address,
        sponsor_gas_bound: sponsor.sponsor_gas_bound,
        sponsor_balance_for_gas: sponsor.sponsor_balance_for_gas,
        sponsor_balance_for_collateral: sponsor.sponsor_balance_for_collateral,
        // Spendable points use the RPC lower bound; never add global compensation.
        storage_points,
      };
    } else if !used_points.is_zero() {
      return Err(ForkReadError::InvalidResponse(
        "storage points on a basic Core account",
      ));
    }
    Ok(FetchedStateValue::plain(Some(StateValue::Account(
      Arc::new(account),
    ))))
  }

  async fn code_bytes(&self, address: AddressWithSpace) -> Result<Vec<u8>, ForkReadError> {
    match address.space {
      Space::Native => Ok(
        self
          .rpc
          .core()
          .cfx_get_code(
            self.core_address(address.address),
            EpochOrPivot::pivot(self.base.anchor.pivot_hash),
          )
          .await?
          .into_vec(),
      ),
      Space::Ethereum => Ok(
        self
          .rpc
          .espace()
          .eth_get_code(address.address, self.base_espace_block())
          .await?
          .0,
      ),
    }
  }

  async fn code(
    &self,
    address: AddressWithSpace,
    hash: H256,
  ) -> Result<Option<StateValue>, ForkReadError> {
    let code = self.code_bytes(address).await?;
    if keccak(&code) != hash {
      return Err(ForkReadError::InvalidResponse(
        "code hash does not match requested record",
      ));
    }
    if code.is_empty() {
      return Ok(None);
    }
    let code = Arc::new(code);
    let entry = match address.space {
      Space::Native => CodeEntry::with_unknown_owner(code),
      Space::Ethereum => CodeEntry::new(code, Address::zero()),
    };
    Ok(Some(StateValue::Code(entry)))
  }

  async fn storage(
    &self,
    address: AddressWithSpace,
    slot: H256,
  ) -> Result<Option<StateValue>, ForkReadError> {
    let slot_number = U256::from_big_endian(slot.as_bytes());
    let value = match address.space {
      Space::Native => self
        .rpc
        .core()
        .cfx_get_storage_at(
          self.core_address(address.address),
          slot_number,
          EpochOrPivot::pivot(self.base.anchor.pivot_hash),
        )
        .await?
        .unwrap_or_default(),
      Space::Ethereum => {
        self
          .rpc
          .espace()
          .eth_get_storage_at(address.address, slot_number, self.base_espace_block())
          .await?
      }
    };
    if value.is_zero() {
      return Ok(None);
    }
    let value = U256::from_big_endian(value.as_bytes());
    let entry = if address.space == Space::Native && address.address != SYSTEM_STORAGE_ADDRESS {
      StorageEntry::with_unknown_owner(value)
    } else {
      StorageEntry::new(value, None)
    };
    Ok(Some(StateValue::Storage(entry)))
  }
}

fn points_upper_bound(points: U256) -> Result<U256, ForkReadError> {
  let unit = *DRIPS_PER_STORAGE_COLLATERAL_UNIT;
  let lower = points
    .checked_mul(unit)
    .ok_or(ForkReadError::InvalidResponse("global storage points"))?;
  Ok(lower.checked_add(unit - U256::one()).unwrap_or(U256::MAX))
}
