//! Serde adapters for method names and positional JSON-RPC parameters.

use std::{fmt, marker::PhantomData};

use serde::{
  Deserialize, Deserializer,
  de::{
    self, DeserializeOwned, DeserializeSeed, EnumAccess, IgnoredAny, SeqAccess, VariantAccess,
    Visitor,
    value::{BorrowedStrDeserializer, EnumAccessDeserializer},
  },
};
use serde_json::value::RawValue;
use thiserror::Error;

use super::response::RpcError;

/// Decodes an externally tagged request enum from a validated JSON-RPC envelope.
/// An unknown method returns None without inspecting its parameters.
/// Unit and tuple variants describe positional signatures; newtype variants use
/// deserialize_single or deserialize_optional to handle the outer parameter array.
pub(crate) fn deserialize_request<T: DeserializeOwned>(
  method: &str,
  params: Option<&RawValue>,
) -> Result<Option<T>, RpcError> {
  let access = MethodAccess {
    method,
    params: params.map_or("[]", RawValue::get),
  };
  match T::deserialize(EnumAccessDeserializer::new(access)) {
    Ok(request) => Ok(Some(request)),
    Err(DecodeError::UnknownMethod) => Ok(None),
    Err(DecodeError::InvalidParams(Some(detail))) => Err(RpcError::invalid_params_message(
      format!("Invalid params: {detail}"),
    )),
    Err(DecodeError::InvalidParams(None)) => Err(RpcError::invalid_params()),
  }
}

/// Decodes a single positional argument for a Serde newtype variant.
pub(crate) fn deserialize_single<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
  D: Deserializer<'de>,
  T: Deserialize<'de>,
{
  let [value] = <[T; 1]>::deserialize(deserializer)?;
  Ok(value)
}

/// Accepts an empty array or one parameter; an explicit null element means None.
pub(crate) fn deserialize_optional<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
  D: Deserializer<'de>,
  T: Deserialize<'de>,
{
  struct OptionalParamVisitor<T>(PhantomData<T>);

  impl<'de, T: Deserialize<'de>> Visitor<'de> for OptionalParamVisitor<T> {
    type Value = Option<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      formatter.write_str("an array with at most one parameter")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
      let value = seq.next_element::<Option<T>>()?.flatten();
      if seq.next_element::<IgnoredAny>()?.is_some() {
        return Err(de::Error::invalid_length(2, &self));
      }
      Ok(value)
    }
  }

  deserializer.deserialize_seq(OptionalParamVisitor(PhantomData))
}

#[derive(Debug, Error)]
enum DecodeError {
  #[error("unknown RPC method")]
  UnknownMethod,
  #[error("invalid RPC parameters")]
  InvalidParams(Option<String>),
}

impl de::Error for DecodeError {
  fn custom<T: fmt::Display>(message: T) -> Self {
    Self::InvalidParams(Some(message.to_string()))
  }
}

struct MethodAccess<'a> {
  method: &'a str,
  params: &'a str,
}

impl<'de> EnumAccess<'de> for MethodAccess<'de> {
  type Error = DecodeError;
  type Variant = ParamsAccess<'de>;

  fn variant_seed<V: DeserializeSeed<'de>>(
    self,
    seed: V,
  ) -> Result<(V::Value, Self::Variant), Self::Error> {
    // The derived enum selects the method using its rename and alias attributes.
    // Keep this failure separate from errors in nested parameter enums.
    let variant = seed
      .deserialize(BorrowedStrDeserializer::<DecodeError>::new(self.method))
      .map_err(|_| DecodeError::UnknownMethod)?;
    if !self.params.starts_with('[') {
      return Err(DecodeError::InvalidParams(None));
    }
    Ok((variant, ParamsAccess(self.params)))
  }
}

struct ParamsAccess<'a>(&'a str);

impl<'de> VariantAccess<'de> for ParamsAccess<'de> {
  type Error = DecodeError;

  fn unit_variant(self) -> Result<(), Self::Error> {
    serde_json::from_str::<[(); 0]>(self.0)
      .map(|_| ())
      .map_err(json_param_error)
  }

  fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value, Self::Error> {
    seed
      .deserialize(&mut serde_json::Deserializer::from_str(self.0))
      .map_err(json_param_error)
  }

  fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error> {
    serde_json::Deserializer::from_str(self.0)
      .deserialize_tuple(len, visitor)
      .map_err(json_param_error)
  }

  fn struct_variant<V: Visitor<'de>>(
    self,
    fields: &'static [&'static str],
    visitor: V,
  ) -> Result<V::Value, Self::Error> {
    self.tuple_variant(fields.len(), visitor)
  }
}

/// Drops the `params`-slice line/column suffix, which does not match offsets in
/// the caller's outer JSON-RPC payload.
fn json_param_error(error: serde_json::Error) -> DecodeError {
  let text = error.to_string();
  let detail = if error.line() != 0 {
    let suffix = format!(" at line {} column {}", error.line(), error.column());
    text.strip_suffix(&suffix).unwrap_or(&text).to_owned()
  } else {
    text
  };
  DecodeError::InvalidParams(Some(detail))
}
