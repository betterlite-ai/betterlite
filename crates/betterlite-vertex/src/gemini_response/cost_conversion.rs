use betterlite_core::cost::recording::{GenerateContentConversion, PortFailure};
use betterlite_models::decisions::Json;
use http::HeaderMap;
use indexmap::IndexMap;
use serde_json::Number;
use uuid::Uuid;

use crate::gemini_response::complete::{CompleteRequest, RawResponse, transform_response};
use crate::gemini_response_parts::projection::CallMode;

mod tests;

// The recorder prices a native generateContent body by the model and usage LiteLLM's transform gives it.
pub struct ChatUsageConversion;

impl GenerateContentConversion for ChatUsageConversion {
    fn convert(&self, body: &Json, model: &str) -> Result<Json, PortFailure> {
        let bytes = serde_json::to_vec(body).map_err(PortFailure::from)?;
        let headers = HeaderMap::new();
        let raw = RawResponse {
            headers: &headers,
            body: &bytes,
        };
        let request = CompleteRequest {
            model,
            now: 0,
            call_mode: CallMode::LegacyFunction,
        };
        let mut ids = || Uuid::nil();
        let completed = transform_response(&raw, &request, &mut ids).map_err(PortFailure::from)?;
        let usage = completed.usage;
        let tokens = IndexMap::from([
            (
                "prompt_tokens".to_owned(),
                Json::Number(Number::from(usage.prompt_tokens)),
            ),
            (
                "completion_tokens".to_owned(),
                Json::Number(Number::from(usage.completion_tokens)),
            ),
            (
                "total_tokens".to_owned(),
                Json::Number(Number::from(usage.total_tokens)),
            ),
        ]);
        Ok(Json::Object(IndexMap::from([
            ("model".to_owned(), Json::Text(completed.model)),
            ("usage".to_owned(), Json::Object(tokens)),
        ])))
    }
}
