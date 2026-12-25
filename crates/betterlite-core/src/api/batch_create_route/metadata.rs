use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::error::BatchCreateRouteError;

// LITELLM_PROXY_INTERNAL_METADATA_KEYS: proxy bookkeeping that never reaches a provider's batch metadata
const INTERNAL_METADATA_KEYS: [&str; 27] = [
    "applied_policies",
    "applied_guardrails",
    "guardrail_scan_ids",
    "guardrail_scan_metadata",
    "policy_sources",
    "guardrails",
    "guardrail_config",
    "_guardrail_pipelines",
    "_pipeline_managed_guardrails",
    "_pre_call_executed_guardrails",
    "_session_deployment_affinity_ttl",
    "_consumed_request_tags",
    "_client_output_ceiling",
    "_routing_request_tags",
    "disable_global_guardrails",
    "disable_global_guardrail",
    "opted_out_global_guardrails",
    "pillar_response_headers",
    "_pillar_response_headers_trusted",
    "pillar_flagged",
    "pillar_scanners",
    "pillar_evidence",
    "pillar_evidence_truncated",
    "pillar_session_id_response",
    "standard_logging_object",
    "proxy_server_request",
    "secret_fields",
];

// sanitize_openai_provider_metadata: string values only, minus the proxy's own keys; a metadata left empty is None
pub fn sanitize_metadata(data: &mut JsonObject) -> Result<(), BatchCreateRouteError> {
    let sanitized = match data.get("metadata") {
        None | Some(Json::Null) => Json::Null,
        Some(Json::Object(given)) => {
            let kept: JsonObject = given
                .iter()
                .filter(|(name, value)| {
                    !INTERNAL_METADATA_KEYS.contains(&name.as_str())
                        && matches!(value, Json::Text(_))
                })
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect();
            if kept.is_empty() && !given.is_empty() {
                Json::Null
            } else {
                Json::Object(kept)
            }
        }
        Some(Json::Bool(_)) => return Err(BatchCreateRouteError::MetadataType { kind: "bool" }),
        Some(Json::Number(number)) if number.is_f64() => {
            return Err(BatchCreateRouteError::MetadataType { kind: "float" });
        }
        Some(Json::Number(_)) => return Err(BatchCreateRouteError::MetadataType { kind: "int" }),
        Some(Json::Text(_)) => return Err(BatchCreateRouteError::MetadataType { kind: "str" }),
        Some(Json::List(_)) => return Err(BatchCreateRouteError::MetadataType { kind: "list" }),
    };
    data.insert("metadata".to_owned(), sanitized);
    Ok(())
}
