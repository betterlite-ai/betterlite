use std::sync::{Arc, PoisonError, RwLock};

use betterlite_core::api::user_router_ports::UserConfigRefusal;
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

// Router.__init__ keeps even incomplete tools. Only selection requires a provider.
pub fn search_tools_from_value(value: Json) -> Result<Vec<SearchToolEntry>, UserConfigRefusal> {
    match value {
        Json::Null => Ok(Vec::new()),
        Json::List(entries) => entries.into_iter().map(user_entry).collect(),
        Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_) => {
            Err(invalid("must be a list"))
        }
    }
}

fn user_entry(entry: Json) -> Result<SearchToolEntry, UserConfigRefusal> {
    let Json::Object(mut fields) = entry else {
        return Err(invalid("entries must be objects"));
    };
    let mut params = match fields.shift_remove("litellm_params") {
        None | Some(Json::Null) => JsonMap::new(),
        Some(Json::Object(params)) => params,
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(invalid("litellm_params must be an object"));
        }
    };
    let search_tool_info = match fields.shift_remove("search_tool_info") {
        None | Some(Json::Null) => None,
        Some(info @ Json::Object(_)) => Some(info),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            return Err(invalid("search_tool_info must be an object"));
        }
    };
    Ok(SearchToolEntry {
        search_tool_id: take_text(&mut fields, "search_tool_id")?,
        search_tool_name: take_text(&mut fields, "search_tool_name")?,
        litellm_params: SearchToolParams {
            search_provider: take_text(&mut params, "search_provider")?,
            api_key: take_text(&mut params, "api_key")?.map(SecretString::from),
            api_base: take_text(&mut params, "api_base")?,
            extra: params,
        },
        search_tool_info,
    })
}

fn take_text(fields: &mut JsonMap, key: &str) -> Result<Option<String>, UserConfigRefusal> {
    match fields.shift_remove(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text)),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(invalid(&format!("{key} must be a string")))
        }
    }
}

fn invalid(detail: &str) -> UserConfigRefusal {
    UserConfigRefusal::Invalid {
        message: format!("search_tools {detail}"),
        param: Some("search_tools".to_owned()),
    }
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
