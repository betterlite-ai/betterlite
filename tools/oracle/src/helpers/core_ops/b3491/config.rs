use betterlite_core::api::interactions::contract::records::InteractionsLogging;
use betterlite_core::api::interactions::streaming::base::ChunkTransform;
use betterlite_interactions::types::response::InteractionsStreamChunk;
use betterlite_models::controls::json_value::JsonValue;
use thiserror::Error;

#[derive(Debug, Error)]
pub(crate) enum FixtureConfigError {
    #[error("the fixture chunk is not valid JSON")]
    Json(#[source] serde_json::Error),
}

pub(crate) struct FixtureConfig;

impl ChunkTransform for FixtureConfig {
    type Error = FixtureConfigError;

    fn transform_streaming_response(
        &self,
        _model: Option<&str>,
        parsed_chunk: &JsonValue,
        _logging: &mut InteractionsLogging,
    ) -> Result<InteractionsStreamChunk, Self::Error> {
        let encoded = serde_json::to_string(parsed_chunk).map_err(FixtureConfigError::Json)?;
        let chunk = serde_json::from_str(&encoded).map_err(FixtureConfigError::Json)?;
        Ok(chunk)
    }
}
