mod call;
mod errors;
mod list;
pub mod ports;
mod tests;

use axum::Router;
use axum::routing::{get, post};

use self::call::{search, search_tools_tool};
use self::list::list_search_tools;
use self::ports::SearchCallState;

// LiteLLM's four search call paths and its two search tool list paths, each behind the normal key check
pub fn routes(state: SearchCallState) -> Router {
    Router::new()
        .route("/v1/search/{search_tool_name}", post(search))
        .route("/search/{search_tool_name}", post(search))
        .route("/v1/search", post(search))
        .route("/search", post(search))
        .route(
            "/v1/search/tools",
            get(list_search_tools).post(search_tools_tool),
        )
        .route(
            "/search/tools",
            get(list_search_tools).post(search_tools_tool),
        )
        .with_state(state)
}
