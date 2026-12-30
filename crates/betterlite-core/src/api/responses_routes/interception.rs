use async_trait::async_trait;
use betterlite_models::controls::json_value::JsonValue;

use crate::api::responses_create::error::InterceptionError;
use crate::api::responses_create::interception::{
    CreateInterception, DispatchArgs, FileSearchArgs, InterceptionResult,
};

// LiteLLM_Proxy_MCP_Handler.LITELLM_PROXY_MCP_SERVER_URL
const GATEWAY_PREFIX: &str = "litellm_proxy";
const MCP_PATH: &str = "/mcp/";

pub const MCP_ENTRY: &str = "responses_mcp_gateway";
pub const FILE_SEARCH_ENTRY: &str = "responses_emulated_file_search";

// The entry a refusal names, so the route answers DispatchError::NotBuilt for exactly these two arms
#[must_use]
pub fn refusal_entry(error: &InterceptionError) -> Option<&'static str> {
    match error.message.as_str() {
        MCP_ENTRY => Some(MCP_ENTRY),
        FILE_SEARCH_ENTRY => Some(FILE_SEARCH_ENTRY),
        _ => None,
    }
}

// A caller can use this interception when it has no gateway or file-search ports.
pub struct RefusingInterception;

#[async_trait]
impl<Context: Send + 'static> CreateInterception<Context> for RefusingInterception {
    fn mcp_requested(&self, tools: Option<&[JsonValue]>) -> bool {
        tools.is_some_and(|entries| entries.iter().any(names_gateway))
    }

    async fn mcp(
        &self,
        _args: &DispatchArgs<'_>,
        _context: Context,
    ) -> InterceptionResult<Context> {
        Err(refusal(MCP_ENTRY))
    }

    async fn file_search(
        &self,
        _args: &FileSearchArgs<'_>,
        _context: Context,
    ) -> InterceptionResult<Context> {
        Err(refusal(FILE_SEARCH_ENTRY))
    }
}

pub(crate) fn refusal(entry: &str) -> InterceptionError {
    InterceptionError {
        message: entry.to_owned(),
        source: None,
    }
}

// _should_use_litellm_mcp_gateway: an explicit litellm_proxy URL or an http(s) URL ending /mcp/<name>
fn names_gateway(tool: &JsonValue) -> bool {
    let JsonValue::Object(fields) = tool else {
        return false;
    };
    if !matches!(fields.get("type"), Some(JsonValue::Text(kind)) if kind == "mcp") {
        return false;
    }
    let Some(JsonValue::Text(url)) = fields.get("server_url") else {
        return false;
    };
    url.starts_with(GATEWAY_PREFIX) || proxy_path_mcp_name(url).is_some()
}

fn proxy_path_mcp_name(url: &str) -> Option<&str> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return None;
    }
    let (_before, name) = url.rsplit_once(MCP_PATH)?;
    (!name.is_empty() && !name.contains('/')).then_some(name)
}
