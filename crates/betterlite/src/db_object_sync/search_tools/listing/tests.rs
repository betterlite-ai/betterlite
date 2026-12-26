#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::search_tool_routes::state::ConfigSearchTools as _;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use secrecy::ExposeSecret as _;
use tokio::sync::Mutex as AsyncMutex;

use super::ProxyConfigSearchTools;
use crate::db_object_sync::tests::support::config_map;

type Loaded = Result<BTreeMap<String, JsonValue>, ConfigOverlayPortError>;

// get_config's answer: the file and the stored rows a reload merged, or the reload's failure
struct LoadedConfig(Loaded);

#[async_trait]
impl ConfigOverlayPort for LoadedConfig {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        self.0.clone().map(ConfigWithBaseline::from_values)
    }

    async fn serve_pass_through_endpoints(
        &self,
        _db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        Ok(())
    }
}

fn reader(loaded: Loaded) -> ProxyConfigSearchTools {
    let environment = BTreeMap::from([("TAVILY_KEY".to_owned(), "tvly-from-env".to_owned())]);
    ProxyConfigSearchTools {
        overlay: Arc::new(LoadedConfig(loaded)),
        secrets: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment)),
    }
}

const TWO_TOOLS: &str = r#"{"search_tools": [
    {"search_tool_name": "web", "litellm_params": {"search_provider": "tavily", "api_key": "os.environ/TAVILY_KEY", "timeout": 5, "max_retries": 2}},
    {"search_tool_name": "docs", "search_tool_id": "docs-id", "litellm_params": {"search_provider": "exa_ai", "api_base": "https://exa.example"}, "search_tool_info": {"description": "Docs search"}}
]}"#;

#[tokio::test]
async fn config_tools_list_the_loaded_search_tools_in_file_order() {
    let tools = reader(Ok(config_map(TWO_TOOLS)))
        .search_tools()
        .await
        .unwrap();
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool.search_tool_name.as_str())
        .collect();
    assert_eq!(names, ["web", "docs"]);
    let web = &tools[0].litellm_params;
    assert_eq!(web.search_provider, "tavily");
    let key = web.api_key.as_ref().unwrap();
    assert_eq!(key.0.expose_secret(), "tvly-from-env");
    assert_eq!(web.timeout.as_ref().unwrap().to_string(), "5");
    assert_eq!(web.max_retries, Some(2));
    assert!(web.api_base.is_none());
    assert!(tools[0].search_tool_info.is_none());
    let docs = &tools[1];
    assert_eq!(docs.search_tool_id.as_deref(), Some("docs-id"));
    assert_eq!(
        docs.litellm_params.api_base.as_deref(),
        Some("https://exa.example")
    );
    assert!(docs.litellm_params.api_key.is_none());
    let info = docs.search_tool_info.as_ref().unwrap();
    assert_eq!(info.len(), 1);
    assert!(info.contains_key("description"));
    assert!(docs.created_at.is_none());
    assert!(docs.updated_at.is_none());
}

#[tokio::test]
async fn config_tools_fall_back_to_the_general_settings_list() {
    let config = config_map(
        r#"{"search_tools": [], "general_settings": {"search_tools": [
            {"search_tool_name": "nested", "litellm_params": {"search_provider": "brave"}}
        ]}}"#,
    );
    let tools = reader(Ok(config)).search_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].search_tool_name, "nested");
}

#[tokio::test]
async fn config_tools_are_none_when_the_config_has_none() {
    let config = config_map(r#"{"general_settings": {"master_key": "sk-1"}}"#);
    let tools = reader(Ok(config)).search_tools().await.unwrap();
    assert!(tools.is_empty());
}

#[tokio::test]
async fn config_tools_report_a_failed_config_read() {
    let error = reader(Err(ConfigOverlayPortError::DatabaseUnavailable))
        .search_tools()
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "the config could not be read: the config database is not reachable"
    );
}

#[tokio::test]
async fn config_tools_report_a_search_tools_value_that_is_no_list() {
    let config = config_map(r#"{"search_tools": {"search_tool_name": "web"}}"#);
    let error = reader(Ok(config)).search_tools().await.unwrap_err();
    assert_eq!(error.to_string(), "search_tools must be a list");
}

#[tokio::test]
async fn config_tools_list_an_empty_search_tool_info_as_none() {
    let config = config_map(
        r#"{"search_tools": [
            {"search_tool_name": "empty", "litellm_params": {"search_provider": "tavily"}, "search_tool_info": {}},
            {"search_tool_name": "filled", "litellm_params": {"search_provider": "tavily"}, "search_tool_info": {"description": "kept"}}
        ]}"#,
    );
    let tools = reader(Ok(config)).search_tools().await.unwrap();
    assert!(tools[0].search_tool_info.is_none());
    let filled = tools[1].search_tool_info.as_ref().unwrap();
    assert!(filled.contains_key("description"));
}
