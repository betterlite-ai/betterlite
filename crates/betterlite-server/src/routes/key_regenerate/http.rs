use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_management::key_management::error::{CaughtFailure, DetailValue};
use serde::Deserialize;
use tokio_util::task::TaskTracker;

use super::errors;
use super::run;
use super::wiring::Collaborators;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{AuthenticationFailure, ModelError, authentication_error};
use crate::key_fields::decode::decode_key_request;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementDeps, ManagementFailure, NoEffects, SystemClock,
    default_management_auth, management_endpoint_wrapper,
};
use crate::management_payload::otel_span::ManagementSpanDeps;
use crate::routing::router_weights;
use crate::state::ServerState;
use crate::state::auth_key_lookup::SharedCacheEviction;

const REGENERATE_PATH: &str = "/key/regenerate";
// the trailing dispatcher B1100 reserved: every /key/... tail ends here, and only /regenerate and /reset_spend are stripped to a key target
const TAIL_PATH: &str = "/key/{*tail}";
const FUNCTION_NAME: &str = "regenerate_key_fn";
const RESET_SUFFIX: &str = "/reset_spend";
pub(super) const CHANGED_BY_HEADER: &str = "litellm-changed-by";

#[cfg_attr(test, mutants::skip)]
pub(super) fn mount(state: Arc<Collaborators>) -> Router {
    Router::new()
        .route(REGENERATE_PATH, post(regenerate))
        .route(TAIL_PATH, post(regenerate_at_key))
        .with_state(state)
}

#[derive(Deserialize)]
struct QueryKey {
    #[serde(default)]
    key: Option<String>,
}

// What both routes pass to respond: the tracker, the target key and the request's headers and body.
struct Call<'call> {
    tasks: &'call TaskTracker,
    key: Option<&'call str>,
    headers: &'call HeaderMap,
    body: &'call Bytes,
}

// POST /key/regenerate reads the target from the body, else FastAPI's optional key query parameter.
#[cfg_attr(test, mutants::skip)]
async fn regenerate(
    State(state): State<Arc<Collaborators>>,
    (context, Extension(tasks), Query(query), headers): (
        Option<Extension<AuthContext>>,
        Extension<TaskTracker>,
        Query<QueryKey>,
        HeaderMap,
    ),
    body: Bytes,
) -> Response {
    Box::pin(respond(
        &state,
        context,
        &Call {
            tasks: &tasks,
            key: query.key.as_deref(),
            headers: &headers,
            body: &body,
        },
    ))
    .await
}

// POST /key/{key:path}/regenerate and /key/{key:path}/reset_spend: the tail minus its final suffix is the path target.
#[cfg_attr(test, mutants::skip)]
async fn regenerate_at_key(
    State(state): State<Arc<Collaborators>>,
    (context, Extension(tasks), Path(tail), headers): (
        Option<Extension<AuthContext>>,
        Extension<TaskTracker>,
        Path<String>,
        HeaderMap,
    ),
    body: Bytes,
) -> Response {
    if let Some(key) = tail.strip_suffix(RESET_SUFFIX) {
        return Box::pin(super::reset::respond(
            &state,
            context,
            &super::reset::Call {
                tasks: &tasks,
                key,
                headers: &headers,
                body: &body,
            },
        ))
        .await;
    }
    let Some(key) = tail.strip_suffix("/regenerate") else {
        return ModelError::Detail(StatusCode::NOT_FOUND, "Not Found".to_owned()).into_response();
    };
    Box::pin(respond(
        &state,
        context,
        &Call {
            tasks: &tasks,
            key: Some(key),
            headers: &headers,
            body: &body,
        },
    ))
    .await
}

