use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_policy::pipeline::GuardrailPipeline;
use serde::Deserialize;

use super::error::{PipelineTestError, ValidationFailure};
use crate::guardrails::catalog_apply::body::BodyError;

// LiteLLM's PipelineTestRequest; pydantic keeps the declared shape and ignores extra keys
#[derive(Debug, Deserialize)]
pub struct PipelineTestRequest {
    pub pipeline: BTreeMap<String, GuardrailValue>,
    pub test_messages: Vec<BTreeMap<String, String>>,
}

// The server's shared 422 body, the one every route's decoder answers with
pub fn decode_pipeline_test_request(
    bytes: &[u8],
) -> Result<PipelineTestRequest, PipelineTestError> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Err(PipelineTestError::Validation(ValidationFailure::new(
            BodyError::Missing,
        )));
    }
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let decoded =
        serde_path_to_error::deserialize::<_, Option<PipelineTestRequest>>(&mut deserializer)
            .map_err(|error| {
                PipelineTestError::Validation(ValidationFailure::new(BodyError::Fields(error)))
            })?;
    deserializer.end().map_err(|_trailing| {
        PipelineTestError::Validation(ValidationFailure::new(BodyError::Trailing))
    })?;
    decoded.ok_or_else(|| PipelineTestError::Validation(ValidationFailure::new(BodyError::Missing)))
}

// B3240's GuardrailPipeline checks the mode and the steps; its reason becomes the 400 detail
pub fn parse_pipeline(
    pipeline: &BTreeMap<String, GuardrailValue>,
) -> Result<GuardrailPipeline, PipelineTestError> {
    let bytes =
        serde_json::to_vec(pipeline).map_err(|error| PipelineTestError::InvalidPipeline {
            reason: error.to_string(),
        })?;
    serde_json::from_slice::<GuardrailPipeline>(&bytes).map_err(|error| {
        PipelineTestError::InvalidPipeline {
            reason: error.to_string(),
        }
    })
}
