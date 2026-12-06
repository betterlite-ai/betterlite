use std::panic::Location;
use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::model_registration::JsonObject;
use chrono::Utc;
use serde::Deserialize;

use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::app::spend::cli_writer_store;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_resource_grants::denial_response;
use crate::error_handlers::request::failure_facts;
use crate::key_info::access_support::team_lookup;
use crate::key_info::info::{
    KeyInfoContext, KeyInfoError, KeyInfoResponse, info, not_found_exception,
};
use crate::key_info::spend::DatabaseSpend;
use crate::key_info::v2::{info_v2, malformed_request_exception};
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::proxy_request_contracts::key::KeyRequest;
use crate::state::ServerState;

const GET_PATH: &str = "/key/info";
const V2_PATH: &str = "/v2/key/info";
const FORBIDDEN_STATUS: u16 = 403;
const NO_DATABASE: &str = "Database not connected. Connect a database to your proxy - https://docs.litellm.ai/docs/simple_proxy#managing-auth---virtual-keys";

#[derive(Clone)]
struct RouteState {
    server: Arc<ServerState>,
    database: Option<Arc<PostgresStore>>,
    teams: Option<Arc<TeamLookup>>,
    spend: Option<Arc<DatabaseSpend>>,
}

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let database = cli_writer_store(state);
    let teams = database
        .as_ref()
        .map(|store| Arc::new(team_lookup(store.as_ref(), 5.0_f64)));
    let spend =
        database
            .as_ref()
            .and_then(|store| match DatabaseSpend::new(store.as_ref().clone()) {
                Ok(spend) => Some(Arc::new(spend)),
                Err(error) => {
                    tracing::error!(%error, "the key info spend cache cannot be built");
                    None
                }
            });
    Router::new()
        .route(GET_PATH, get(get_info))
        .route(V2_PATH, post(post_info_v2))
        .with_state(RouteState {
            server: Arc::clone(state),
            database,
            teams,
            spend,
        })
}

#[derive(Deserialize)]
struct KeyInfoQuery {
    #[serde(default)]
    key: Option<String>,
}

// GET /key/info runs inside the management wrapper; POST /v2/key/info is not decorated.
async fn get_info(
    State(state): State<RouteState>,
    caller: Option<Extension<AuthContext>>,
    Query(query): Query<KeyInfoQuery>,
) -> Response {
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let default_auth = match default_management_auth(source_key.as_ref()) {
        Ok(auth) => auth,
        Err(error) => return validation_error(&error.to_string()),
    };
    let auth = source_key.clone().unwrap_or_else(|| default_auth.clone());
    management_result(
        &state,
        &auth,
        &default_auth,
        source_key.as_ref(),
        query.key.as_deref(),
    )
    .await
}

// the wrapper call get_info makes: the built deps around the projected outcome
async fn management_result(
    state: &RouteState,
    auth: &UserAPIKeyAuth,
    default_auth: &UserAPIKeyAuth,
    source_key: Option<&UserAPIKeyAuth>,
    key: Option<&str>,
) -> Response {
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let body_settings = &state.server.config.sections.request_body;
    let deps = no_effect_deps(body_settings, &limits, &effects, default_auth);
    let call = ManagementCall {
        function_name: "info_key_fn",
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: source_key,
        parent_otel_span: None,
        http_request: None,
    };
    let server = Arc::clone(&state.server);
    let database = state.database.clone();
    let teams = state.teams.clone();
    let spend = state.spend.clone();
    let result = management_endpoint_wrapper::<
        KeyInfoResponse,
        Response,
        _,
        NoEffects,
        NoEffects,
        NoEffects,
    >(call, deps, async move {
        match get_outcome(database, teams, spend, auth, key).await {
            Ok(response) => Ok(response),
            Err(error) => Err(failure(&server, error)),
        }
    })
    .await;
    match result {
        Ok(response) => Json(response).into_response(),
        Err(response) => response,
    }
}

async fn get_outcome(
    database: Option<Arc<PostgresStore>>,
    teams: Option<Arc<TeamLookup>>,
    spend: Option<Arc<DatabaseSpend>>,
    auth: &UserAPIKeyAuth,
    key: Option<&str>,
) -> Result<KeyInfoResponse, KeyInfoError> {
    let (Some(store), Some(team_lookup), Some(spend_reads)) =
        (database.as_ref(), teams.as_ref(), spend.as_ref())
    else {
        return Err(KeyInfoError::Unavailable {
            message: String::from(NO_DATABASE),
        });
    };
    let availability = Availability::default();
    let client = PrismaClient {
        writer: store.as_ref(),
        reader: store.as_ref(),
        availability: &availability,
    };
    let context = KeyInfoContext {
        teams: team_lookup.as_ref(),
        now: Utc::now(),
        durations: spend_reads.durations.as_ref(),
    };
    info(&client, spend_reads.as_ref(), auth, key, &context).await
}

