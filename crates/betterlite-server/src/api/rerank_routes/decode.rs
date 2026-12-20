use betterlite_core::api::api_boundaries::{
    ApiBoundariesInput, ApiLimitError, ApiLimits, JsonBoundary,
};
use betterlite_core::api::request_destination::RequestData;

// The two ways the rerank boundary refuses bytes: the B1087 size policy or a body that is not one JSON object
#[derive(Debug, thiserror::Error)]
pub enum RerankDecodeError {
    #[error("{0}")]
    Limits(#[from] ApiLimitError),
    #[error("{0}")]
    Body(#[from] serde_json::Error),
}

// LiteLLM's rerank route parses the body with orjson.loads and merges it with a dict, so only an object decodes
pub fn decode_rerank_route(
    bytes: &[u8],
    limits: ApiLimits,
) -> Result<RequestData, RerankDecodeError> {
    limits.check(ApiBoundariesInput::Json(JsonBoundary {
        known_bytes: bytes.len(),
    }))?;
    serde_json::from_slice::<RequestData>(bytes).map_err(RerankDecodeError::Body)
}
