use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_db::mcp_stored_contracts::JsonValue as StoredJson;
use betterlite_db::mcp_stored_contracts::secret::StoredSecret;
use betterlite_db::search_tools::convert::tool::{SearchTool, SearchToolParams};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_mcp::search_tool_routes::state::{ConfigSearchTools, PortError, PortFuture};
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use serde::Deserialize;
use serde_json::Number;
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

use super::config::ConfigSearchTool;
use super::error::SearchToolsError;
use super::parse::parse_search_tools;

mod tests;

// list_search_tools reads `await proxy_config.get_config()`, the file and the stored rows, then parse_search_tools
pub struct ProxyConfigSearchTools {
    pub overlay: Arc<dyn ConfigOverlayPort>,
    pub secrets: Arc<SecretLookup>,
    pub environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
}

#[derive(Debug, Error)]
pub enum ConfigToolsError {
    #[error("the config could not be read: {0}")]
    Config(#[source] ConfigOverlayPortError),
    #[error("{0}")]
    Parse(#[source] SearchToolsError),
    #[error("search tool {name} does not fit the search tool record: {source}")]
    Record {
        name: String,
        #[source]
        source: serde_json::Error,
    },
}

// the stored record holds timeout and max_retries of the extra litellm_params and no other key
#[derive(Deserialize)]
struct RetryParams {
    #[serde(default)]
    timeout: Option<Number>,
    #[serde(default)]
    max_retries: Option<i64>,
}

type StoredInfo = BTreeMap<String, StoredJson>;

impl ConfigSearchTools for ProxyConfigSearchTools {
    fn search_tools(&self) -> PortFuture<'_, Vec<SearchTool>, PortError> {
        Box::pin(async move {
            self.configured().await.map_err(|error| PortError {
                source: Box::new(error),
            })
        })
    }
}

impl ProxyConfigSearchTools {
    async fn configured(&self) -> Result<Vec<SearchTool>, ConfigToolsError> {
        let config = self
            .overlay
            .reload_config()
            .await
            .map_err(ConfigToolsError::Config)?;
        let environment = self.environment.lock().await.clone();
        let parsed = parse_search_tools(&config.values, &self.secrets, &environment)
            .await
            .map_err(ConfigToolsError::Parse)?;
        parsed
            .unwrap_or_default()
            .into_iter()
            .map(stored_tool)
            .collect()
    }
}

// a config tool carries no id or timestamps, and its secrets arrive already resolved
fn stored_tool(tool: ConfigSearchTool) -> Result<SearchTool, ConfigToolsError> {
    let (retry, search_tool_info) =
        stored_extras(&tool).map_err(|source| ConfigToolsError::Record {
            name: tool.search_tool_name.clone(),
            source,
        })?;
    let params = tool.litellm_params;
    Ok(SearchTool {
        search_tool_id: tool.search_tool_id,
        search_tool_name: tool.search_tool_name,
        litellm_params: SearchToolParams {
            search_provider: params.search_provider,
            api_key: params.api_key.map(StoredSecret),
            api_base: params.api_base,
            timeout: retry.timeout,
            max_retries: retry.max_retries,
        },
        search_tool_info,
        created_at: None,
        updated_at: None,
    })
}

// the stored JSON decodes from text only, so the config values pass through their JSON text
fn stored_extras(
    tool: &ConfigSearchTool,
) -> Result<(RetryParams, Option<StoredInfo>), serde_json::Error> {
    let retry = serde_json::from_value(serde_json::to_value(&tool.litellm_params.extra)?)?;
    let info: Option<StoredInfo> = match &tool.search_tool_info {
        Some(info) => Some(serde_json::from_str(&serde_json::to_string(info)?)?),
        None => None,
    };
    // list_search_tools sends `dict(config_tool_info) if config_tool_info else None`, so an empty map lists as null
    Ok((retry, info.filter(|decoded| !decoded.is_empty())))
}
