use betterlite_logging::logging_metadata::params::MetadataMap;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::api::responses_mcp_selection::records::ParentRequest;
use crate::api::responses_mcp_selection::tags::parent_request_tags;
use crate::api::responses_mcp_selection::tools::McpToolConfig;
use crate::api::responses_parameters::mcp_headers::extract_mcp_headers;

use super::error::ResponsesMcpDiscoveryError;
use super::records::{
    DiscoveryRequest, DiscoverySettings, GuardrailContext, McpRequestContext, MetadataBucket,
};

// MCPRequestContext.resolve_guardrail_context reads these keys out of both metadata buckets.
const GUARDRAIL_METADATA_KEYS: [&str; 7] = [
    "guardrails",
    "guardrail_config",
    "_guardrail_pipelines",
    "_pipeline_managed_guardrails",
    "applied_policies",
    "policy_sources",
    "tags",
];

impl<Auth> McpRequestContext<Auth>
where
    Auth: Clone,
{
    #[must_use]
    pub fn resolve(
        request: &DiscoveryRequest<Auth>,
        tools: &[McpToolConfig],
        settings: &DiscoverySettings,
    ) -> Result<Self, ResponsesMcpDiscoveryError> {
        let user_api_key_auth = request
            .user_api_key_auth
            .as_ref()
            .or_else(|| metadata_auth(request.litellm_metadata.as_ref()))
            .or_else(|| metadata_auth(request.metadata.as_ref()))
            .cloned();
        let tool_views = tool_header_views(tools);
        let headers = extract_mcp_headers(
            request.secret_fields.as_ref(),
            Some(tool_views.as_slice()),
            &settings.header_name,
        )?;
        Ok(Self {
            user_api_key_auth,
            headers,
            request_tags: parent_request_tags(Some(&parent_request(request)), &settings.tags)?,
            litellm_trace_id: request.litellm_trace_id.clone(),
            litellm_call_id: request.litellm_call_id.clone(),
            guardrail_context: resolve_guardrail_context(request)?,
        })
    }
}

fn metadata_auth<Auth>(bucket: Option<&MetadataBucket<Auth>>) -> Option<&Auth> {
    bucket.and_then(|bucket| bucket.user_api_key_auth.as_ref())
}

fn parent_request<Auth>(request: &DiscoveryRequest<Auth>) -> ParentRequest {
    ParentRequest {
        litellm_params: request.litellm_params.clone(),
        metadata: bucket_fields(request.metadata.as_ref()),
        litellm_metadata: bucket_fields(request.litellm_metadata.as_ref()),
        proxy_server_request: request.proxy_server_request.clone(),
    }
}

fn bucket_fields<Auth>(bucket: Option<&MetadataBucket<Auth>>) -> Option<MetadataMap> {
    bucket.map(|bucket| bucket.fields.clone())
}

// extract_mcp_headers reads a tool only for its type and headers, so the view carries nothing else.
fn tool_header_views(tools: &[McpToolConfig]) -> Vec<JsonValue> {
    tools.iter().map(tool_header_view).collect()
}

fn tool_header_view(tool: &McpToolConfig) -> JsonValue {
    let mut fields = IndexMap::new();
    if let Some(kind) = &tool.kind {
        fields.insert("type".to_owned(), JsonValue::Text(kind.clone()));
    }
    if let Some(headers) = &tool.headers {
        let values: IndexMap<String, JsonValue> = headers
            .iter()
            .map(|(name, value)| {
                (
                    name.clone(),
                    JsonValue::Text(value.expose_secret().to_owned()),
                )
            })
            .collect();
        fields.insert("headers".to_owned(), JsonValue::Object(values));
    }
    JsonValue::Object(fields)
}

pub(super) fn resolve_guardrail_context<Auth>(
    request: &DiscoveryRequest<Auth>,
) -> Result<GuardrailContext, ResponsesMcpDiscoveryError> {
    let litellm_metadata = request
        .litellm_metadata
        .as_ref()
        .map(|bucket| &bucket.fields);
    let metadata = request.metadata.as_ref().map(|bucket| &bucket.fields);
    let mut guardrails = Vec::new();
    for (bucket, field) in [
        (litellm_metadata, "litellm_metadata.guardrails"),
        (metadata, "metadata.guardrails"),
    ] {
        match bucket.and_then(|fields| fields.get("guardrails")) {
            None | Some(Json::Null) => {}
            Some(Json::List(items)) => guardrails.extend(items.iter().cloned()),
            Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
                return Err(ResponsesMcpDiscoveryError::GuardrailsNotList { field });
            }
        }
    }
    if let Some(top) = &request.guardrails {
        guardrails.extend(top.iter().cloned());
    }
    let mut config = IndexMap::new();
    for (bucket, field) in [
        (litellm_metadata, "litellm_metadata.guardrail_config"),
        (metadata, "metadata.guardrail_config"),
    ] {
        match bucket.and_then(|fields| fields.get("guardrail_config")) {
            None | Some(Json::Null) => {}
            Some(Json::Object(entries)) => config.extend(entries.clone()),
            Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
                return Err(ResponsesMcpDiscoveryError::GuardrailConfigNotObject { field });
            }
        }
    }
    if let Some(top) = &request.guardrail_config {
        config.extend(top.clone());
    }
    let mut values = IndexMap::new();
    for fields in [litellm_metadata, metadata].into_iter().flatten() {
        for (key, value) in fields {
            if GUARDRAIL_METADATA_KEYS.contains(&key.as_str()) {
                values.insert(key.clone(), value.clone());
            }
        }
    }
    values.insert("guardrails".to_owned(), Json::List(guardrails));
    values.insert("guardrail_config".to_owned(), Json::Object(config));
    Ok(GuardrailContext {
        model: request.model.clone(),
        metadata: values,
    })
}
