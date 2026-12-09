use betterlite_openai::openai_base_config::Object as JsonMap;
use thiserror::Error;

use crate::api::api_boundaries::{
    ApiBoundariesInput, ApiLimitError, ApiLimits, JsonBoundary,
};

mod tests;

// LiteLLM parses the generation body with orjson, so the proxy reads it as one JSON object or fails
#[derive(Debug, Error)]
pub enum ImageRouteBodyError {
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error("the image generation body is not a JSON object")]
    Decode(#[source] serde_json::Error),
}

// the byte boundary before any image generation work: the size limit, then one JSON object
pub fn decode_image_routes(
    bytes: &[u8],
    limits: &ApiLimits,
) -> Result<JsonMap, ImageRouteBodyError> {
    limits.check(ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: bytes.len(),
    }))?;
    serde_json::from_slice(bytes).map_err(ImageRouteBodyError::Decode)
}
