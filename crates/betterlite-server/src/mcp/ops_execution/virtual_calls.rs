use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::JsonValue as StoredJson;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_models::decisions::Json;
use chrono::Utc;
use num_traits::ToPrimitive as _;

use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_execution::logging::{
    ToolCallLog, fire_failure_logging, fire_mcp_tool_call_logging,
};
use crate::mcp::ops_execution::types::{CallFailure, RequestData};
use crate::mcp::ops_execution::virtual_dispatch::{
    VirtualCall, VirtualError, VirtualLogging, VirtualLoggingRequest, VirtualProxyCall,
    VirtualTools,
};
use crate::mcp::tool_search::MCP_PROXY_CALL_TOOL_NAME;

pub(super) async fn dispatch_proxy<Tools, Logging>(
    tools: &Tools,
    logging: &Logging,
    call: &VirtualCall<'_>,
    arguments: &ToolArguments,
) -> Result<Option<CallToolResult>, VirtualError<Logging::Error>>
where
    Tools: VirtualTools,
    Logging: VirtualLogging,
{
    let Some(auth) = call.auth else {
        return Err(VirtualError::MissingAuth);
    };
    let log = if call.name == MCP_PROXY_CALL_TOOL_NAME {
        Some(build_logging(logging, call, arguments, auth).await?)
    } else {
        None
    };
    let stored = stored_map(arguments);
    let request_data = proxy_request_data(call.name, call.arguments);
    let start = call.start_time;
    let result = match tools
        .proxy(VirtualProxyCall {
            name: call.name,
            arguments: &stored,
            logging: log.as_deref(),
        })
        .await
    {
        Ok(result) => result,
        Err(error) => {
            if let Some(handle) = &log {
                let failure = CallFailure::new("HTTPException", &error.detail(), "");
                fire_failure_logging(
                    &**handle,
                    &failure,
                    start,
                    Utc::now().fixed_offset(),
                    Some(auth),
                    &request_data,
                )
                .await;
            }
            return Err(VirtualError::Handler(error));
        }
    };
    let Some(handle) = &log else {
        return Ok(Some(result));
    };
    let result = fire_mcp_tool_call_logging(
        &**handle,
        result,
        start,
        Utc::now().fixed_offset(),
        Some(auth),
        &request_data,
    )
    .await?;
    Ok(Some(result))
}

pub(super) async fn build_logging<Logging>(
    logging: &Logging,
    call: &VirtualCall<'_>,
    arguments: &ToolArguments,
    auth: &UserAPIKeyAuth,
) -> Result<Box<dyn ToolCallLog>, VirtualError<Logging::Error>>
where
    Logging: VirtualLogging,
{
    let request = VirtualLoggingRequest {
        name: call.name,
        arguments,
        auth,
        raw_headers: call.raw_headers,
        client_ip: call.client_ip,
    };
    logging.build(request).await.map_err(VirtualError::Build)
}

// LiteLLM's coerce_top_k: int(value), falling back to the default on anything int() rejects
pub(super) fn coerce_top_k(value: Option<&Json>, default: i64) -> i64 {
    match value {
        Some(Json::Bool(flag)) => i64::from(u8::from(*flag)),
        Some(Json::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().and_then(|value| value.to_i64()))
            .unwrap_or(default),
        Some(Json::Text(text)) => text.trim().parse().unwrap_or(default),
        Some(Json::Null | Json::List(_) | Json::Object(_)) | None => default,
    }
}

pub(super) fn text_field<'call>(
    arguments: &'call ToolArguments,
    field: &str,
) -> Option<&'call str> {
    match arguments.get(field) {
        Some(Json::Text(text)) => Some(text.as_str()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn stored_map(arguments: &ToolArguments) -> BTreeMap<String, StoredJson> {
    arguments
        .iter()
        .map(|(key, value)| (key.clone(), stored_json(value)))
        .collect()
}

pub(super) fn stored_object(value: Option<&Json>) -> BTreeMap<String, StoredJson> {
    match value {
        Some(Json::Object(fields)) => stored_map(fields),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => BTreeMap::new(),
    }
}

fn stored_json(value: &Json) -> StoredJson {
    match value {
        Json::Null => StoredJson::Null,
        Json::Bool(flag) => StoredJson::Bool(*flag),
        Json::Number(number) => StoredJson::Number(number.clone()),
        Json::Text(text) => StoredJson::String(text.clone()),
        Json::List(items) => StoredJson::Array(items.iter().map(stored_json).collect()),
        Json::Object(fields) => StoredJson::Object(stored_map(fields)),
    }
}

fn proxy_request_data(name: &str, arguments: Option<&ToolArguments>) -> RequestData {
    let mut data = RequestData::new();
    data.insert("name".to_owned(), Json::Text(name.to_owned()));
    let value = match arguments {
        Some(map) => Json::Object(map.clone()),
        None => Json::Null,
    };
    data.insert("arguments".to_owned(), value);
    data
}
