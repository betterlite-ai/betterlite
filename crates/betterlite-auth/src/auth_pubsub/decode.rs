use std::collections::BTreeMap;

use betterlite_models::utf8_text::decode_replacing_invalid;
use thiserror::Error;

mod parser;

pub const MAX_MESSAGE_BYTES: usize = 0x0010_0000;
pub const MAX_MESSAGE_DEPTH: usize = 64;

pub type TypedValue = BTreeMap<String, JsonValue>;

#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Number(f64),
    Text(String),
    List(Vec<Self>),
    Object(TypedValue),
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum DecodeError {
    #[error("the invalidation message is {length} bytes, over the {limit} byte limit")]
    TooLarge { length: usize, limit: usize },
    #[error("the invalidation message nests deeper than {limit} containers")]
    TooDeep { limit: usize },
    #[error("the invalidation message is not valid JSON")]
    Syntax,
    #[error("the invalidation message is not a JSON object")]
    NotAnObject,
}

pub fn decode_invalidation(bytes: &[u8]) -> Result<TypedValue, DecodeError> {
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(DecodeError::TooLarge {
            length: bytes.len(),
            limit: MAX_MESSAGE_BYTES,
        });
    }
    parser::parse_object(&decode_replacing_invalid(bytes))
}
