use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::key_block::error::KeyBlockError;
use betterlite_server_management::key_block::health::{
    HealthDependencies, KeyHealthResponse, key_health,
};
use betterlite_server_management::key_block::ports::KeyBlockStore;
use betterlite_server_management::key_block::postgres::PostgresKeyBlock;
use betterlite_server_management::key_block::request::BlockKeyRequest;
use betterlite_server_management::key_block::service::{
    BlockDependencies, BlockRequest, set_blocked,
};
use chrono::Utc;
use serde::Serialize;

use super::deps::KeyBlockState;
use super::failure::{facts, failure_response};
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{AuthenticationFailure, authentication_error};
use crate::key_create_caller::CreateCaller;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::tracing_routes::router::unauthenticated;

const BLOCK_PATH: &str = "/key/block";
const UNBLOCK_PATH: &str = "/key/unblock";
const HEALTH_PATH: &str = "/key/health";
const BLOCK_FUNCTION: &str = "block_key";
const UNBLOCK_FUNCTION: &str = "unblock_key";
const HEALTH_FUNCTION: &str = "key_health";
const CHANGED_BY_HEADER: &str = "litellm-changed-by";
// 16 MiB in bytes
const MAX_BODY_BYTES: usize = 0x0100_0000;

// the auth middleware's context and the validated block or unblock body
struct Incoming {
    method: Method,
    path: String,
    headers: HeaderMap,
    source_key: Option<UserAPIKeyAuth>,
    request: BlockKeyRequest,
}

// one block or unblock call: the route it names and the state it writes
struct Change<'change> {
    state: &'change KeyBlockState,
    incoming: &'change Incoming,
    auth: &'change UserAPIKeyAuth,
    caller: &'change CreateCaller,
    changed_by: Option<&'change str>,
    route: &'change str,
    function_name: &'change str,
    blocked: bool,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: String,
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn mount(state: Arc<KeyBlockState>) -> Router {
    Router::new()
        .route(BLOCK_PATH, post(block))
        .route(UNBLOCK_PATH, post(unblock))
        .route(HEALTH_PATH, post(health))
        .with_state(state)
}

#[cfg_attr(test, mutants::skip)]
async fn block(State(state): State<Arc<KeyBlockState>>, request: Request<Body>) -> Response {
    change_block(&state, request, BLOCK_PATH, BLOCK_FUNCTION, true).await
}

#[cfg_attr(test, mutants::skip)]
async fn unblock(State(state): State<Arc<KeyBlockState>>, request: Request<Body>) -> Response {
    change_block(&state, request, UNBLOCK_PATH, UNBLOCK_FUNCTION, false).await
}

#[cfg_attr(test, mutants::skip)]
async fn change_block(
    state: &Arc<KeyBlockState>,
    request: Request<Body>,
    route: &str,
    function_name: &str,
    blocked: bool,
) -> Response {
    let incoming = match read_change(request).await {
        Ok(incoming) => incoming,
        Err(response) => return *response,
    };
    let Ok(auth) = default_management_auth(incoming.source_key.as_ref()) else {
        return authentication_error(&AuthenticationFailure::Invalid);
    };
    let caller = match CreateCaller::from_auth(&auth) {
        Ok(caller) => caller,
        Err(error) => {
            let failure = KeyBlockError::Caller(error);
            let headers = &incoming.headers;
            return failure_response(
                state,
                &incoming.method,
                incoming.path.as_str(),
                headers,
                &failure,
            );
        }
    };
    let changed_by = header_text(&incoming.headers, CHANGED_BY_HEADER);
    let change = Change {
        state,
        incoming: &incoming,
        auth: &auth,
        caller: &caller,
        changed_by: changed_by.as_deref(),
        route,
        function_name,
        blocked,
    };
    let outcome = Box::pin(manage_change(&change)).await;
    match outcome {
        Ok(record) => Json(record).into_response(),
        Err(error) => failure_response(
            state,
            &incoming.method,
            incoming.path.as_str(),
            &incoming.headers,
            &error,
        ),
    }
}

#[cfg_attr(test, mutants::skip)]
async fn read_change(request: Request<Body>) -> Result<Incoming, Box<Response>> {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let headers = request.headers().clone();
    let context = request.extensions().get::<AuthContext>().cloned();
    let Some(context) = context else {
        return Err(Box::new(unauthenticated()));
    };
    let body = match to_bytes(request.into_body(), MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => return Err(Box::new(unprocessable(error.to_string().as_str()))),
    };
    let parsed = match serde_json::from_slice::<BlockKeyRequest>(&body) {
        Ok(parsed) => parsed,
        Err(error) => return Err(Box::new(unprocessable(error.to_string().as_str()))),
    };
    Ok(Incoming {
        method,
        path,
        headers,
        source_key: context.principal.source_key.0,
        request: parsed,
    })
}

