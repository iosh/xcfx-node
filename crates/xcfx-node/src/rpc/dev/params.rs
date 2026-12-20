use cfx_addr::Network;
use cfx_rpc_cfx_types::{
  Bytes, RpcAddress,
  address::{UnexpectedRpcAddressNetwork, check_rpc_address_network},
};
use cfx_types::{Address, AddressSpaceUtil, AddressWithSpace, H256, U256};
use reqwest::Url;
use serde::{
  Deserialize, Deserializer,
  de::{self, DeserializeOwned},
};
use serde_json::value::RawValue;

use super::super::{core::CoreTransactionRequest, espace::EspaceTransactionRequest};
use crate::{node::ResetForkRequest, runtime::BlockTransactionInput};
use xcfx_fork::base::ForkEpoch;

pub(in crate::rpc) enum AccountAddress {
  Native(RpcAddress),
  Ethereum(Address),
}

impl From<RpcAddress> for AccountAddress {
  fn from(address: RpcAddress) -> Self {
    Self::Native(address)
  }
}

impl From<Address> for AccountAddress {
  fn from(address: Address) -> Self {
    Self::Ethereum(address)
  }
}

impl AccountAddress {
  pub(super) fn into_address_with_space(
    self,
    expected: &Network,
  ) -> Result<AddressWithSpace, UnexpectedRpcAddressNetwork> {
    match self {
      Self::Native(address) => {
        check_rpc_address_network(Some(address.network), expected)?;
        Ok(address.hex_address.with_native_space())
      }
      Self::Ethereum(address) => Ok(address.with_evm_space()),
    }
  }

  pub(super) fn into_address(
    self,
    expected: &Network,
  ) -> Result<Address, UnexpectedRpcAddressNetwork> {
    match self {
      Self::Native(address) => {
        check_rpc_address_network(Some(address.network), expected)?;
        Ok(address.hex_address)
      }
      Self::Ethereum(address) => Ok(address),
    }
  }
}

pub(in crate::rpc) enum TransactionInput {
  Raw(Vec<u8>),
  Native(CoreTransactionRequest),
  Ethereum(EspaceTransactionRequest),
}

impl TransactionInput {
  pub(super) fn into_block_input(
    self,
    expected: &Network,
  ) -> Result<BlockTransactionInput, UnexpectedRpcAddressNetwork> {
    match self {
      Self::Raw(raw) => Ok(BlockTransactionInput::Raw(raw)),
      Self::Native(request) => request
        .into_request(expected)
        .map(|request| BlockTransactionInput::Request(Box::new(request))),
      Self::Ethereum(request) => Ok(BlockTransactionInput::Request(Box::new(request.into()))),
    }
  }
}

/// Decode directly from the retained JSON text so nested wide quantities do not
/// pass through Serde's untagged intermediate representation.
pub(in crate::rpc) enum BlockTransaction<T> {
  Raw(Bytes),
  Request(T),
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for BlockTransaction<T> {
  fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    let raw = Box::<RawValue>::deserialize(deserializer)?;
    match raw.get().as_bytes().first() {
      Some(b'"') => serde_json::from_str(raw.get())
        .map(Self::Raw)
        .map_err(de::Error::custom),
      Some(b'{') => serde_json::from_str(raw.get())
        .map(Self::Request)
        .map_err(de::Error::custom),
      _ => Err(de::Error::custom(
        "expected raw transaction bytes or a transaction request",
      )),
    }
  }
}

impl<T: Into<TransactionInput>> BlockTransaction<T> {
  pub(super) fn into_input(self) -> TransactionInput {
    match self {
      Self::Raw(raw) => TransactionInput::Raw(raw.into_vec()),
      Self::Request(request) => request.into(),
    }
  }
}

impl From<CoreTransactionRequest> for TransactionInput {
  fn from(request: CoreTransactionRequest) -> Self {
    Self::Native(request)
  }
}

impl From<EspaceTransactionRequest> for TransactionInput {
  fn from(request: EspaceTransactionRequest) -> Self {
    Self::Ethereum(request)
  }
}

