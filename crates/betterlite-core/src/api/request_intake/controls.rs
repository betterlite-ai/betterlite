use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::api::request_destination::RequestData;
use crate::api::request_headers::{ForwardedHeaders, HeaderValue};
use crate::api::request_metadata_safety::strip::strip_untrusted_request_header_controls;

use super::json_ext::as_object_mut;

const METADATA_FIELD: &str = "metadata";
const LITELLM_METADATA_FIELD: &str = "litellm_metadata";
const HEADERS_KEY: &str = "headers";
const USER_API_KEY_PREFIX: &str = "user_api_key_";
const MCP_SERVER_AUTH_PREFIX: &str = "x-mcp-";
const NON_CREDENTIAL_MCP_HEADERS: [&str; 2] = ["x-mcp-servers", "x-mcp-access-groups"];

// every proxy-owned root key a caller may not set, in LiteLLM's tuple order
pub(super) const UNTRUSTED_ROOT_CONTROL_FIELDS: [&str; 34] = [
    "weights",
    "_router_weights",
    "proxy_server_request",
    "standard_logging_object",
    "secret_fields",
    "mock_response",
    "mock_tool_calls",
    "disable_global_guardrails",
    "disable_global_guardrail",
    "enable_prompt_caching",
    "opted_out_global_guardrails",
    "applied_guardrails",
    "applied_policies",
    "policy_sources",
    "guardrail_scan_ids",
    "guardrail_scan_metadata",
    "routing_decision",
    "litellm_gateway_injected_cache",
    "pillar_response_headers",
    "_guardrail_pipelines",
    "_pipeline_managed_guardrails",
    "callbacks",
    "service_callback",
    "logger_fn",
    "litellm_disabled_callbacks",
    "_agentic_loop_depth",
    "_agentic_loop_fingerprints",
    "_code_interpreter_interception_active",
    "_code_interpreter_interception_converted_stream",
    "_code_interpreter_interception_sandbox_key",
    "_code_interpreter_interception_session_scoped",
    "_headroom_interception_converted_stream",
    "max_agentic_loops",
    "client_side_timeout",
];

pub(super) const CLIENT_MOCK_CONTROL_FIELDS: [&str; 2] = ["mock_response", "mock_tool_calls"];

// the metadata members stripped after the string-to-object parse, on both metadata slots
pub(super) const UNTRUSTED_METADATA_CONTROL_FIELDS: [&str; 29] = [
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
    "applied_guardrails",
    "applied_policies",
    "policy_sources",
    "guardrail_scan_ids",
    "guardrail_scan_metadata",
    "routing_decision",
    "litellm_gateway_injected_cache",
    "_session_deployment_affinity_ttl",
    "_consumed_request_tags",
    "_routing_request_tags",
    "internal_call_origin",
    "standard_logging_object",
    "proxy_server_request",
    "secret_fields",
    "_guardrail_pipelines",
    "_pipeline_managed_guardrails",
    "client_disconnected",
    "error_information",
    "_pre_call_executed_guardrails",
];

// sorted, so a snapshot lists them the way tuple(sorted(...)) does
pub(super) const TRANSPORT_ONLY_CREDENTIAL_KEYS: [&str; 3] =
    ["api_key", "headers", "provider_specific_header"];

pub(super) fn strip_root_controls(data: &mut RequestData, allow_mock: bool) {
    for key in UNTRUSTED_ROOT_CONTROL_FIELDS {
        if allow_mock && CLIENT_MOCK_CONTROL_FIELDS.contains(&key) {
            continue;
        }
        data.shift_remove(key);
    }
}

pub(super) fn strip_user_api_key_prefix(data: &mut RequestData) {
    for field in [METADATA_FIELD, LITELLM_METADATA_FIELD] {
        if let Some(bucket) = data.get_mut(field).and_then(as_object_mut) {
            bucket.retain(|key, _value| !key.starts_with(USER_API_KEY_PREFIX));
        }
    }
}

pub(super) fn strip_late_metadata_controls(data: &mut RequestData, allow_opt_out: bool) {
    for field in [METADATA_FIELD, LITELLM_METADATA_FIELD] {
        if let Some(bucket) = data.get_mut(field).and_then(as_object_mut) {
            if let Some(headers) = bucket.get_mut(HEADERS_KEY).and_then(as_object_mut) {
                strip_untrusted_request_header_controls(headers, allow_opt_out);
            }
            bucket.retain(|key, _value| {
                !key.starts_with(USER_API_KEY_PREFIX)
                    && !UNTRUSTED_METADATA_CONTROL_FIELDS.contains(&key.as_str())
            });
        }
    }
}

// the configured MCP credential headers this slice can know without the server's MCP registry
pub(super) fn strip_mcp_credential_headers(headers: &mut ForwardedHeaders) {
    headers.retain(|name, _value| {
        let lower = name.to_lowercase();
        !(lower.starts_with(MCP_SERVER_AUTH_PREFIX)
            && !NON_CREDENTIAL_MCP_HEADERS.contains(&lower.as_str()))
    });
}

pub(super) fn request_header<'headers>(
    headers: &'headers IndexMap<String, String>,
    name: &str,
) -> Option<&'headers str> {
    headers
        .iter()
        .find(|(header, _value)| header.eq_ignore_ascii_case(name))
        .map(|(_header, value)| value.as_str())
}

pub(super) fn forwarded_header<'headers>(
    headers: &'headers ForwardedHeaders,
    name: &str,
) -> Option<&'headers HeaderValue> {
    headers
        .iter()
        .find(|(header, _value)| header.eq_ignore_ascii_case(name))
        .map(|(_header, value)| value)
}

pub(super) fn header_present(headers: &IndexMap<String, String>, name: &str) -> bool {
    request_header(headers, name).is_some()
}

pub(super) fn credential_fields(data: &RequestData) -> Json {
    Json::List(
        TRANSPORT_ONLY_CREDENTIAL_KEYS
            .iter()
            .filter(|name| data.contains_key(**name))
            .map(|name| Json::Text((*name).to_owned()))
            .collect(),
    )
}

pub(super) fn timestamp_json(value: f64) -> Json {
    serde_json::Number::from_f64(value).map_or(Json::Null, Json::Number)
}
