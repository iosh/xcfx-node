use cfx_rpc_cfx_types::Bytes;
use cfx_types::{H256, U256};
use serde::{
  Deserialize, Deserializer,
  de::{self, DeserializeOwned},
};
use serde_json::{Value, value::RawValue};

use super::super::{core::CoreTransactionRequest, espace::EspaceTransactionRequest};
use crate::node::TransactionInput;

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
  pub(super) fn into_node(self) -> TransactionInput {
    match self {
      Self::Raw(raw) => TransactionInput::Raw(raw.into_vec()),
      Self::Request(request) => request.into(),
    }
  }
}

impl From<CoreTransactionRequest> for TransactionInput {
  fn from(request: CoreTransactionRequest) -> Self {
    Self::Native(request.into())
  }
}

impl From<EspaceTransactionRequest> for TransactionInput {
  fn from(request: EspaceTransactionRequest) -> Self {
    Self::Ethereum(request.into())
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

/// Reset retains the startup base, so configuration objects must be empty.
#[derive(Deserialize)]
#[serde(try_from = "serde_json::Map<String, Value>")]
pub(in crate::rpc) struct ResetOptions;

impl TryFrom<serde_json::Map<String, Value>> for ResetOptions {
  type Error = &'static str;

  fn try_from(options: serde_json::Map<String, Value>) -> Result<Self, Self::Error> {
    if options.is_empty() {
      Ok(Self)
    } else {
      Err("reset options are not supported")
    }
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
