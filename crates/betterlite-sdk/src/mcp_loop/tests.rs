#![cfg(test)]

mod support;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::api::chat_mcp_loop::records::ChatMcpLoopResult;
use betterlite_core::api::responses_mcp_discovery::{AllowedServersRequest, McpToolListing};
use betterlite_core::api::responses_mcp_execute::McpToolExecution;
use betterlite_core::api::responses_mcp_execute::logging::ExecutionLog;
use betterlite_core::api::responses_mcp_selection::ports::{
    McpServerRegistry, ToolsetCatalog, ToolsetPermissionSource,
};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_mcp::rest_access::headers::{ServerAuthHeader, server_auth_header};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::execution::ChatError;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use chrono::{DateTime, Utc};
use futures_util::StreamExt as _;
use futures_util::stream;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;
use tokio::runtime::Builder;
use tokio::time::sleep;
use uuid::Uuid;

use crate::call_setup::RequestMap;
use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::{CallError, plain_error};
use crate::completion_call::error::CompletionCallError;
use crate::completion_call::ports::McpLoopRunner as _;
use crate::completion_request::call::PreparedCompletion;
use crate::mcp_loop::convert::{AuthType, McpServerSettings, resolve_servers};
use crate::mcp_loop::enrich_prepared;
use crate::mcp_loop::error::McpLoopSetupError;
use crate::mcp_loop::outcome::outcome_of_loop;
use crate::mcp_loop::runner::ChatMcpRunner;
use crate::mcp_loop::service::McpService;

use support::{
    RawMcpServer, ScriptedTarget, completion, empty_delta, fixed_clock, kwargs, prepared, runner,
    settings, stream_chunk, stream_content, stream_reply, stream_tool_calls, tool, tool_call,
    transports,
};

fn content_of(answer: &Json) -> String {
    let Some(Json::List(choices)) = support::field(answer, "choices") else {
        panic!("the answer carries choices");
    };
    let message = support::field(&choices[0], "message").expect("the choice carries a message");
    match support::field(message, "content").expect("the message carries content") {
        Json::Text(text) => text.clone(),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            panic!("the content is text")
        }
    }
}

fn provider_fields(answer: &Json) -> Option<&Json> {
    let Some(Json::List(choices)) = support::field(answer, "choices") else {
        return None;
    };
    let message = support::field(choices.first()?, "message")?;
    support::field(message, "provider_specific_fields")
}

fn request_has_text(request: &RequestMap, needle: &str) -> bool {
    serde_json::to_string(request)
        .expect("the request serializes")
        .contains(needle)
}

fn skipped(request: &RequestMap, stream: bool) -> bool {
    request.get("_skip_mcp_handler") == Some(&Json::Bool(true))
        && request.get("stream") == Some(&Json::Bool(stream))
}

fn number(value: f64) -> Json {
    Json::Number(Number::from_f64(value).expect("the number is representable"))
}

fn object(text: &str) -> Json {
    serde_json::from_str(text).expect("the object parses")
}

fn attempt(text: &str) -> Result<ChatMcpRunner, McpLoopSetupError> {
    let entry: McpServerSettings =
        serde_json::from_str(text).map_err(|error| McpLoopSetupError::Invalid {
            server: "fake".to_owned(),
            feature: "server settings",
            value: error.to_string(),
        })?;
    let servers = BTreeMap::from([("fake".to_owned(), entry)]);
    ChatMcpRunner::new(
        servers,
        &transports(),
        fixed_clock,
        ApiLimits::default(),
        support::runtime_handle(),
    )
}

include!("tests/runner_calls.rs");
include!("tests/runner_service.rs");
