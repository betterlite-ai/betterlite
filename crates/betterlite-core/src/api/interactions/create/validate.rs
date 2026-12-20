use super::request::InteractionCreateRequest;
use betterlite_http::interactions::base::ClientError;
use betterlite_models::decisions::Json;
use betterlite_models::headers::affinity::{AffinityError, validate_affinity_header};
use indexmap::IndexMap;
pub(crate) enum KwargsFault {
    Affinity(AffinityError),
    Client(ClientError),
}
pub(crate) fn duplicate_field(
    request: &InteractionCreateRequest<'_>,
    kwargs: &IndexMap<String, Json>,
) -> Option<&'static str> {
    let named = [
        ("model", request.model.is_some()),
        ("agent", request.agent.is_some()),
        ("input", request.input.is_some()),
        ("tools", request.tools.is_some()),
        ("system_instruction", request.system_instruction.is_some()),
        ("generation_config", request.generation_config.is_some()),
        ("stream", request.stream.is_some()),
        ("store", request.store.is_some()),
        ("background", request.background.is_some()),
        ("environment", request.environment.is_some()),
        ("response_modalities", request.response_modalities.is_some()),
        ("response_format", request.response_format.is_some()),
        ("response_mime_type", request.response_mime_type.is_some()),
        (
            "previous_interaction_id",
            request.previous_interaction_id.is_some(),
        ),
        ("extra_headers", !request.extra_headers.is_empty()),
        ("extra_body", request.extra_body.is_some()),
        ("timeout", request.timeout.is_some()),
        ("custom_llm_provider", request.custom_llm_provider.is_some()),
    ];
    for (field, present) in named {
        if present && kwargs.contains_key(field) {
            return Some(field);
        }
    }
    None
}
pub(crate) fn validate_kwargs(kwargs: &IndexMap<String, Json>) -> Result<(), KwargsFault> {
    validate_text(kwargs, "api_base")?;
    validate_text(kwargs, "api_key")?;
    validate_affinity(kwargs)
}
fn validate_text(kwargs: &IndexMap<String, Json>, field: &'static str) -> Result<(), KwargsFault> {
    match kwargs.get(field) {
        None | Some(Json::Null | Json::Text(_)) => Ok(()),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(KwargsFault::Client(ClientError::FieldType {
                field,
                expected: "a string",
            }))
        }
    }
}
fn validate_affinity(kwargs: &IndexMap<String, Json>) -> Result<(), KwargsFault> {
    match kwargs.get("provider_affinity_header") {
        None | Some(Json::Null) => Ok(()),
        Some(Json::Text(header)) => validate_affinity_header(header)
            .map(|_| ())
            .map_err(KwargsFault::Affinity),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(KwargsFault::Client(ClientError::FieldType {
                field: "provider_affinity_header",
                expected: "a string",
            }))
        }
    }
}
