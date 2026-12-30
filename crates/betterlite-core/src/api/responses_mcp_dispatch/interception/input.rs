mod fields;

use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::response_input::ResponsesTool;

use crate::api::request_principal_metadata::PrincipalFacts;
use crate::api::response_id_traversal::response_id::transcode;
use crate::api::responses_create::error::{InterceptionCause, InterceptionError};
use crate::api::responses_create::interception::DispatchArgs;
use crate::api::responses_file_search_loop::records::SearchAuthorization;
use crate::api::responses_mcp_discovery::records::{
    DiscoveryRequest, DiscoverySettings, McpRequestContext,
};
use crate::api::responses_mcp_dispatch::prepare::config_or_other;
use crate::api::responses_mcp_dispatch::records::{
    CallFlag, DispatchCallParams, DispatchExecution, DispatchRequest,
};
use crate::api::responses_mcp_followup::records::{MetadataAuth, StreamingAuth};
use crate::api::responses_mcp_selection::tools::McpToolConfig;
use crate::api::responses_provider_selection::ParameterMap;

use self::fields::{
    auth, guardrail_fields, json_headers, metadata_bucket, named_metadata, optional, optional_text,
    prompt_object, secret_fields,
};

// one tool entry as B948's config reads it; an entry the config cannot read is never a gateway tool
pub(super) fn tool_configs(tools: Option<&[JsonValue]>) -> Vec<McpToolConfig> {
    tools
        .unwrap_or_default()
        .iter()
        .map(config_or_other)
        .collect()
}

// the request's typed tools, as B955's dispatch and the emulated loop read them
pub(super) fn request_tools(
    tools: Option<&[JsonValue]>,
) -> Result<Option<Vec<ResponsesTool>>, InterceptionError> {
    let Some(found) = tools else {
        return Ok(None);
    };
    let mut converted: Vec<ResponsesTool> = Vec::with_capacity(found.len());
    for tool in found {
        converted.push(transcode(tool).map_err(|error| InterceptionError {
            message: error.to_string(),
            source: Some(Box::new(InterceptionCause::from(error))),
        })?);
    }
    Ok(Some(converted))
}

pub(super) fn dispatch_request(args: &DispatchArgs<'_>) -> DispatchRequest {
    DispatchRequest {
        input: args.input.clone(),
        model: args.model.to_owned(),
        previous_response_id: args.previous_response_id.map(str::to_owned),
    }
}

// aresponses_api_with_mcp's named parameters, which its call_params dict carries (main.py:157-L186)
pub(super) fn call_params(args: &DispatchArgs<'_>) -> DispatchCallParams {
    DispatchCallParams {
        include: args.include.cloned(),
        instructions: args.instructions.map(str::to_owned),
        max_output_tokens: args.max_output_tokens,
        prompt: args.prompt.cloned(),
        metadata: args.metadata.cloned(),
        parallel_tool_calls: args.parallel_tool_calls.map(CallFlag),
        reasoning: args.reasoning.cloned(),
        store: args.store.map(CallFlag),
        background: args.background.map(CallFlag),
        stream: args.stream.map(CallFlag),
        temperature: args.temperature,
        text: args.text.cloned(),
        tool_choice: args.tool_choice.cloned(),
        top_p: args.top_p,
        truncation: args.truncation.map(str::to_owned),
        user: args.user.map(str::to_owned),
        extra_headers: args.extra_headers.map(json_headers),
        extra_query: args.extra_query.cloned(),
        extra_body: args.extra_body.map(prompt_object),
        timeout: args.timeout,
        custom_llm_provider: args.custom_llm_provider.map(str::to_owned),
    }
}

// kwargs.get("user_api_key_auth") plus the litellm_metadata bucket B955's rounds read (L1185-L1186)
pub(super) fn streaming_auth(kwargs: &ParameterMap) -> Result<StreamingAuth, InterceptionError> {
    Ok(StreamingAuth {
        direct: direct_auth(kwargs)?,
        metadata: metadata_lookup(kwargs)?,
    })
}

// kwargs.get("user_api_key_auth") or kwargs.get("litellm_metadata", {}).get("user_api_key_auth") (L209)
pub(super) fn discovery_auth(
    kwargs: &ParameterMap,
) -> Result<Option<UserAPIKeyAuth>, InterceptionError> {
    if let Some(found) = direct_auth(kwargs)? {
        return Ok(Some(found));
    }
    execution_auth(kwargs)
}

// the same lookup at L327, which the tool round and the second listing read
pub(super) fn execution_auth(
    kwargs: &ParameterMap,
) -> Result<Option<UserAPIKeyAuth>, InterceptionError> {
    let lookup = metadata_lookup(kwargs)?;
    let MetadataAuth::Mapping(found) = lookup else {
        return Ok(None);
    };
    Ok(found.map(|boxed| *boxed))
}