fn failure(server: &ServerState, error: KeyInfoError) -> ManagementFailure<Response> {
    let message = error.to_string();
    let caught = match &error {
        KeyInfoError::NotFound => CaughtException::Proxy(not_found_exception()),
        KeyInfoError::Forbidden { role } => CaughtException::Http(HttpFailure {
            status_code: FORBIDDEN_STATUS,
            detail: format!("You are not allowed to access this key's info. Your role={role}"),
        }),
        KeyInfoError::Row(_)
        | KeyInfoError::RowObject
        | KeyInfoError::ModelBudgetType
        | KeyInfoError::Status(_)
        | KeyInfoError::Source(_)
        | KeyInfoError::Usage(_)
        | KeyInfoError::Spend(_)
        | KeyInfoError::Teams(_)
        | KeyInfoError::Caller(_)
        | KeyInfoError::Unavailable { .. } => CaughtException::Failure(FailureFacts {
            message: &message,
            exception_type: "internal_server_error",
            status_code: None,
            param: None,
            database_error: None,
            location: Location::caller(),
        }),
    };
    let exception =
        handle_exception_on_proxy(caught, None, &*server.proxy_diagnostics.notices, None);
    let facts = failure_facts("Exception", message, None);
    ManagementFailure {
        exception: facts,
        error: denial_response(&exception),
    }
}

// POST /v2/key/info validates the body in the route, then projects rows like info_key_fn_v2.
async fn post_info_v2(
    State(state): State<RouteState>,
    caller: Option<Extension<AuthContext>>,
    body: Bytes,
) -> Response {
    let value: JsonData = if body.is_empty() {
        JsonData::Null
    } else {
        match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(error) => return validation_error(&format!("malformed JSON body: {error}")),
        }
    };
    match &value {
        JsonData::Null => return malformed_body(),
        JsonData::Object(_) => {}
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Array(_) => {
            return validation_error("the request body is not a JSON object");
        }
    }
    let plain = match serde_json::to_value(&value) {
        Ok(plain) => plain,
        Err(error) => {
            return validation_error(&format!("the request body cannot be read: {error}"));
        }
    };
    let request = match KeyRequest::from_value(&plain) {
        Ok(request) => request,
        Err(error) => return validation_error(&error.to_string()),
    };
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0);
    let auth = match default_management_auth(source_key.as_ref()) {
        Ok(auth) => auth,
        Err(error) => return validation_error(&error.to_string()),
    };
    match v2_outcome(&state, &auth, &request).await {
        Ok(response) => Json(response).into_response(),
        Err(error) => failure(&state.server, error).error,
    }
}

async fn v2_outcome(
    state: &RouteState,
    auth: &UserAPIKeyAuth,
    request: &KeyRequest,
) -> Result<KeyInfoResponse, KeyInfoError> {
    let (Some(store), Some(teams), Some(spend)) = (
        state.database.as_ref(),
        state.teams.as_ref(),
        state.spend.as_ref(),
    ) else {
        return Err(KeyInfoError::Unavailable {
            message: String::from(NO_DATABASE),
        });
    };
    let availability = Availability::default();
    let client = PrismaClient {
        writer: store.as_ref(),
        reader: store.as_ref(),
        availability: &availability,
    };
    let context = KeyInfoContext {
        teams: teams.as_ref(),
        now: Utc::now(),
        durations: spend.durations.as_ref(),
    };
    info_v2(&client, spend.as_ref(), auth, request, &context).await
}

// FastAPI's RequestValidationError carries a list under detail; betterlite reports the one message.
fn validation_error(detail: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(serde_json::json!({ "detail": detail })),
    )
        .into_response()
}

// info_key_fn_v2's explicit 422 is caught by the route's except block and becomes the 500-shaped error.
fn malformed_body() -> Response {
    let exception = malformed_request_exception();
    let body = serde_json::json!({
        "error": {
            "message": exception.message,
            "type": exception.error_type,
            "param": exception.param,
            "code": exception.code,
        }
    });
    (StatusCode::UNPROCESSABLE_ENTITY, Json(body)).into_response()
}
