use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use crate::api::responses_mcp_selection::records::ParentRequest;
use crate::api::responses_mcp_selection::tags::parent_request_tags;
use crate::api::responses_mcp_selection::tools::McpToolConfig;
use crate::api::responses_parameters::mcp_headers::extract_mcp_headers;

use super::error::DiscoveryPrepError;
use super::records::{
    DiscoveryRequest, DiscoverySettings, GuardrailContext, McpRequestContext, SecretFields,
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
    pub fn resolve(
        request: &DiscoveryRequest<Auth>,
        tools: &[McpToolConfig],
        settings: &DiscoverySettings,
    ) -> Result<Self, DiscoveryPrepError> {
        let user_api_key_auth = request
            .user_api_key_auth
            .as_ref()
            .or_else(|| {
                request
                    .litellm_metadata
                    .as_ref()?
                    .user_api_key_auth
                    .as_ref()
            })
            .or_else(|| request.metadata.as_ref()?.user_api_key_auth.as_ref())
            .cloned();
        let tool_views: Vec<JsonValue> = tools.iter().map(tool_header_view).collect();
        let secret_fields = request.secret_fields.as_ref().map(SecretFields::view);
        let headers = extract_mcp_headers(
            secret_fields.as_ref(),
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

fn parent_request<Auth>(request: &DiscoveryRequest<Auth>) -> ParentRequest {
    ParentRequest {
        litellm_params: request.litellm_params.clone(),
        metadata: request
            .metadata
            .as_ref()
            .map(|bucket| bucket.fields.clone()),
        litellm_metadata: request
            .litellm_metadata
            .as_ref()
            .map(|bucket| bucket.fields.clone()),
        proxy_server_request: request.proxy_server_request.clone(),
    }
}

// extract_mcp_headers reads a tool only for its type and headers, so the view carries nothing else.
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
) -> Result<GuardrailContext, DiscoveryPrepError> {
    let litellm_metadata = request
        .litellm_metadata
        .as_ref()
        .map(|bucket| &bucket.fields);
    let metadata = request.metadata.as_ref().map(|bucket| &bucket.fields);
    let guardrails = resolve_guardrails(request, litellm_metadata, metadata)?;
    let config = resolve_guardrail_config(request, litellm_metadata, metadata)?;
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

fn resolve_guardrails<Auth>(
    request: &DiscoveryRequest<Auth>,
    litellm_metadata: Option<&IndexMap<String, Json>>,
    metadata: Option<&IndexMap<String, Json>>,
) -> Result<Vec<Json>, DiscoveryPrepError> {
    merge_guardrail_field(
        [
            (litellm_metadata, "litellm_metadata.guardrails"),
            (metadata, "metadata.guardrails"),
        ],
        "guardrails",
        request.guardrails.as_ref(),
        Vec::new(),
        |value, field| match value {
            Json::Null => Ok(Vec::new()),
            Json::List(items) => Ok(items.clone()),
            Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_) => {
                Err(DiscoveryPrepError::GuardrailsNotList { field })
            }
        },
    )
}

fn resolve_guardrail_config<Auth>(
    request: &DiscoveryRequest<Auth>,
    litellm_metadata: Option<&IndexMap<String, Json>>,
    metadata: Option<&IndexMap<String, Json>>,
) -> Result<IndexMap<String, Json>, DiscoveryPrepError> {
    merge_guardrail_field(
        [
            (litellm_metadata, "litellm_metadata.guardrail_config"),
            (metadata, "metadata.guardrail_config"),
        ],
        "guardrail_config",
        request.guardrail_config.as_ref(),
        IndexMap::new(),
        |value, field| match value {
            Json::Null => Ok(IndexMap::new()),
            Json::Object(entries) => Ok(entries.clone()),
            Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
                Err(DiscoveryPrepError::GuardrailConfigNotObject { field })
            }
        },
    )
}

fn merge_guardrail_field<T: Clone>(
    buckets: [(Option<&IndexMap<String, Json>>, &'static str); 2],
    key: &str,
    top: Option<&T>,
    mut merged: T,
    mut parse: impl FnMut(&Json, &'static str) -> Result<T, DiscoveryPrepError>,
) -> Result<T, DiscoveryPrepError>
where
    T: Extend<<T as IntoIterator>::Item> + IntoIterator,
{
    for (bucket, field) in buckets {
        if let Some(value) = bucket.and_then(|fields| fields.get(key)) {
            merged.extend(parse(value, field)?);
        }
    }
    if let Some(top) = top {
        merged.extend(top.clone());
    }
    Ok(merged)
}
