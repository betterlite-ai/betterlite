use std::sync::{Arc, PoisonError, RwLock};

use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Deserialize;
use serde::de::IgnoredAny;

use crate::router_predicates::JsonMap;
use crate::search_tool_routing::error::SearchToolRoutingError;

// litellm_params of one search tool: its provider, its own credentials and every other parameter
#[derive(Debug, Clone, Default, Deserialize)]
pub struct SearchToolParams {
    pub search_provider: Option<String>,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    #[serde(flatten)]
    pub extra: JsonMap,
}

// SearchToolTypedDict: one tool as update_router_search_tools copies it, and nothing else
#[derive(Debug, Clone)]
pub struct SearchToolEntry {
    pub search_tool_id: Option<String>,
    pub search_tool_name: Option<String>,
    pub litellm_params: SearchToolParams,
    pub search_tool_info: Option<Json>,
}

#[derive(Deserialize)]
struct UserTool {
    search_tool_id: Option<String>,
    search_tool_name: Option<String>,
    litellm_params: Option<SearchToolParams>,
    search_tool_info: Option<JsonMap>,
    // Keep only unknown names so a misplaced credential can be reported without its value.
    #[serde(flatten)]
    unknown: IndexMap<String, IgnoredAny>,
}

// Router.__init__ keeps even incomplete tools. Only selection requires a provider.
pub fn search_tools_from_value(value: Json) -> Result<Vec<SearchToolEntry>, UserConfigRefusal> {
    let invalid = |message| UserConfigRefusal::Invalid {
        message,
        param: Some("search_tools".to_owned()),
    };
    let entries = match value {
        Json::Null => return Ok(Vec::new()),
        Json::List(items) => items,
        Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_) => {
            return Err(invalid("search_tools must be a list".to_owned()));
        }
    };
    let wire = serde_json::to_vec(&entries)
        .map_err(|_error| invalid("invalid search_tools".to_owned()))?;
    let mut decoder = serde_json::Deserializer::from_slice(&wire);
    let tools: Vec<UserTool> = serde_path_to_error::deserialize(&mut decoder)
        .map_err(|error| invalid(format!("invalid search_tools{}", error.path())))?;
    let mut result = Vec::with_capacity(tools.len());
    for (index, tool) in tools.into_iter().enumerate() {
        if let Some((field, _)) = tool.unknown.first() {
            return Err(invalid(format!(
                "unsupported search_tools[{index}].{field}"
            )));
        }
        result.push(SearchToolEntry {
            search_tool_id: tool.search_tool_id,
            search_tool_name: tool.search_tool_name,
            litellm_params: tool.litellm_params.unwrap_or_default(),
            search_tool_info: tool.search_tool_info.map(Json::Object),
        });
    }
    Ok(result)
}

// router.search_tools: replaced as a whole, so a reader keeps the snapshot it started from
#[derive(Debug, Default)]
pub struct SearchToolList {
    entries: RwLock<Arc<[SearchToolEntry]>>,
}

impl SearchToolList {
    #[must_use]
    pub fn new(entries: Vec<SearchToolEntry>) -> Self {
        Self {
            entries: RwLock::new(Arc::from(entries)),
        }
    }

    // update_router_search_tools: one swap, and the previous list stays readable by every attempt in flight
    pub fn replace(&self, entries: Vec<SearchToolEntry>) {
        tracing::debug!("Adding {} search tools to router", entries.len());
        let count = entries.len();
        let snapshot = Arc::from(entries);
        let mut current = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        *current = snapshot;
        drop(current);
        tracing::info!("Successfully updated router with {count} search tool(s)");
    }

    // the list as one consistent read, shared out so the caller holds no lock
    pub fn entries(&self) -> Arc<[SearchToolEntry]> {
        let current = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        let entries = Arc::clone(&current);
        drop(current);
        entries
    }

    // the names of every listed tool, for the async_search_with_fallbacks debug line
    pub fn tool_names(&self) -> Vec<Option<String>> {
        let current = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        let mut names = Vec::with_capacity(current.len());
        for entry in current.iter() {
            names.push(entry.search_tool_name.clone());
        }
        drop(current);
        names
    }

    // get_matching_search_tools: every tool whose name is exactly this one, in list order
    pub fn matching(&self, name: &str) -> Result<Vec<SearchToolEntry>, SearchToolRoutingError> {
        let current = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        let matching: Vec<SearchToolEntry> = current
            .iter()
            .filter(|entry| entry.search_tool_name.as_deref() == Some(name))
            .cloned()
            .collect();
        drop(current);
        if matching.is_empty() {
            return Err(SearchToolRoutingError::NotFound {
                name: name.to_owned(),
            });
        }
        Ok(matching)
    }
}
