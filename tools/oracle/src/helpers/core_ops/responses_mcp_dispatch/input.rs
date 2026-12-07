use std::collections::BTreeMap;

use betterlite_core::api::responses_mcp_dispatch::records::DispatchCallParams;
use betterlite_core::api::responses_provider_selection::ParameterMap;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResult;
use betterlite_openai::response_input::{ResponsesInput, ResponsesTool};
use serde::Deserialize;
use serde_json::Value;

// one dispatch case: what the route hands the service plus what every scripted dependency answers
#[derive(Debug, Deserialize)]
pub(crate) struct Input {
    pub(super) request: RequestSpec,
    #[serde(default)]
    pub(super) call: DispatchCallParams,
    #[serde(default)]
    pub(super) tools: Option<Vec<ResponsesTool>>,
    #[serde(default)]
    pub(super) served_names: Vec<String>,
    #[serde(default)]
    pub(super) discovery_tools: Vec<McpTool>,
    #[serde(default)]
    pub(super) tool_server_map: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) refetched_tools: Vec<McpTool>,
    #[serde(default)]
    pub(super) kwargs: ParameterMap,
    #[serde(default)]
    pub(super) file_search: bool,
    #[serde(default)]
    pub(super) skip_mcp_handler: bool,
    #[serde(default)]
    pub(super) script: Script,
}

#[derive(Debug, Deserialize)]
pub(super) struct RequestSpec {
    pub(super) input: ResponsesInput,
    pub(super) model: String,
    #[serde(default)]
    pub(super) previous_response_id: Option<String>,
}

// the answers each scripted port pops in order; an empty script makes the port fail
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(super) struct Script {
    pub(super) responses: Vec<Value>,
    pub(super) search_results: Vec<VectorStoreSearchResult>,
}
