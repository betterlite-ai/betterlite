mod access;
mod error;
mod ports;
mod state;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Extension, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::model_management::deprecation::deprecations;
use betterlite_server_management::model_management::group_info::{
    GroupInfoRequest, model_group_info as group_info_rows,
};
use serde::Serialize;

use self::error::RouteError;
use self::ports::RoutePorts;
use self::state::RouteState;
use crate::auth::auth_identity::AuthContext;
use crate::lens_access::scope::caller_key;
use crate::model_query::read_query;
use crate::state::ServerState;
use crate::tracing_routes::router::{ValidationBody, ValidationIssue, unauthenticated};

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
    let window = match warn_within_days(raw_query.as_deref()) {
        Ok(window) => window,
        Err(response) => return response,
    };
    let ports = RoutePorts {
        state: state.as_ref(),
    };
    Json(deprecations(&ports, window)).into_response()
}

// model_group_info: the caller's listed groups, filtered and shaped by _get_model_group_info.
async fn handler_group_info(
    State(state): State<Arc<RouteState>>,
    caller: Option<Extension<AuthContext>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let Some(extension) = caller else {
        return unauthenticated();
    };
    let model_group = match query_values(raw_query.as_deref()) {
        Ok(values) => values.get("model_group").cloned(),
        Err(response) => return response,
    };
    let auth = match caller_key(&extension.principal) {
        Ok(auth) => auth,
        Err(error) => return RouteError::Caller(error).into_response(),
    };
    if state.model_list_empty || state.router.is_none() {
        return Json(DataBody {
            data: Vec::<JsonObject>::new(),
        })
        .into_response();
    }
    let ports = RoutePorts {
        state: state.as_ref(),
    };
    let request = GroupInfoRequest {
        model_group: model_group.as_deref(),
        user_model: None,
        infer_model_from_keys: state.infer_model_from_keys,
    };
    match group_info_rows(Some(&ports), &auth, &request).await {
        Ok(rows) => Json(DataBody { data: rows }).into_response(),
        Err(error) => RouteError::Dependency(error).into_response(),
    }
}

#[derive(Serialize)]
struct DataBody {
    data: Vec<JsonObject>,
}

// read_query keeps Starlette's last-value-wins rule and decodes the pair's bytes as form data.
fn query_values(raw: Option<&str>) -> Result<BTreeMap<String, String>, Response> {
    read_query::<0>(raw, [])
        .map(|(values, _flags)| values)
        .map_err(|_error| validation(INTEGER_MESSAGE))
}

// FastAPI validates warn_within_days: int before the handler; an unparseable value is a 422, and a negative one is allowed.
fn warn_within_days(raw: Option<&str>) -> Result<Option<i32>, Response> {
    let values = query_values(raw)?;
    let Some(text) = values.get("warn_within_days") else {
        return Ok(None);
    };
    let Ok(number) = text.parse::<i32>() else {
        return Err(validation(INTEGER_MESSAGE));
    };
    Ok(Some(number))
}

const INTEGER_MESSAGE: &str =
    "Input should be a valid integer, unable to parse string as an integer";

fn validation(message: &'static str) -> Response {
    let body = ValidationBody {
        detail: vec![ValidationIssue {
            kind: "int_parsing",
            loc: vec!["query".to_owned(), "warn_within_days".to_owned()],
            msg: message,
        }],
    };
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}
