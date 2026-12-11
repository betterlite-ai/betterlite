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
use betterlite_models::model_registration::JsonObject;
use serde::Serialize;

use super::deps::KeyDeleteState;
use super::failure::{DeleteFailure, error_response};
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{AuthenticationFailure, authentication_error};
use crate::key_archive::clock::SystemArchiveClock;
use crate::management_effects::data::ManagementData;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementDeps, ManagementFailure, NoEffects, SystemClock,
    default_management_auth, management_endpoint_wrapper,
};
use crate::management_payload::otel_span::ManagementSpanDeps;
use crate::proxy_request_contracts::key::KeyRequest;
use crate::state::auth_key_lookup::SharedCacheEviction;
use betterlite_logging::logging_metadata::exception::failure_facts;

use betterlite_server_management::key_delete::caller::DeleteCaller;
use betterlite_server_management::key_delete::error::KeyDeleteError;
use betterlite_server_management::key_delete::postgres::{
    AuthStoreInvalidation, PostgresKeyDelete, PostgresKeyGroups,
};
use betterlite_server_management::key_delete::service::KeyDeleteService;

const KEY_DELETE_PATH: &str = "/key/delete";
const FUNCTION_NAME: &str = "delete_key_fn";
const CHANGED_BY_HEADER: &str = "litellm-changed-by";
// 16 MiB in bytes
const MAX_BODY_BYTES: usize = 0x0100_0000;

#[cfg_attr(test, mutants::skip)]
pub(in crate::routes) fn mount(state: Arc<KeyDeleteState>) -> Router {
    Router::new()
        .route(KEY_DELETE_PATH, post(delete))
        .with_state(state)
}

#[derive(Serialize)]
struct DeleteKeysBody {
    deleted_keys: Vec<String>,
}

#[derive(Serialize)]
struct ValidationBody {
    detail: String,
}

// the request as the handler needs it: the auth middleware's context and the validated body
struct Incoming {
    method: Method,
    path: String,
    headers: HeaderMap,
    source_key: Option<UserAPIKeyAuth>,
    request: KeyRequest,
}

#[cfg_attr(test, mutants::skip)]
async fn delete(State(state): State<Arc<KeyDeleteState>>, request: Request<Body>) -> Response {
    let incoming = match read_request(request).await {
        Ok(incoming) => incoming,
        Err(response) => return *response,
    };
    let Ok(auth) = default_management_auth(incoming.source_key.as_ref()) else {
        return authentication_error(&AuthenticationFailure::Invalid);
    };
    let caller = match serde_json::to_value(&auth)
        .map_err(KeyDeleteError::Caller)
        .and_then(|value| {
            serde_json::from_value::<DeleteCaller>(value).map_err(KeyDeleteError::Caller)
        }) {
        Ok(caller) => caller,
        Err(error) => {
            let failure = DeleteFailure::from_key_delete(&error, &state.notices);
            let headers = &incoming.headers;
            return error_response(&state, &incoming.method, &incoming.path, headers, &failure);
        }
    };
    let changed_by = incoming
        .headers
        .get(CHANGED_BY_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    invoke(&state, &incoming, &auth, &caller, changed_by.as_deref()).await
}

#[cfg_attr(test, mutants::skip)]
async fn read_request(request: Request<Body>) -> Result<Incoming, Box<Response>> {
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    let headers = request.headers().clone();
    let context = request.extensions().get::<AuthContext>().cloned();
    let body = match to_bytes(request.into_body(), MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(error) => return Err(Box::new(unprocessable(&error.to_string()))),
    };
    let value: JsonValue = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(error) => return Err(Box::new(unprocessable(&error.to_string()))),
    };
    let validated = match KeyRequest::from_value(&value) {
        Ok(validated) => validated,
        Err(error) => return Err(Box::new(unprocessable(&error.to_string()))),
    };
    let Some(auth_context) = context else {
        return Err(Box::new(authentication_error(
            &AuthenticationFailure::Missing,
        )));
    };
    Ok(Incoming {
        method,
        path,
        headers,
        source_key: auth_context.principal.source_key.0,
        request: validated,
    })
}

#[cfg_attr(test, mutants::skip)]
async fn invoke(
    state: &Arc<KeyDeleteState>,
    incoming: &Incoming,
    auth: &UserAPIKeyAuth,
    caller: &DeleteCaller,
    changed_by: Option<&str>,
) -> Response {
    let cached_keys = incoming.request.keys.clone().unwrap_or_default();
    let data = (!cached_keys.is_empty()).then_some(ManagementData::DeleteKeys(&cached_keys));
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let call = ManagementCall {
        function_name: FUNCTION_NAME,
        request_kwargs: JsonObject::new(),
        data: data.as_ref(),
        user_api_key_dict: incoming.source_key.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    let deps = management_deps(&state.cache, auth, &body_settings, &limits);
    let handler = async move {
        run_delete(state, &incoming.request, caller, changed_by)
            .await
            .map_err(|error| {
                let failure = DeleteFailure::from_key_delete(&error, &state.notices);
                let facts = failure_facts(
                    "ProxyException",
                    failure.exception.message.clone(),
                    failure.exception.code.parse::<u16>().ok(),
                );
                ManagementFailure {
                    exception: facts,
                    error: failure,
                }
            })
    };
    let wrapped = management_endpoint_wrapper(call, deps, handler);
    match wrapped.await {
        Ok(body) => Json(body).into_response(),
        Err(failure) => {
            let headers = &incoming.headers;
            error_response(state, &incoming.method, &incoming.path, headers, &failure)
        }
    }
}

#[cfg_attr(test, mutants::skip)]
fn management_deps<'deps>(
    cache: &'deps SharedCacheEviction,
    auth: &'deps UserAPIKeyAuth,
    body_settings: &'deps RequestBodySettings,
    limits: &'deps ApiLimits,
) -> ManagementDeps<'deps, NoEffects, NoEffects, SharedCacheEviction> {
    ManagementDeps {
        alert: Option::<&NoEffects>::None,
        span: ManagementSpanDeps {
            transport: Option::<&NoEffects>::None,
            otel_v2_enabled: false,
            body_settings,
            limits,
        },
        cache,
        default_auth: auth,
        clock: Arc::new(SystemClock),
    }
}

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

#[cfg_attr(test, mutants::skip)]
async fn run_delete(
    state: &KeyDeleteState,
    request: &KeyRequest,
    caller: &DeleteCaller,
    changed_by: Option<&str>,
) -> Result<DeleteKeysBody, KeyDeleteError> {
    let (Some(store), Some(jwt)) = (state.database.as_deref(), state.jwt.as_ref()) else {
        return Err(KeyDeleteError::NoDatabase);
    };
    let Some(shared) = state.invalidation.as_deref() else {
        return Err(KeyDeleteError::NoDatabase);
    };
    let clock = SystemArchiveClock;
    let tables = PostgresKeyDelete {
        store,
        clock: &clock,
    };
    let invalidation = AuthStoreInvalidation {
        invalidation: shared,
    };
    let groups = PostgresKeyGroups {
        store,
        availability: &state.availability,
        cache: shared,
    };
    let service = KeyDeleteService {
        tables: &tables,
        jwt,
        invalidation: &invalidation,
        groups: &groups,
    };
    let outcome = service.delete(request, caller, changed_by).await?;
    Ok(DeleteKeysBody {
        deleted_keys: outcome.echo,
    })
}
