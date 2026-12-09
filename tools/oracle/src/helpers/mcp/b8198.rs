mod harness;

use std::collections::BTreeMap;
use std::io;

use self::harness::Harness;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::client::tools::result::{CallToolResult, ContentBlock, ToolCallResult};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_mcp::mcp::hook_payloads::ToolArguments;
use betterlite_server_mcp::mcp::ops_execution::error::ExecutionError;
use betterlite_server_mcp::mcp::ops_execution::types::{Call, RequestData};
use betterlite_server_mcp::mcp::upstream_auth::RawHeaders;
use chrono::DateTime;
use serde::Deserialize;
use serde_json::json;
use tokio::runtime::Builder;

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum LocalReply {
    Text,
    UpstreamAuth,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpstreamAuthReply {
    status: u16,
    www_authenticate: Option<String>,
    server_name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    name: String,
    allowed: Vec<MCPServer>,
    servers: Vec<MCPServer>,
    owners: BTreeMap<String, String>,
    requested_server_id: Option<String>,
    local: Option<LocalReply>,
    upstream_auth: Option<UpstreamAuthReply>,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        runtime.block_on(answer(input))
    }
}

async fn answer(input: &Input) -> HelperResult {
    let wiring = Harness::new(input);
    let operations = wiring.operations(input);
    let arguments = ToolArguments::new();
    let raw: &RawHeaders = &[];
    let request_data = RequestData::new();
    let start_time = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").or_value_error()?;
    let call = Call {
        name: &input.name,
        arguments: &arguments,
        allowed_servers: &input.allowed,
        requested_server_id: input.requested_server_id.as_deref(),
        auth: None,
        mcp_auth_header: None,
        server_auth_headers: None,
        oauth2_headers: None,
        raw_headers: raw,
        client_ip: None,
        root_path: "/",
        scalar_root_path: "/",
        guardrail_context: None,
        request_data: &request_data,
        wire_compat: WireCompat::Legacy,
        start_time,
    };
    let answer = match operations.execute_mcp_tool(call).await {
        Ok(result) => complete_answer(&result),
        Err(error) => error_answer(&error),
    };
    Ok(json!({"answer": answer}))
}

fn complete_answer(result: &ToolCallResult) -> JsonValue {
    match result {
        ToolCallResult::Complete(complete) => json!({
            "outcome": "complete",
            "text": first_text(complete),
            "is_error": complete.is_error,
        }),
        ToolCallResult::InputRequired(..) => json!({"outcome": "input_required"}),
    }
}

fn error_answer(error: &ExecutionError<io::Error>) -> JsonValue {
    if let ExecutionError::UpstreamAuth(upstream) = error {
        return json!({
            "outcome": "upstream_auth",
            "status": upstream.status_code,
            "www_authenticate": upstream.www_authenticate,
            "server_name": upstream.server_name,
        });
    }
    error.http_response().map_or_else(
        || {
            json!({
                "outcome": "other",
                "message": error.to_string(),
            })
        },
        |response| {
            json!({
                "outcome": "http",
                "status": response.status,
                "detail": response.detail,
            })
        },
    )
}

fn first_text(result: &CallToolResult) -> Option<String> {
    result.content.iter().find_map(|block| match block {
        ContentBlock::Text(text) => Some(text.text.clone()),
        ContentBlock::Image(_)
        | ContentBlock::Audio(_)
        | ContentBlock::ResourceLink(_)
        | ContentBlock::Resource(_) => None,
    })
}