// B865's wrapper around one block or unblock handler: no alert, no span and no cached key
#[cfg_attr(test, mutants::skip)]
async fn manage_change(
    change: &Change<'_>,
) -> Result<Option<LiteLLMVerificationToken>, KeyBlockError> {
    let limits = ApiLimits::default();
    let body_settings = RequestBodySettings::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, change.auth);
    let call = ManagementCall {
        function_name: change.function_name,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(change.auth),
        parent_otel_span: None,
        http_request: None,
    };
    management_endpoint_wrapper::<
        Option<LiteLLMVerificationToken>,
        KeyBlockError,
        _,
        NoEffects,
        NoEffects,
        NoEffects,
    >(call, deps, async move {
        run_block(change).await.map_err(|error| ManagementFailure {
            exception: facts(&error),
            error,
        })
    })
    .await
}

// DB check, format, hash, access, second read, audit, update and cache eviction
#[cfg_attr(test, mutants::skip)]
async fn run_block(change: &Change<'_>) -> Result<Option<LiteLLMVerificationToken>, KeyBlockError> {
    let table = change
        .state
        .database
        .as_deref()
        .map(|store| PostgresKeyBlock { store });
    let store: Option<&dyn KeyBlockStore> =
        table.as_ref().map(|table| -> &dyn KeyBlockStore { table });
    let team_caller = change.caller.team_caller();
    let request = BlockRequest {
        key: change.incoming.request.key.as_str(),
        route: change.route,
        litellm_changed_by: change.changed_by,
        blocked: change.blocked,
    };
    let deps = BlockDependencies {
        store,
        teams: &change.state.teams,
        org_roles: Arc::clone(&change.state.access.org_roles),
        audit: &change.state.audit,
        invalidation: &change.state.invalidation,
        now: Utc::now(),
    };
    set_blocked(&request, change.caller, &team_caller, &deps).await
}

#[cfg_attr(test, mutants::skip)]
async fn health(State(state): State<Arc<KeyBlockState>>, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let headers = request.headers().clone();
    let context = request.extensions().get::<AuthContext>().cloned();
    let Some(context) = context else {
        return unauthenticated();
    };
    let source_key = context.principal.source_key.0;
    let Ok(auth) = default_management_auth(source_key.as_ref()) else {
        return authentication_error(&AuthenticationFailure::Invalid);
    };
    let caller = match CreateCaller::from_auth(&auth) {
        Ok(caller) => caller,
        Err(error) => {
            let failure = KeyBlockError::Caller(error);
            return failure_response(&state, &method, path.as_str(), &headers, &failure);
        }
    };
    let metadata = caller.metadata.clone().unwrap_or(JsonValue::Null);
    let outcome = Box::pin(manage_health(&state, &auth, &metadata)).await;
    match outcome {
        Ok(reply) => Json(reply).into_response(),
        Err(error) => failure_response(&state, &method, path.as_str(), &headers, &error),
    }
}

// B865's wrapper around key_health: no alert, no span and no cached key
#[cfg_attr(test, mutants::skip)]
async fn manage_health(
    state: &KeyBlockState,
    auth: &UserAPIKeyAuth,
    metadata: &JsonValue,
) -> Result<KeyHealthResponse, KeyBlockError> {
    let limits = ApiLimits::default();
    let body_settings = RequestBodySettings::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, auth);
    let call = ManagementCall {
        function_name: HEALTH_FUNCTION,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    };
    management_endpoint_wrapper::<
        KeyHealthResponse,
        KeyBlockError,
        _,
        NoEffects,
        NoEffects,
        NoEffects,
    >(call, deps, async move {
        run_health(state, metadata)
            .await
            .map_err(|error| ManagementFailure {
                exception: facts(&error),
                error,
            })
    })
    .await
}

#[cfg_attr(test, mutants::skip)]
async fn run_health(
    state: &KeyBlockState,
    metadata: &JsonValue,
) -> Result<KeyHealthResponse, KeyBlockError> {
    let deps = HealthDependencies {
        decryptor: &state.decryptor,
        capture: &state.capture,
        probe: &state.probe,
        timer: &state.timer,
    };
    key_health(metadata, &deps).await
}

#[cfg_attr(test, mutants::skip)]
fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

// FastAPI's 422 for a body the BlockKeyRequest model rejects
#[cfg_attr(test, mutants::skip)]
fn unprocessable(message: &str) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ValidationBody {
            detail: message.to_owned(),
        }),
    )
        .into_response()
}