#[cfg_attr(test, mutants::skip)]
async fn respond(
    state: &Arc<Collaborators>,
    context: Option<Extension<AuthContext>>,
    call: &Call<'_>,
) -> Response {
    let Some((auth, principal)) = authenticate(context) else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let mut data = match decode_request(state, call.body) {
        Ok(data) => data,
        Err(response) => return *response,
    };
    let changed_by = changed_by_header(call.headers);
    // B865's wrapper runs the alert, span and cache effects; a regeneration carries no cacheable object, so data is None
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let deps = management_deps(state, &auth, &body_settings, &limits);
    let run_call = run::Call {
        tasks: call.tasks,
        auth: &auth,
        principal: &principal,
        key: call.key,
        data: data.as_mut(),
        changed_by,
    };
    let future = regenerate_handler(state, state.server.as_ref(), run_call);
    let handler = async move { future.await.map_err(|failure| *failure) };
    match Box::pin(management_endpoint_wrapper::<
        JsonData,
        Response,
        _,
        NoEffects,
        NoEffects,
        SharedCacheEviction,
    >(management_call(FUNCTION_NAME, &auth), deps, handler))
    .await
    {
        Ok(json) => Json(json).into_response(),
        Err(response) => response,
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn authenticate(
    context: Option<Extension<AuthContext>>,
) -> Option<(UserAPIKeyAuth, Principal)> {
    let principal = context?.0.principal;
    let auth = default_management_auth(principal.source_key.0.as_ref()).ok()?;
    Some((auth, principal))
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn management_call<'call>(
    function_name: &'call str,
    auth: &'call UserAPIKeyAuth,
) -> ManagementCall<'call> {
    ManagementCall {
        function_name,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn management_deps<'state>(
    state: &'state Collaborators,
    auth: &'state UserAPIKeyAuth,
    body_settings: &'state RequestBodySettings,
    limits: &'state ApiLimits,
) -> ManagementDeps<'state, NoEffects, NoEffects, SharedCacheEviction> {
    ManagementDeps {
        alert: None,
        span: ManagementSpanDeps {
            transport: None,
            otel_v2_enabled: false,
            body_settings,
            limits,
        },
        cache: &state.eviction,
        default_auth: auth,
        clock: Arc::new(SystemClock),
    }
}

#[cfg_attr(test, mutants::skip)]
async fn regenerate_handler(
    collabs: &Collaborators,
    server: &ServerState,
    call: run::Call<'_>,
) -> Result<JsonData, Box<ManagementFailure<Response>>> {
    run::regenerate(collabs, call)
        .await
        .map_err(|failure| {
            Box::new(ManagementFailure {
                exception: ExceptionFacts::default(),
                error: errors::failure_response(server, "Error regenerating key", &failure),
            })
        })
        .and_then(|response| {
            response
                .project()
                .map(|projection| JsonData::Object(projection.resolved))
                .map_err(|error| {
                    Box::new(ManagementFailure {
                        exception: ExceptionFacts::default(),
                        error: errors::failure_response(
                            server,
                            "Error regenerating key",
                            &CaughtFailure::from(error),
                        ),
                    })
                })
        })
}

#[cfg_attr(test, mutants::skip)]
fn changed_by_header(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(CHANGED_BY_HEADER)
        .and_then(|value| value.to_str().ok())
}

// The regeneration request rejects router_settings over the one MiB bound before decoding the body.
#[cfg_attr(test, mutants::skip)]
fn decode_request(
    state: &Collaborators,
    body: &Bytes,
) -> Result<Option<RegenerateKeyRequest>, Box<Response>> {
    if let Err(error) = router_weights::parse_request_settings(body.as_ref()) {
        let failure = CaughtFailure::Http {
            status: StatusCode::BAD_REQUEST.as_u16(),
            detail: DetailValue::Text(error.to_string()),
        };
        return Err(Box::new(errors::failure_response(
            state.server.as_ref(),
            "Error regenerating key",
            &failure,
        )));
    }
    request_from_body(body)
}

// FastAPI's Optional body: no body, blank text or an explicit null is None; anything else decodes as the request.
#[cfg_attr(test, mutants::skip)]
fn request_from_body(body: &Bytes) -> Result<Option<RegenerateKeyRequest>, Box<Response>> {
    let trimmed = body.as_ref().trim_ascii();
    if trimmed.is_empty() || trimmed == b"null" {
        return Ok(None);
    }
    let value = decode_key_request(body).map_err(|error| {
        Box::new(
            ModelError::Detail(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
        )
    })?;
    RegenerateKeyRequest::read(&value)
        .map(Some)
        .map_err(|error| {
            Box::new(
                ModelError::Detail(StatusCode::UNPROCESSABLE_ENTITY, error.to_string())
                    .into_response(),
            )
        })
}
