use betterlite_models::model_registration::JsonObject;
use thiserror::Error;

use crate::api::api_boundaries::ApiLimits;

mod tests;

// The bounded JSON-object boundary the speech route parses its body through; a fuzz target replays here.
pub fn decode_speech_request(
    bytes: &[u8],
    limits: &ApiLimits,
) -> Result<JsonObject, SpeechRequestError> {
    if bytes.len() > limits.max_json_bytes {
        return Err(SpeechRequestError::TooLarge {
            limit: limits.max_json_bytes,
        });
    }
    serde_json::from_slice(bytes).map_err(|source| SpeechRequestError::Json { source })
}

#[derive(Debug, Error)]
pub enum SpeechRequestError {
    #[error("the request body is larger than {limit} bytes")]
    TooLarge { limit: usize },
    #[error("the request body is not a JSON object: {source}")]
    Json {
        #[source]
        source: serde_json::Error,
    },
}
