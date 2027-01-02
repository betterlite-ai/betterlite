mod access;
pub(super) mod error;
mod ports;
mod state;
mod tests;

use std::sync::Arc;

use axum::extract::{Extension, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use axum::{Json, Router};
use betterlite_auth::auth_model_lists::access_groups::AccessGroupScope;
use betterlite_auth::auth_model_lists::complete_list::ListingFlags;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::envelope::DetailBody;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_inference::auto_router_preview::decision::DecisionError;
use betterlite_server_management::model_listing::available::AvailableModelsRequest;
use betterlite_server_management::model_management::deprecation::deprecations;
use betterlite_server_management::model_management::group_info::{
    GroupInfoRequest, ModelGroupInfoProxy, model_group_info as group_info_rows,
};
use betterlite_server_management::model_management::ports::GroupInfoPorts as _;
use betterlite_server_mcp::agent_endpoints::agent_models::{
    AgentModelRows, group_for, group_row, model_rows,
};
use serde::Serialize;

use self::{error::RouteError, ports::RoutePorts, state::RouteState};
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::lens_access::scope::caller_key;
use crate::model_query::read_query;
use crate::state::ServerState;
use crate::tracing_routes::router::ValidationIssue;

// The preview checks visibility with the original key on the same router that made the decision.
pub(super) async fn available_models_for_user(
    server: &Arc<ServerState>,
    router: Option<Arc<ProxyRouter>>,
    key: &UserAPIKeyAuth,
    team_id: Option<&str>,
) -> Result<Vec<String>, DecisionError> {
    let state = &RouteState::from_state(server);
    let ports = RoutePorts { state, router };
    let request = AvailableModelsRequest {
        user_model: state.user_model.as_deref(),
        team_id,
        flags: ListingFlags {
            infer_model_from_keys: state.infer_model_from_keys,
            return_wildcard_routes: false,
            groups: AccessGroupScope::default(),
        },
    };
    let names = ports.available_models(key, &request).await;
    names.map_err(Box::new).map_err(DecisionError::Listing)
}

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let reads = Arc::new(RouteState::from_state(state));
    Router::new()
        .route("/model/deprecations", get(handler_deprecations))
        .route("/v1/model/deprecations", get(handler_deprecations))
        .route("/model_group/info", get(handler_group_info))
        .with_state(reads)
}

// model_deprecations: the window defaults to 30 days and the route adds no visibility or admin check.
async fn handler_deprecations(
    State(shared): State<Arc<RouteState>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(_caller) = caller else {
        return unauthenticated();
    };
    let Ok((values, _)) = read_query(raw_query.as_deref(), []) else {
        return invalid_window();
    };
    let days = values
        .get("warn_within_days")
        .map(|text| text.parse::<i32>());
    let Ok(window) = days.transpose() else {
        return invalid_window();
    };
    let state = shared.as_ref();
    let router = state.routers.get();
    let ports = RoutePorts { state, router };
    Json(deprecations(&ports, window)).into_response()
}

// model_group_info: the caller's listed groups, filtered and shaped by _get_model_group_info.
async fn handler_group_info(
    State(shared): State<Arc<RouteState>>,
    caller: Option<Extension<AuthContext>>,
    agent_sources: Option<Extension<AgentModelRows>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(extension) = caller else {
        return unauthenticated();
    };
    let model_group = match read_query(raw_query.as_deref(), []) {
        Ok((mut values, _)) => values.remove("model_group"),
        Err(_error) => return invalid_window(),
    };
    let auth = match caller_key(&extension.principal) {
        Ok(auth) => auth,
        Err(error) => return RouteError::Caller(error).into_response(),
    };
    // LiteLLM answers the empty list when llm_model_list or llm_router is empty, and a database sync makes the list the router's.
    let state = shared.as_ref();
    let router = state.routers.get();
    if router
        .as_ref()
        .is_none_or(|live| live.catalog_snapshot().models.is_empty())
    {
        return Json(DataBody { data: Vec::new() }).into_response();
    }
    let ports = RoutePorts { state, router };
    let request = GroupInfoRequest {
        model_group: model_group.as_deref(),
        user_model: state.user_model.as_deref(),
        infer_model_from_keys: state.infer_model_from_keys,
    };
    let agent_rows = agent_groups(agent_sources, &auth).await;
    match group_info_rows(Some(&ports), &auth, &request, &agent_rows).await {
        Ok(rows) => Json(DataBody { data: rows }).into_response(),
        Err(error) => RouteError::Dependency(error).into_response(),
    }
}

// Agent rows join after the model group filter and before the callback filter.
async fn agent_groups(
    sources: Option<Extension<AgentModelRows>>,
    auth: &UserAPIKeyAuth,
) -> Vec<ModelGroupInfoProxy> {
    let Some(Extension(agents)) = sources else {
        return Vec::new();
    };
    let access = agents.access.as_ref();
    let registry = agents.registry.as_ref();
    let rows = model_rows(access, registry, auth, "model_group/info", group_for).await;
    rows.into_iter().map(group_row).collect()
}

#[derive(Serialize)]
struct DataBody {
    data: Vec<ModelGroupInfoProxy>,
}

fn invalid_window() -> Response {
    let msg = "Input should be a valid integer, unable to parse string as an integer";
    let loc = vec!["query".to_owned(), "warn_within_days".to_owned()];
    let kind = "int_parsing";
    let detail = vec![ValidationIssue { kind, loc, msg }];
    let body = DetailBody { detail };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}