fn direct_auth(kwargs: &ParameterMap) -> Result<Option<UserAPIKeyAuth>, InterceptionError> {
    match kwargs.get("user_api_key_auth") {
        None | Some(JsonValue::Null) => Ok(None),
        Some(value) => Ok(Some(auth(value)?)),
    }
}

fn metadata_lookup(kwargs: &ParameterMap) -> Result<MetadataAuth, InterceptionError> {
    match kwargs.get("litellm_metadata") {
        None => Ok(MetadataAuth::Absent),
        Some(JsonValue::Object(fields)) => {
            let found = match fields.get("user_api_key_auth") {
                None | Some(JsonValue::Null) => None,
                Some(value) => Some(Box::new(auth(value)?)),
            };
            Ok(MetadataAuth::Mapping(found))
        }
        Some(_) => Ok(MetadataAuth::NotMapping),
    }
}

// the deployment's MCP call-logging facts B950's CallContext reads: header redaction and the proxy hooks
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct DispatchLogging {
    pub proxy_logging: bool,
    pub key_header_name: Option<String>,
    pub upstream_header_names: Vec<String>,
}

// the auth and search facts the tool round logs, with the tags, guardrails and logging facts its callers resolved
pub(super) fn execution(
    kwargs: &ParameterMap,
    tags: Vec<String>,
    guardrail_context: BTreeMap<String, Json>,
    logging: DispatchLogging,
) -> Result<DispatchExecution, InterceptionError> {
    let principal = match execution_auth(kwargs)? {
        Some(found) => transcode(&found).map_err(|error| InterceptionError {
            message: error.to_string(),
            source: Some(Box::new(InterceptionCause::from(error))),
        })?,
        None => PrincipalFacts::default(),
    };
    let search = SearchAuthorization {
        user: principal.user_id.clone(),
        team: principal.team_id.clone(),
    };
    Ok(DispatchExecution {
        principal,
        search,
        tags,
        guardrail_context,
        proxy_logging: logging.proxy_logging,
        key_header_name: logging.key_header_name,
        upstream_header_names: logging.upstream_header_names,
    })
}

// the kwargs MCPRequestContext.resolve reads, with the auth hoisted out of its buckets
pub(super) fn discovery_request(
    kwargs: &ParameterMap,
    auth: Option<UserAPIKeyAuth>,
    model: &str,
) -> Result<DiscoveryRequest<UserAPIKeyAuth>, InterceptionError> {
    Ok(DiscoveryRequest {
        secret_fields: secret_fields(kwargs)?,
        user_api_key_auth: auth,
        metadata: None,
        litellm_metadata: metadata_bucket(kwargs),
        litellm_params: optional(kwargs.get("litellm_params"))?,
        proxy_server_request: optional(kwargs.get("proxy_server_request"))?,
        litellm_trace_id: optional_text(kwargs, "litellm_trace_id"),
        litellm_call_id: optional_text(kwargs, "litellm_call_id"),
        model: Some(model.to_owned()),
        guardrails: optional(kwargs.get("guardrails"))?,
        guardrail_config: optional(kwargs.get("guardrail_config"))?,
    })
}

pub(super) fn context(
    kwargs: &ParameterMap,
    tools: &[McpToolConfig],
    settings: &DiscoverySettings,
    model: &str,
) -> Result<McpRequestContext<UserAPIKeyAuth>, InterceptionError> {
    let auth = discovery_auth(kwargs)?;
    let request = discovery_request(kwargs, auth, model)?;
    McpRequestContext::resolve(&request, tools, settings).map_err(|error| InterceptionError {
        message: error.to_string(),
        source: Some(Box::new(InterceptionCause::from(error))),
    })
}

// {**kwargs, "metadata": metadata, "model": model} as the tool round's guardrail lookup reads it (L351-L353)
pub(super) fn guardrail_context(
    kwargs: &ParameterMap,
    tools: &[McpToolConfig],
    metadata: Option<&Json>,
    model: &str,
    settings: &DiscoverySettings,
) -> Result<BTreeMap<String, Json>, InterceptionError> {
    let mut request = discovery_request(kwargs, None, model)?;
    request.metadata = named_metadata(metadata);
    let resolved = McpRequestContext::resolve(&request, tools, settings).map_err(|error| {
        InterceptionError {
            message: error.to_string(),
            source: Some(Box::new(InterceptionCause::from(error))),
        }
    })?;
    Ok(guardrail_fields(&resolved.guardrail_context))
}

#[must_use]
pub fn tag_texts(tags: &[Json]) -> Vec<String> {
    tags.iter()
        .filter_map(|tag| match tag {
            Json::Text(text) => Some(text.clone()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        })
        .collect()
}
