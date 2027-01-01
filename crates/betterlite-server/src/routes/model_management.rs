mod access;
pub(super) mod error;
mod ports;
mod state;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_auth::auth_model_lists::access_groups::AccessGroupScope;
use betterlite_auth::auth_model_lists::complete_list::ListingFlags;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::envelope::DetailBody;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_inference::auto_router_preview::decision::DecisionError;
use betterlite_server_management::model_listing::available::AvailableModelsRequest;
use betterlite_server_management::model_management::deprecation::deprecations;
use betterlite_server_management::model_management::error::DependencyError;
use betterlite_server_management::model_management::group_info::{
    GroupInfoRequest, ModelGroupInfoProxy, model_group_info as group_info_rows,
};
use betterlite_server_management::model_management::ports::GroupInfoPorts as _;
use betterlite_server_mcp::agent_endpoints::agent_models::{
    AgentModelRows, group_for, group_row, model_rows,
};
use serde::Serialize;

use self::error::RouteError;
use self::ports::RoutePorts;
use self::state::RouteState;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::lens_access::scope::caller_key;
use crate::model_query::read_query;
use crate::state::ServerState;
use crate::tracing_routes::router::ValidationIssue;

// The preview checks visibility with the original key on the same router that made the decision.
pub(super) async fn available_models_for_user(
    server: &Arc<ServerState>,
    router: Arc<ProxyRouter>,
    key: &UserAPIKeyAuth,
    team_id: Option<&str>,
) -> Result<Vec<String>, DecisionError> {
    let state = RouteState::from_state(server);
    let scoped = access::preview_key(server, &state, key, team_id).await?;
    let ports = RoutePorts {
        state: &state,
        router: Some(router),
    };
    let request = AvailableModelsRequest {
        user_model: state.user_model.as_deref(),
        team_id: None,
        flags: ListingFlags {
            infer_model_from_keys: state.infer_model_from_keys,
            return_wildcard_routes: false,
            groups: AccessGroupScope::default(),
        },
    };
    let caller = scoped.as_ref().unwrap_or(key);
    let names = ports.available_models(caller, &request).await;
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
    State(state): State<Arc<RouteState>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(_caller) = caller else {
        return unauthenticated();
    };
    let Ok(window) = warn_within_days(raw_query.as_deref()) else {
        return validation(INTEGER_MESSAGE);
    };
    let ports = RoutePorts {
        state: state.as_ref(),
        router: state.routers.get(),
    };
    Json(deprecations(&ports, window)).into_response()
}

// model_group_info: the caller's listed groups, filtered and shaped by _get_model_group_info.
async fn handler_group_info(
    State(state): State<Arc<RouteState>>,
    caller: Option<Extension<AuthContext>>,
    agent_sources: Option<Extension<AgentModelRows>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(extension) = caller else {
        return unauthenticated();
    };
    let Ok(values) = query_values(raw_query.as_deref()) else {
        return validation(INTEGER_MESSAGE);
    };
    let auth = match caller_key(&extension.principal) {
        Ok(auth) => auth,
        Err(error) => return RouteError::Caller(error).into_response(),
    };
    // LiteLLM answers the empty list when llm_model_list or llm_router is empty, and a database sync makes the list the router's.
    let Some(router) = state.routers.get() else {
        return empty_groups();
    };
    if router.catalog_snapshot().models.is_empty() {
        return empty_groups();
    }
    let ports = RoutePorts {
        state: state.as_ref(),
        router: Some(router),
    };
    let request = GroupInfoRequest {
        model_group: values.get("model_group").map(String::as_str),
        user_model: state.user_model.as_deref(),
        infer_model_from_keys: state.infer_model_from_keys,
    };
    // LiteLLM appends append_agents_to_model_group's rows after the model_group filter and before the callback filter.
    let agent_rows: Vec<ModelGroupInfoProxy> = match agent_sources {
        Some(Extension(agents)) => {
            let access = agents.access.as_ref();
            let registry = agents.registry.as_ref();
            let rows = model_rows(access, registry, &auth, "model_group/info", group_for).await;
            rows.into_iter().map(group_row).collect()
        }
        None => Vec::new(),
    };
    match group_info_rows(Some(&ports), &auth, &request, &agent_rows).await {
        Ok(rows) => Json(DataBody { data: rows }).into_response(),
        Err(error) => RouteError::Dependency(error).into_response(),
    }
}

#[derive(Serialize)]
struct DataBody {
    data: Vec<ModelGroupInfoProxy>,
}

fn empty_groups() -> Response {
    Json(DataBody {
        data: Vec::<ModelGroupInfoProxy>::new(),
    })
    .into_response()
}

// The query values this route's typed parameters could not accept; the handler answers them as FastAPI's int_parsing 422.
struct InvalidQuery;

// read_query keeps Starlette's last-value-wins rule and decodes the pair's bytes as form data.
fn query_values(raw: Option<&str>) -> Result<BTreeMap<String, String>, InvalidQuery> {
    read_query::<0>(raw, [])
        .map(|(values, _flags)| values)
        .map_err(|_error| InvalidQuery)
}

// FastAPI validates warn_within_days: int before the handler; an unparsable value is a 422, and a negative one is allowed.
fn warn_within_days(raw: Option<&str>) -> Result<Option<i32>, InvalidQuery> {
    let values = query_values(raw)?;
    let Some(text) = values.get("warn_within_days") else {
        return Ok(None);
    };
    let Ok(number) = text.parse::<i32>() else {
        return Err(InvalidQuery);
    };
    Ok(Some(number))
}

const INTEGER_MESSAGE: &str =
    "Input should be a valid integer, unable to parse string as an integer";

fn validation(message: &'static str) -> Response {
    let body = DetailBody {
        detail: vec![ValidationIssue {
            kind: "int_parsing",
            loc: vec!["query".to_owned(), "warn_within_days".to_owned()],
            msg: message,
        }],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}
