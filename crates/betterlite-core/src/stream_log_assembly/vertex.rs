use betterlite_logging::logging_success::types::SuccessError;
use betterlite_models::decisions::{Extra, Json};
use betterlite_vertex::gemini_response::complete::{
    CompleteRequest, CompleteResponse, RawResponse, transform_response,
};
use betterlite_vertex::gemini_response_parts::projection::CallMode;
use http::HeaderMap;
use uuid::Uuid;

use super::gemini;

// Vertex depends on core. Only the server, oracle and core tests compile this adapter.
pub(super) fn transform(input: &gemini::Request<'_>) -> Result<Json, SuccessError> {
    let request = CompleteRequest {
        model: input.model,
        now: input.now,
        call_mode: if input.legacy_functions {
            CallMode::LegacyFunction
        } else {
            CallMode::Tools
        },
    };
    // GenAI passes a fresh HTTP 200 without headers to the Gemini transform.
    let raw = RawResponse {
        body: input.body,
        headers: &HeaderMap::new(),
    };
    let response = transform_response(&raw, &request, &mut Uuid::new_v4).map_err(|_error| {
        SuccessError::LoggedResult("Could not transform the GenAI response".to_owned())
    })?;
    let mut fields = gemini::project(&response.choices, &response.usage, input.now)?;
    insert_metadata(&mut fields, response);
    Ok(Json::Object(fields))
}

fn insert_metadata(fields: &mut Extra, response: CompleteResponse) {
    fields.insert("model".to_owned(), Json::Text(response.model));
    fields.insert("id".to_owned(), Json::Text(response.id));
    let mut hidden = Extra::new();
    if let Some(metadata) = response.metadata {
        for (key, values) in [
            ("vertex_ai_grounding_metadata", metadata.grounding_metadata),
            (
                "vertex_ai_url_context_metadata",
                metadata.url_context_metadata,
            ),
            ("vertex_ai_safety_results", metadata.safety_results),
            ("vertex_ai_citation_metadata", metadata.citation_metadata),
        ] {
            fields.insert(key.to_owned(), Json::List(values.clone()));
            hidden.insert(key.to_owned(), Json::List(values));
        }
    }
    if let Some(provider) = response.provider_specific_fields {
        let specific =
            Extra::from([("traffic_type".to_owned(), Json::Text(provider.traffic_type))]);
        hidden.insert(
            "provider_specific_fields".to_owned(),
            Json::Object(specific),
        );
    }
    fields.insert("_hidden_params".to_owned(), Json::Object(hidden));
}
