use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::Serialize;

use crate::api::request_destination::RequestData;
use crate::api::request_headers::HeaderAuth;
use crate::api::request_headers::cleaning::{clean_headers, logged_headers};
use crate::api::request_metadata_safety::metadata::MetadataField;
use crate::api::request_principal_metadata::principal::add_principal_metadata;

use super::error::ExecuteError;
use super::logging::{LogRequest, ServerMetadata, ToolMetadata};
use super::records::PreparedCall;
use super::{ResponsesMcpExecute, ResponsesMcpExecuteInput};

#[derive(Serialize)]
struct Body<'call> {
    name: &'call str,
    arguments: &'call BTreeMap<String, Json>,
}

#[derive(Serialize)]
struct InputContent<'call> {
    tool_name: &'call str,
    arguments: &'call BTreeMap<String, Json>,
}

#[derive(Serialize)]
struct InputMessage<'call> {
    role: &'static str,
    content: InputContent<'call>,
}

#[derive(Serialize)]
struct ProxyRequest<'call> {
    url: &'static str,
    method: &'static str,
    headers: &'call IndexMap<String, String>,
    body: Body<'call>,
}

#[derive(Serialize)]
struct Metadata<'call> {
    tool_call_id: &'call Option<String>,
    tool_name: &'call str,
    server_name: &'call str,
    headers: &'call IndexMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: Option<&'call [String]>,
}

#[derive(Serialize)]
struct Request<'call> {
    model: String,
    metadata: Metadata<'call>,
    input: [InputMessage<'call>; 1],
    call_type: &'static str,
    litellm_call_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    litellm_trace_id: &'call Option<String>,
    proxy_server_request: ProxyRequest<'call>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<&'call str>,
}

impl ResponsesMcpExecute<'_> {
    pub(super) fn tool_metadata(call: &PreparedCall) -> Result<ToolMetadata, ExecuteError> {
        let mut metadata = ServerMetadata::default();
        if let Some(server) = &call.server {
            if let Some(info) = &server.fields.mcp_info {
                let encoded = serde_json::to_string(info)
                    .map_err(|source| ExecuteError::Metadata { source })?;
                metadata = serde_json::from_str(&encoded)
                    .map_err(|source| ExecuteError::Metadata { source })?;
            }
            metadata.name = metadata
                .name
                .or_else(|| server.fields.server_name.clone())
                .or_else(|| Some(call.server_name.clone()));
        }
        Ok(ToolMetadata {
            name: call.sanitized_name.clone(),
            arguments: call.arguments.clone(),
            namespaced_tool_name: call.name.clone(),
            server: metadata,
        })
    }

    pub(super) fn log_request(
        &self,
        input: &ResponsesMcpExecuteInput<'_>,
        call: &PreparedCall,
    ) -> Result<LogRequest, ExecuteError> {
        let safe = safe_headers(input);
        let principal = &input.context.principal;
        let user = if input.context.auth.is_some() {
            principal
                .end_user_id
                .as_deref()
                .or(principal.user_id.as_deref())
        } else {
            None
        };
        let mut data = request_data(
            input,
            call,
            &safe,
            input
                .context
                .call_id
                .clone()
                .unwrap_or_else(|| self.logging.new_call_id()),
            user,
        )?;
        if input.context.auth.is_some() {
            add_principal_metadata(&mut data, MetadataField::Metadata, &input.context.principal)?;
        }
        Ok(LogRequest {
            start: Some(call.start),
            data,
            route: "/responses/mcp/call_tool",
        })
    }
}

fn safe_headers(input: &ResponsesMcpExecuteInput<'_>) -> IndexMap<String, String> {
    let mut raw: IndexMap<String, String> = input
        .headers
        .raw_headers
        .iter()
        .flat_map(|headers| headers.iter())
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    raw.retain(|name, _value| {
        let lower = name.to_lowercase();
        lower != "host"
            && lower != "litellm-disable-message-redaction"
            && !lower.starts_with("x-mcp-")
            && !input
                .context
                .upstream_header_names
                .iter()
                .any(|upstream| upstream.eq_ignore_ascii_case(name))
    });
    logged_headers(&clean_headers(
        &raw,
        &HeaderAuth {
            litellm_key_header_name: input.context.key_header_name.clone(),
            forward_provider_auth: false,
            authenticated_with_header: None,
        },
    ))
}

fn request_data<'call>(
    input: &'call ResponsesMcpExecuteInput<'_>,
    call: &'call PreparedCall,
    safe: &'call IndexMap<String, String>,
    call_id: String,
    user: Option<&'call str>,
) -> Result<RequestData, ExecuteError> {
    let request = Request {
        model: format!("MCP: {}", call.name),
        metadata: Metadata {
            tool_call_id: &call.call_id,
            tool_name: &call.sanitized_name,
            server_name: &call.server_name,
            headers: safe,
            tags: Some(&input.context.tags),
        },
        input: [InputMessage {
            role: "tool",
            content: InputContent {
                tool_name: &call.sanitized_name,
                arguments: &call.arguments,
            },
        }],
        call_type: "call_mcp_tool",
        litellm_call_id: call_id,
        litellm_trace_id: &input.context.trace_id,
        proxy_server_request: ProxyRequest {
            url: "/mcp/tools/call",
            method: "POST",
            headers: safe,
            body: Body {
                name: &call.sanitized_name,
                arguments: &call.arguments,
            },
        },
        user,
    };
    let encoded =
        serde_json::to_string(&request).map_err(|source| ExecuteError::Metadata { source })?;
    serde_json::from_str(&encoded).map_err(|source| ExecuteError::Metadata { source })
}
