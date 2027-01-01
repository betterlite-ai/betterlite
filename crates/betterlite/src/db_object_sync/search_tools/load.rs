use std::sync::Arc;

use betterlite_router::search_tool_routing::entry::SearchToolList;
use betterlite_secret_managers::secret_lookup::TokenScope;

use super::merge::{MergedSearchTool, merge_search_tools, router_entries};
use super::parse::parse_search_tools;
use crate::db_object_sync::DbObjectSync;
use crate::db_object_sync::ports::DbObjectStore;

// _init_search_tools_in_db: read the rows, parse the config snapshot, merge, then replace the router's list when there is one
pub(crate) async fn load_search_tools(sync: &DbObjectSync, db: &dyn DbObjectStore) {
    let database = match db.get_all_search_tools_from_db().await {
        Ok(tools) => tools,
        Err(error) => {
            tracing::error!(
                "litellm.proxy.proxy_server.py::ProxyConfig:_init_search_tools_in_db - {error}"
            );
            return;
        }
    };
    let (config, secrets) = {
        let state = sync.overlay.lock().await;
        let live = state.live_config();
        let lookup = state.secrets.lookup.with_tokens(TokenScope::Shared);
        drop(state);
        let snapshot = live.lock().await.snapshot();
        (snapshot, lookup)
    };
    let environment = sync.environment.lock().await.clone();
    let tools = match parse_search_tools(&config, &secrets, &environment).await {
        Ok(tools) => tools.unwrap_or_default(),
        Err(error) => {
            tracing::error!(
                "litellm.proxy.proxy_server.py::ProxyConfig:_init_search_tools_in_db - {error}"
            );
            return;
        }
    };
    let merged = merge_search_tools(&tools, &database);
    tracing::info!(
        "Loading {} search tool(s) into router ({} from config, {} from database)",
        merged.len(),
        tools.len(),
        database.len()
    );
    install_search_tools(sync.search_tool_router.as_ref(), merged);
}

fn install_search_tools(router: Option<&Arc<SearchToolList>>, merged: Vec<MergedSearchTool>) {
    let count = merged.len();
    let Some(list) = router else {
        tracing::debug!(
            "Router not initialized yet, search tools will be added when router is created"
        );
        return;
    };
    list.replace(router_entries(merged));
    tracing::info!("Successfully loaded {count} search tool(s) into router");
}
