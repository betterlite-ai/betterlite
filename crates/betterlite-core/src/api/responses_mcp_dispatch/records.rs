use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_models::decisions::Json;
use betterlite_openai::response_input::{ResponsesInput, ResponsesTool};
use serde::{Deserialize, Serialize};

use crate::api::request_principal_metadata::PrincipalFacts;
use crate::api::responses_create::bridge::Created;
use crate::api::responses_file_search_loop::ResponsesFileSearchLoopResult;
use crate::api::responses_file_search_loop::records::SearchAuthorization;
use crate::api::responses_mcp_discovery::records::McpRequestContext;
use crate::api::responses_mcp_followup::records::StreamingAuth;
use crate::api::responses_mcp_stream_round::round::ResponsesMcpStreamRound;
use crate::api::responses_provider_selection::ParameterMap;

// the client-side auth header name a resolved gateway setting supplies
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchSettings {
    pub client_side_auth_header_name: String,
}

// the create arguments LiteLLM forwards beside the named parameters
#[derive(Debug, Clone)]
pub struct DispatchRequest {
    pub input: ResponsesInput,
    pub model: String,
    pub previous_response_id: Option<String>,
}

// a bool on the create call; the newtype keeps struct_excessive_bools off the four-flag record
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct CallFlag(pub bool);

// aresponses_api_with_mcp's named parameters before its own call_params dict (main.py:157-L186)
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct DispatchCallParams {
    pub include: Option<Json>,
    pub instructions: Option<String>,
    pub max_output_tokens: Option<i64>,
    pub prompt: Option<Json>,
    pub metadata: Option<Json>,
    pub parallel_tool_calls: Option<CallFlag>,
    pub reasoning: Option<Json>,
    pub store: Option<CallFlag>,
    pub background: Option<CallFlag>,
    pub stream: Option<CallFlag>,
    pub temperature: Option<f64>,
    pub text: Option<Json>,
    pub tool_choice: Option<Json>,
    pub top_p: Option<f64>,
    pub truncation: Option<String>,
    pub user: Option<String>,
    pub extra_headers: Option<Json>,
    pub extra_query: Option<Json>,
    pub extra_body: Option<Json>,
    pub timeout: Option<f64>,
    pub custom_llm_provider: Option<String>,
}

// _process_mcp_tools_without_openai_transform's answer, already fetched and deduplicated by B949
#[derive(Clone)]
pub struct DispatchDiscovery {
    pub context: McpRequestContext<UserAPIKeyAuth>,
    pub tools: Vec<McpTool>,
    pub tool_server_map: BTreeMap<String, String>,
}

// what tool execution reads beside the discovery context
#[derive(Debug, Clone, Default)]
pub struct DispatchExecution {
    pub principal: PrincipalFacts,
    pub search: SearchAuthorization,
    pub tags: Vec<String>,
    pub guardrail_context: BTreeMap<String, Json>,
    pub proxy_logging: bool,
    pub key_header_name: Option<String>,
    pub upstream_header_names: Vec<String>,
}

// responses_api_provider_config.supports_native_file_search() (main.py:1075-L1079)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSearchProvider {
    pub supports_native_file_search: bool,
}

// the four extra parameters _responses_try_dispatch_emulated_file_search forwards (main.py:1094-L1112)
#[derive(Debug, Clone, Default)]
pub struct FileSearchCallParams {
    pub service_tier: Option<String>,
    pub safety_identifier: Option<String>,
    pub text_format: Option<Json>,
    pub allowed_openai_params: Option<Vec<String>>,
}

// _has_file_search_tool's already computed bool and the provider facts the emulated arm reads
#[derive(Debug, Clone, Default)]
pub struct FileSearchDispatch {
    pub has_file_search_tool: bool,
    pub provider: Option<FileSearchProvider>,
    pub use_chat_completions_api: bool,
    pub call: FileSearchCallParams,
}

// one create call the dispatch asks the base service or the file search loop to make
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DispatchCall {
    pub input: ResponsesInput,
    pub model: String,
    pub tools: Option<Vec<ResponsesTool>>,
    pub previous_response_id: Option<String>,
    pub params: ParameterMap,
}

// the typed seam B080 feeds and B955 reads; discovery and policy arrive already resolved
pub struct ResponsesMcpDispatchInput {
    pub request: DispatchRequest,
    pub call: DispatchCallParams,
    pub kwargs: ParameterMap,
    pub tools: Option<Vec<ResponsesTool>>,
    pub served_names: Vec<String>,
    pub discovery: DispatchDiscovery,
    pub refetched_tools: Vec<McpTool>,
    pub auth: StreamingAuth,
    pub execution: DispatchExecution,
    pub file_search: FileSearchDispatch,
    pub skip_mcp_handler: bool,
}

// one verbose_logger record the dispatch emitted, in the order it emitted it
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchDiagnostic {
    pub level: String,
    pub message: String,
}

pub enum ResponsesMcpDispatchResult {
    Direct,
    Handled(Box<ResponsesMcpHandled>),
    FileSearch(Box<ResponsesFileSearchLoopResult>),
}

pub struct ResponsesMcpHandled {
    pub answer: ResponsesMcpAnswer,
    pub diagnostics: Vec<DispatchDiagnostic>,
}

pub enum ResponsesMcpAnswer {
    Created(Created<()>),
    Streaming(Box<ResponsesMcpStreaming>),
}

// the iterator B955 hands back when the stream and gateway branch answers first (main.py:244-L271)
pub struct ResponsesMcpStreaming {
    pub round: ResponsesMcpStreamRound,
}
