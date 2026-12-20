pub mod decode;
pub mod input;
pub mod parse;
pub mod provider;
pub mod result;
pub mod row;
pub mod service;
pub mod transition;

mod tests;

use betterlite_models::model_registration::JsonObject;
use serde::{Deserialize, Serialize};

use crate::api::api_boundaries::{ApiBoundariesInput, ApiLimits, JsonBoundary};

use self::decode::{DecodeError, decode_line};

// BatchInputLine from the source: extra fields are forbidden and method is the one verb a batch row may use
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct BatchInputLine {
    pub custom_id: String,
    pub method: PostMethod,
    pub url: String,
    pub body: JsonObject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
pub enum PostMethod {
    #[serde(rename = "POST")]
    Post,
}

// BatchInputLine.model_validate_json, with the external bytes bounded before the parser reads them
pub fn decode_executed_batch_input(
    bytes: &[u8],
    limits: &ApiLimits,
) -> Result<BatchInputLine, DecodeError> {
    limits.check(ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: bytes.len(),
    }))?;
    decode_line(bytes)
}