#[derive(Deserialize)]
#[serde(
  rename_all = "camelCase",
  deny_unknown_fields,
  bound(deserialize = "T: DeserializeOwned")
)]
pub(in crate::rpc) struct CreateBlockParams<T> {
  pub(super) parent: H256,
  #[serde(default)]
  pub(super) referees: Vec<H256>,
  #[serde(default)]
  pub(super) transactions: Vec<BlockTransaction<T>>,
  pub(super) timestamp: Option<NumericU64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(in crate::rpc) struct ResetOptions {
  pub(super) forking: Option<ResetForkOptions>,
}

#[derive(Deserialize)]
#[serde(try_from = "RawResetForkOptions")]
pub(in crate::rpc) struct ResetForkOptions(pub(super) ResetForkRequest);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawResetForkOptions {
  core_url: Option<String>,
  espace_url: Option<String>,
  epoch_number: Option<NumericU64>,
  block_number: Option<NumericU64>,
}

impl TryFrom<RawResetForkOptions> for ResetForkOptions {
  type Error = &'static str;

  fn try_from(raw: RawResetForkOptions) -> Result<Self, Self::Error> {
    let endpoints = match (raw.core_url, raw.espace_url) {
      (Some(core_url), Some(espace_url)) => Some((
        parse_http_url(&core_url).ok_or("coreUrl must be a valid HTTP or HTTPS URL")?,
        parse_http_url(&espace_url).ok_or("espaceUrl must be a valid HTTP or HTTPS URL")?,
      )),
      (None, None) => None,
      _ => return Err("both coreUrl and espaceUrl must be provided together"),
    };

    let epoch = match (raw.epoch_number, raw.block_number) {
      (Some(_), Some(_)) => return Err("epochNumber and blockNumber cannot both be specified"),
      (Some(epoch), None) | (None, Some(epoch)) => ForkEpoch::Number(epoch.0),
      (None, None) => ForkEpoch::LatestState,
    };

    Ok(Self(ResetForkRequest { endpoints, epoch }))
  }
}

fn parse_http_url(value: &str) -> Option<Url> {
  let url = Url::parse(value).ok()?;
  if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() {
    Some(url)
  } else {
    None
  }
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(in crate::rpc) enum EvmMineInput {
  Options {
    timestamp: Option<NumericU64>,
    blocks: Option<NumericU64>,
  },
  Timestamp(NumericU64),
}

/// Development controls accept JSON integers and hex/decimal strings, without truncation.
pub(in crate::rpc) struct NumericU64(pub(super) u64);

impl<'de> Deserialize<'de> for NumericU64 {
  fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Input {
      Integer(u64),
      String(String),
    }
    match Input::deserialize(deserializer)? {
      Input::Integer(value) => Ok(Self(value)),
      Input::String(value) => {
        let (digits, radix) = unsigned_digits(&value).map_err(de::Error::custom)?;
        u64::from_str_radix(digits, radix)
          .map(Self)
          .map_err(|_| de::Error::custom("quantity exceeds u64"))
      }
    }
  }
}

pub(in crate::rpc) struct NumericU256(pub(super) U256);

impl<'de> Deserialize<'de> for NumericU256 {
  fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    // Preserve JSON integer digits instead of passing wide values through a float.
    let raw = Box::<RawValue>::deserialize(deserializer)?;
    let value = if raw.get().starts_with('"') {
      serde_json::from_str::<String>(raw.get()).map_err(de::Error::custom)?
    } else {
      raw.get().to_owned()
    };
    let (digits, radix) = unsigned_digits(&value).map_err(de::Error::custom)?;
    U256::from_str_radix(digits, radix)
      .map(Self)
      .map_err(|_| de::Error::custom("quantity exceeds U256"))
  }
}

fn unsigned_digits(value: &str) -> Result<(&str, u32), &'static str> {
  let (digits, radix) = value
    .strip_prefix("0x")
    .map_or((value, 10), |digits| (digits, 16));
  if digits.is_empty()
    || !digits.bytes().all(|byte| {
      if radix == 16 {
        byte.is_ascii_hexdigit()
      } else {
        byte.is_ascii_digit()
      }
    })
  {
    return Err("expected an unsigned quantity");
  }
  Ok((digits, radix))
}
