use std::future::ready;

use axum::Json as AxumJson;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_error::envelope::DetailBody;
use betterlite_models::decisions::Json;
use betterlite_router::search_tool_routing::entry::SearchToolEntry;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::error_body::unauthenticated;
use serde::Serialize;

use super::ports::SearchCallState;

pub(super) async fn list_search_tools(
    State(state): State<SearchCallState>,
    caller: Option<Extension<AuthContext>>,
) -> Response {
    if caller.is_none() {
        return unauthenticated();
    }
    let entries = match state.source.entries() {
        Ok(entries) => entries,
        Err(error) => {
            tracing::error!("Error listing search tools: {error}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                AxumJson(DetailBody {
                    detail: Json::Text(error.to_string()),
                }),
            )
                .into_response();
        }
    };
    let data: Vec<SearchToolItem> = entries.iter().map(search_tool_item).collect();
    let body = SearchToolListBody {
        object: "list",
        data,
    };
    ready((StatusCode::OK, AxumJson(body)).into_response()).await
}

#[derive(Serialize)]
struct SearchToolListBody {
    object: &'static str,
    data: Vec<SearchToolItem>,
}

#[derive(Serialize)]
struct SearchToolItem {
    search_tool_name: Option<String>,
    search_provider: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

fn search_tool_item(entry: &SearchToolEntry) -> SearchToolItem {
    SearchToolItem {
        search_tool_name: entry.search_tool_name.clone(),
        search_provider: entry.litellm_params.search_provider.clone(),
        description: description(entry),
    }
}

// LiteLLM adds the description only when search_tool_info is a non-empty object carrying a non-empty string
fn description(entry: &SearchToolEntry) -> Option<String> {
    let Some(Json::Object(info)) = entry.search_tool_info.as_ref() else {
        return None;
    };
    match info.get("description") {
        Some(Json::Text(text)) if !text.is_empty() => Some(text.clone()),
        None | Some(_) => None,
    }
}
