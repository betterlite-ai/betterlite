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

    // the list as one consistent read, cloned out so the caller holds no lock
    pub fn entries(&self) -> Vec<SearchToolEntry> {
        let current = self.entries.read().unwrap_or_else(PoisonError::into_inner);
        let mut entries = Vec::with_capacity(current.len());
        for entry in current.iter() {
            entries.push(entry.clone());
        }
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
