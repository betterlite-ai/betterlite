#![expect(
    clippy::disallowed_types,
    reason = "pass-through records preserve provider JSON that betterlite does not model"
)]

use betterlite_models::decisions::Json;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PassthroughLogPayload {
    pub url: String,
    pub request_method: Option<String>,
    pub request_body: Option<Value>,
    pub response_body: Option<Value>,
    #[serde(with = "rust_decimal::serde::arbitrary_precision_option")]
    pub cost_per_request: Option<Decimal>,
}

impl PassthroughLogPayload {
    #[must_use]
    pub fn to_json(&self) -> Json {
        match serde_json::to_value(self).and_then(serde_json::from_value::<Json>) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, "the pass-through logging payload could not be encoded");
                Json::Null
            }
        }
    }
}
