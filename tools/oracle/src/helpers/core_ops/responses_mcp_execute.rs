mod script;

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::responses_mcp_execute::records::CallContext;
use betterlite_core::api::responses_mcp_execute::{ResponsesMcpExecute, ResponsesMcpExecuteInput};
use betterlite_core::api::responses_mcp_tool_selection::McpToolCall;
use betterlite_core::api::responses_parameters::mcp_headers::McpHeaders;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use serde::Deserialize;
use tokio::runtime::Builder;

use self::script::{Output, Script};
use betterlite_core::api::responses_mcp_execute::ResponsesMcpExecuteResult;
use betterlite_core::api::responses_mcp_execute::error::ExecuteError;
use std::fmt::Display;

#[derive(Deserialize)]
pub(crate) struct Input {
    tool_server_map: BTreeMap<String, String>,
    tool_calls: Vec<BTreeMap<String, Json>>,
    response: CallToolResult,
    status: Option<u16>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(failure)?;
        let script = Script {
            input,
            effects: Mutex::new(Vec::new()),
        };
        let mut output = runtime.block_on(execute(&script)).map_err(failure)?;
        if input.status.is_some() {
            for result in &mut output.tool_results {
                if result.result.starts_with("Tool call failed:") {
                    "failure".clone_into(&mut result.result);
                }
            }
        }
        let effects = script.effects.into_inner().map_err(failure)?;
        serde_json::to_value(Output {
            effects,
            tool_results: output.tool_results,
        })
        .map_err(failure)
    }
}

fn failure<Failure>(error: Failure) -> Box<HelperError>
where
    Failure: Display,
{
    Box::new(HelperError {
        class: "McpExecute".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message: error.to_string(),
    })
}

async fn execute(script: &Script<'_>) -> Result<ResponsesMcpExecuteResult, ExecuteError> {
    let input = script.input;
    let context = CallContext {
        auth: None,
        principal: PrincipalFacts::default(),
        call_id: Some("oracle-call".to_owned()),
        trace_id: None,
        tags: Vec::new(),
        guardrail_context: BTreeMap::new(),
        proxy_logging: true,
        key_header_name: None,
        upstream_header_names: Vec::new(),
    };
    let headers = McpHeaders {
        auth_header: None,
        server_auth_headers: None,
        oauth2_headers: None,
        raw_headers: None,
    };
    let calls: Vec<McpToolCall> = input
        .tool_calls
        .iter()
        .cloned()
        .map(McpToolCall::Fields)
        .collect();
    service_call(
        script,
        &ResponsesMcpExecuteInput {
            tool_server_map: &input.tool_server_map,
            tool_calls: &calls,
            headers: &headers,
            context: &context,
        },
    )
    .await
}

async fn service_call(
    script: &Script<'_>,
    input: &ResponsesMcpExecuteInput<'_>,
) -> Result<ResponsesMcpExecuteResult, ExecuteError> {
    let service = ResponsesMcpExecute {
        port: script,
        logging: script,
        settings: Settings::default(),
        limits: ApiLimits::default(),
        prefixes: PrefixPolicy::default(),
        timeout: Duration::from_secs(5),
    };
    service.execute(input).await
}
