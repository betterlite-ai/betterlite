mod ports;
mod script;
mod views;

use std::time::Duration;

use betterlite_config::sections::responses_mcp_execute::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::messages_mcp::error::MessagesMcpError;
use betterlite_core::api::messages_mcp::service::MessagesMcp;
use betterlite_core::api::messages_mcp::{MessagesMcpBody, MessagesMcpInput};
use betterlite_core::api::messages_native_call::records::{McpExpansionCall, MessagesForwardCall};
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::responses_mcp_discovery::records::{DiscoveryRequest, DiscoverySettings};
use betterlite_core::api::responses_mcp_discovery::service::ResponsesMcpDiscovery;
use betterlite_core::api::responses_mcp_execute::ResponsesMcpExecute;
use betterlite_core::api::responses_mcp_selection::records::{
    SelectionDiagnostic, SelectionSettings,
};
use betterlite_core::api::responses_mcp_selection::selection::ResponsesMcpSelection;
use betterlite_mcp::client::tools::result::CallToolResult;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use indexmap::IndexMap;
use serde::Deserialize;
use tokio::runtime::Builder;

use self::ports::{Catalog, Listing, Permissions, Registry, ScriptError};
use self::script::Script;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    call: CallInput,
    #[serde(default)]
    servers: Vec<MCPServer>,
    #[serde(default)]
    allowed_server_ids: Vec<String>,
    #[serde(default)]
    fetched_tools: Vec<McpTool>,
    replies: Vec<Json>,
    #[serde(default)]
    container: Option<Json>,
    response: CallToolResult,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CallInput {
    model: String,
    max_tokens: i64,
    messages: Vec<Json>,
    #[serde(default)]
    tools: Option<Vec<Json>>,
    #[serde(default)]
    stream: bool,
    #[serde(default)]
    temperature: Option<f64>,
}

#[derive(Debug, thiserror::Error)]
enum ExpansionError {
    #[error(transparent)]
    Run(#[from] MessagesMcpError<ScriptError>),
    #[error("the oracle never scripts a streaming messages response")]
    Stream,
    #[error(transparent)]
    Encode(#[from] serde_json::Error),
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .or_value_error()?;
        runtime.block_on(expand(input)).or_value_error()
    }
}

async fn expand(input: &Input) -> Result<serde_json::Value, ExpansionError> {
    let script = Script::new(input);
    let selection = ResponsesMcpSelection {
        registry: Registry::new(input),
        toolsets: Catalog,
        permissions: Permissions,
        settings: SelectionSettings::default(),
        limits: ApiLimits::default(),
    };
    let discovery = ResponsesMcpDiscovery::new(
        Listing::new(input),
        Permissions,
        Registry::new(input),
        DiscoverySettings {
            header_name: "x-mcp-auth".to_owned(),
            tags: SelectionSettings::default(),
        },
        ApiLimits::default(),
    );
    let execute = ResponsesMcpExecute {
        port: &script,
        logging: &script,
        settings: Settings::default(),
        limits: ApiLimits::default(),
        prefixes: PrefixPolicy::default(),
        timeout: Duration::from_secs(5),
    };
    let service = MessagesMcp {
        selection: &selection,
        discovery: &discovery,
        execute: &execute,
        calls: &script,
        limits: ApiLimits::default(),
    };
    let result = service.run(&messages_input(input)).await?;
    let MessagesMcpBody::Response(response) = result.body else {
        return Err(ExpansionError::Stream);
    };
    views::answer(&script, response, capped(result.diagnostics)).map_err(ExpansionError::Encode)
}

fn messages_input(input: &Input) -> MessagesMcpInput {
    MessagesMcpInput {
        call: McpExpansionCall {
            call: forward_call(input),
            container: input.container.clone(),
        },
        discovery: DiscoveryRequest {
            secret_fields: None,
            user_api_key_auth: None,
            metadata: None,
            litellm_metadata: None,
            litellm_params: None,
            proxy_server_request: None,
            litellm_trace_id: None,
            litellm_call_id: Some("oracle-call".to_owned()),
            model: None,
            guardrails: None,
            guardrail_config: None,
        },
        permission_context: None,
        principal: PrincipalFacts::default(),
        proxy_logging: false,
        key_header_name: None,
        upstream_header_names: Vec::new(),
    }
}

fn forward_call(input: &Input) -> MessagesForwardCall {
    MessagesForwardCall {
        model: input.call.model.clone(),
        max_tokens: input.call.max_tokens,
        messages: input.call.messages.clone(),
        metadata: None,
        stop_sequences: None,
        stream: input.call.stream,
        system: None,
        temperature: input.call.temperature,
        thinking: None,
        tool_choice: None,
        tools: input.call.tools.clone(),
        top_k: None,
        top_p: None,
        api_key: None,
        api_base: None,
        client: None,
        custom_llm_provider: "anthropic".to_owned(),
        is_async: false,
        kwargs: IndexMap::new(),
    }
}

// only the loop's own warning is compared; selection and discovery debug lines stay out of the case answer
fn capped(diagnostics: Vec<SelectionDiagnostic>) -> Vec<SelectionDiagnostic> {
    diagnostics
        .into_iter()
        .filter(|diagnostic| diagnostic.message.starts_with(CAP_PREFIX))
        .collect()
}

const CAP_PREFIX: &str = "MCP tool loop hit its ";
