use std::collections::BTreeSet;

use betterlite_db::search_tools::convert::tool::SearchTool as StoredSearchTool;
use betterlite_models::decisions::Json;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, SearchToolParams};

use super::config::{ConfigSearchTool, MAX_RETRIES, TIMEOUT};
use crate::db_object_sync::json::decision_json;

// A config tool carries its secrets already resolved, and a database row carries the stored ones
pub enum MergedSearchTool {
    Config(ConfigSearchTool),
    Database(StoredSearchTool),
}

// _merge_config_and_db_search_tools: a config tool is kept only when no database row carries its name, then every row follows
#[must_use]
pub fn merge_search_tools(
    config: &[ConfigSearchTool],
    database: &[StoredSearchTool],
) -> Vec<MergedSearchTool> {
    let database_names: BTreeSet<&str> = database
        .iter()
        .map(|tool| tool.search_tool_name.as_str())
        .collect();
    let mut merged = Vec::new();
    for tool in config {
        if !database_names.contains(tool.search_tool_name.as_str()) {
            merged.push(MergedSearchTool::Config(tool.clone()));
        }
    }
    for tool in database {
        merged.push(MergedSearchTool::Database(tool.clone()));
    }
    merged
}

// update_router_search_tools: each merged tool becomes the four fields the router keeps, litellm_params keys included
#[must_use]
pub fn router_entries(merged: Vec<MergedSearchTool>) -> Vec<SearchToolEntry> {
    merged
        .into_iter()
        .map(|tool| match tool {
            MergedSearchTool::Config(config) => config_entry(&config),
            MergedSearchTool::Database(database) => database_entry(&database),
        })
        .collect()
}

fn config_entry(tool: &ConfigSearchTool) -> SearchToolEntry {
    SearchToolEntry {
        search_tool_id: tool.search_tool_id.clone(),
        search_tool_name: Some(tool.search_tool_name.clone()),
        litellm_params: SearchToolParams {
            search_provider: Some(tool.litellm_params.search_provider.clone()),
            api_key: tool.litellm_params.api_key.clone(),
            api_base: tool.litellm_params.api_base.clone(),
            extra: tool.litellm_params.extra.clone(),
        },
        search_tool_info: tool.search_tool_info.clone(),
    }
}

fn database_entry(tool: &StoredSearchTool) -> SearchToolEntry {
    let mut extra = JsonMap::new();
    if let Some(timeout) = &tool.litellm_params.timeout {
        extra.insert(String::from(TIMEOUT), Json::Number(timeout.clone()));
    }
    if let Some(retries) = tool.litellm_params.max_retries {
        extra.insert(
            String::from(MAX_RETRIES),
            Json::Number(serde_json::Number::from(retries)),
        );
    }
    let search_tool_info = tool.search_tool_info.as_ref().map(|info| {
        Json::Object(
            info.iter()
                .map(|(key, value)| (key.clone(), decision_json(value)))
                .collect(),
        )
    });
    SearchToolEntry {
        search_tool_id: tool.search_tool_id.clone(),
        search_tool_name: Some(tool.search_tool_name.clone()),
        litellm_params: SearchToolParams {
            search_provider: Some(tool.litellm_params.search_provider.clone()),
            api_key: tool
                .litellm_params
                .api_key
                .as_ref()
                .map(|secret| secret.0.clone()),
            api_base: tool.litellm_params.api_base.clone(),
            extra,
        },
        search_tool_info,
    }
}
