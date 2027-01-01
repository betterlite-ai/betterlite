use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_error::envelope::DetailBody;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::key_block::error::KeyBlockError;
use betterlite_server_management::key_block::ports::{KeyBlockStore, UpdatedToken};
use betterlite_server_management::key_block::postgres::PostgresKeyBlock;
use betterlite_server_management::key_block::request::BlockKeyRequest;
use betterlite_server_management::key_block::service::{
    BlockDependencies, BlockRequest, set_blocked,
};
use betterlite_server_management::model_alerts::key_event::KeyEventAlerts;
use chrono::Utc;

use super::deps::KeyBlockState;
use super::failure::{facts, failure_response};
use super::record::prisma_record;
use crate::alerting::bindings::ports::RuntimeAlertSender;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::error_body::{AuthenticationFailure, authentication_error};
use crate::key_create_caller::CreateCaller;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementDeps, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};

const BLOCK_PATH: &str = "/key/block";
const UNBLOCK_PATH: &str = "/key/unblock";
const HEALTH_PATH: &str = "/key/health";
const BLOCK_FUNCTION: &str = "block_key";
const UNBLOCK_FUNCTION: &str = "unblock_key";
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

#[cfg_attr(test, mutants::skip)]
pub(in crate::routes) fn mount(state: Arc<KeyBlockState>) -> Router {
    Router::new()
        .route(BLOCK_PATH, post(change))
        .route(UNBLOCK_PATH, post(change))
        .route(HEALTH_PATH, post(super::health::health))
        .with_state(state)
}

// the matched path picks the mutation, its wrapper function name and the blocked value
#[cfg_attr(test, mutants::skip)]
async fn change(State(state): State<Arc<KeyBlockState>>, request: Request<Body>) -> Response {
    let blocking = request.uri().path() == BLOCK_PATH;
    let route = if blocking { BLOCK_PATH } else { UNBLOCK_PATH };
    let function_name = if blocking {
        BLOCK_FUNCTION
    } else {
        UNBLOCK_FUNCTION
    };
    change_block(&state, request, route, function_name, blocking).await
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
    let (auth, caller) = match resolve_callers(state, &incoming) {
        Ok(pair) => pair,
        Err(response) => return *response,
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
    change_response(state, &incoming, blocked, outcome)
}

// block_key answers its model and unblock_key the Prisma record; a failure keeps the route's facts
#[cfg_attr(test, mutants::skip)]
fn change_response(
    state: &KeyBlockState,
    incoming: &Incoming,
    blocked: bool,
    outcome: Result<Option<UpdatedToken>, KeyBlockError>,
) -> Response {
    match outcome {
        Ok(Some(updated)) if !blocked => match prisma_record(&updated) {
            Ok(body) => Json(body).into_response(),
            Err(error) => failure_response(
                state,
                &incoming.method,
                incoming.path.as_str(),
                &incoming.headers,
                &error,
            ),
        },
        Ok(record) => Json(record.map(|updated| updated.token)).into_response(),
        Err(error) => failure_response(
            state,
            &incoming.method,
            incoming.path.as_str(),
            &incoming.headers,
            &error,
        ),
    }
}

// the default auth's caller, or the 401/500 the route renders for a key it cannot read
#[cfg_attr(test, mutants::skip)]
fn resolve_callers(
    state: &KeyBlockState,
    incoming: &Incoming,
) -> Result<(UserAPIKeyAuth, CreateCaller), Box<Response>> {
    let Ok(auth) = default_management_auth(incoming.source_key.as_ref()) else {
        return Err(Box::new(authentication_error(
            &AuthenticationFailure::Invalid,
        )));
    };
    match CreateCaller::from_auth(&auth) {
        Ok(caller) => Ok((auth, caller)),
        Err(error) => {
            let failure = KeyBlockError::Caller(error);
            Err(Box::new(failure_response(
                state,
                &incoming.method,
                incoming.path.as_str(),
                &incoming.headers,
                &failure,
            )))
        }
    }
}

#[cfg_attr(test, mutants::skip)]
async fn read_change(request: Request<Body>) -> Result<Incoming, Box<Response>> {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let headers = request.headers().clone();
    let Some(context) = request.extensions().get::<AuthContext>().cloned() else {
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

// B865's wrapper around one block or unblock handler: the runtime's alert transport, no span and no cached key
#[cfg_attr(test, mutants::skip)]
async fn manage_change(change: &Change<'_>) -> Result<Option<UpdatedToken>, KeyBlockError> {
    let limits = ApiLimits::default();
    let body_settings = RequestBodySettings::default();
    let effects = NoEffects;
    let quiet = no_effect_deps(&body_settings, &limits, &effects, change.auth);
    let deps = ManagementDeps {
        alert: Some(&change.state.alerts),
        span: quiet.span,
        cache: quiet.cache,
        default_auth: quiet.default_auth,
        clock: quiet.clock,
    };
    let call = ManagementCall {
        function_name: change.function_name,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(change.auth),
        parent_otel_span: None,
        http_request: None,
    };
    management_endpoint_wrapper::<
        Option<UpdatedToken>,
        KeyBlockError,
        _,
        KeyEventAlerts<RuntimeAlertSender>,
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
async fn run_block(change: &Change<'_>) -> Result<Option<UpdatedToken>, KeyBlockError> {
    let table = change
        .state
        .database
        .as_ref()
        .map(|stores| PostgresKeyBlock { stores });
    let store: Option<&dyn KeyBlockStore> =
        table.as_ref().map(|block| -> &dyn KeyBlockStore { block });
    let team_caller = change.caller.team_caller();
    let request = BlockRequest {
        key: &change.incoming.request.key,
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
        Json(DetailBody {
            detail: message.to_owned(),
        }),
    )
        .into_response()
}
