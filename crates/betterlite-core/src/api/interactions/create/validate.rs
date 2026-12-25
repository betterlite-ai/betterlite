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
    // a kwargs entry named kwargs replaces LiteLLM's special-parameter map on overlay, so modeled fields there would skip their typed checks
    let nested = match kwargs.get("kwargs") {
        Some(Json::Object(fields)) => Some(fields),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    };
    for (field, present) in named {
        if kwargs.contains_key(field) && (present || field != "custom_llm_provider") {
            return Some(field);
        }
        if nested.is_some_and(|fields| fields.contains_key(field)) {
            return Some(field);
        }
    }
    None
}
pub(crate) fn validate_kwargs(kwargs: &IndexMap<String, Json>) -> Result<(), KwargsFault> {
    for field in ["api_base", "api_key"] {
        match kwargs.get(field) {
            None | Some(Json::Null | Json::Text(_)) => {}
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                return Err(KwargsFault::Client(ClientError::FieldType {
                    field,
                    expected: "a string",
                }));
            }
        }
    }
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
