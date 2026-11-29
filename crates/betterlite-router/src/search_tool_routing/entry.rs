use std::sync::{Arc, PoisonError, RwLock};

use betterlite_models::decisions::Json;
use secrecy::SecretString;

use crate::router_predicates::JsonMap;
use crate::search_tool_routing::error::SearchToolRoutingError;

// litellm_params of one search tool: its provider, its own credentials and every other parameter
#[derive(Debug, Clone)]
pub struct SearchToolParams {
    pub search_provider: Option<String>,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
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

// router.search_tools: replaced as a whole, so a reader keeps the snapshot it started from
#[derive(Debug, Default)]
pub struct SearchToolList {
    entries: RwLock<Arc<Vec<SearchToolEntry>>>,
}

impl SearchToolList {
    #[must_use]
    pub fn new(entries: Vec<SearchToolEntry>) -> Self {
        Self {
            entries: RwLock::new(Arc::new(entries)),
        }
    }

    // update_router_search_tools: one swap, and the previous list stays readable by every attempt in flight
    pub fn replace(&self, entries: Vec<SearchToolEntry>) {
        tracing::debug!("Adding {} search tools to router", entries.len());
        let count = entries.len();
        let snapshot = Arc::new(entries);
        let mut current = self.entries.write().unwrap_or_else(PoisonError::into_inner);
        *current = snapshot;
        drop(current);
        tracing::info!("Successfully updated router with {count} search tool(s)");
    }

    #[must_use]
    pub fn snapshot(&self) -> Arc<Vec<SearchToolEntry>> {
        let current = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&current)
    }

    // get_matching_search_tools: every tool whose name is exactly this one, in list order
    pub fn matching(&self, name: &str) -> Result<Vec<SearchToolEntry>, SearchToolRoutingError> {
        let entries = self.snapshot();
        let matching: Vec<SearchToolEntry> = entries
            .iter()
            .filter(|entry| entry.search_tool_name.as_deref() == Some(name))
            .cloned()
            .collect();
        if matching.is_empty() {
            return Err(SearchToolRoutingError::NotFound {
                name: name.to_owned(),
            });
        }
        Ok(matching)
    }
}
