use betterlite_models::decisions::Json;
use betterlite_router::router_predicates::JsonMap;
use secrecy::SecretString;

pub const SEARCH_TOOL_ID: &str = "search_tool_id";
pub const SEARCH_TOOL_NAME: &str = "search_tool_name";
pub const LITELLM_PARAMS: &str = "litellm_params";
pub const SEARCH_TOOL_INFO: &str = "search_tool_info";
pub const SEARCH_PROVIDER: &str = "search_provider";
pub const API_KEY: &str = "api_key";
pub const API_BASE: &str = "api_base";
pub const TIMEOUT: &str = "timeout";
pub const MAX_RETRIES: &str = "max_retries";

// SearchToolTypedDict as parse_search_tools leaves it, with every other litellm_params key kept as it was sent
#[derive(Clone, Debug)]
pub struct ConfigSearchTool {
    pub search_tool_id: Option<String>,
    pub search_tool_name: String,
    pub litellm_params: ConfigSearchToolParams,
    pub search_tool_info: Option<Json>,
}

#[derive(Clone, Debug)]
pub struct ConfigSearchToolParams {
    pub search_provider: String,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub extra: JsonMap,
}
