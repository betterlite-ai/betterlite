use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_management::key_management::error::CaughtFailure;
use serde::Deserialize;
use tokio_util::task::TaskTracker;

use super::errors;
use super::run;
use super::wiring::{KeyCache, RouteState};
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{AuthenticationFailure, ModelError, authentication_error};
use crate::key_fields::decode::decode_key_request;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementDeps, ManagementFailure, NoEffects, SystemClock,
    default_management_auth, management_endpoint_wrapper,
};
use crate::management_payload::otel_span::ManagementSpanDeps;

const REGENERATE_PATH: &str = "/key/regenerate";
// the trailing dispatcher B1100 reserved: every /key/... tail ends here and only /regenerate maps to a key
const TAIL_PATH: &str = "/key/{*tail}";
const FUNCTION_NAME: &str = "regenerate_key_fn";
const CHANGED_BY_HEADER: &str = "litellm-changed-by";

#[cfg_attr(test, mutants::skip)]
pub(super) fn mount(state: Arc<RouteState>) -> Router {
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

// POST /key/regenerate reads the target from the body, else FastAPI's optional key query parameter.
#[cfg_attr(test, mutants::skip)]
async fn regenerate(
    State(state): State<Arc<RouteState>>,
    context: Option<Extension<AuthContext>>,
    Extension(tasks): Extension<TaskTracker>,
    Query(query): Query<QueryKey>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    respond(
        &state,
        context,
        &tasks,
        query.key.as_deref(),
        &headers,
        &body,
    )
    .await
}

// POST /key/{key:path}/regenerate: the tail minus its /regenerate suffix is the path target.
#[cfg_attr(test, mutants::skip)]
async fn regenerate_at_key(
    State(state): State<Arc<RouteState>>,
    context: Option<Extension<AuthContext>>,
    Extension(tasks): Extension<TaskTracker>,
    Path(tail): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(key) = tail.strip_suffix("/regenerate") else {
        return ModelError::Detail(StatusCode::NOT_FOUND, "Not Found".to_owned()).into_response();
    };
    respond(&state, context, &tasks, Some(key), &headers, &body).await
}

#[cfg_attr(test, mutants::skip)]
async fn respond(
    state: &Arc<RouteState>,
    context: Option<Extension<AuthContext>>,
    tasks: &TaskTracker,
    key: Option<&str>,
    headers: &HeaderMap,
    body: &Bytes,
) -> Response {
    let Some(context) = context else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let principal = context.0.principal;
    let Ok(auth) = default_management_auth(principal.source_key.0.as_ref()) else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let mut data = match request_from_body(body) {
        Ok(data) => data,
        Err(response) => return *response,
    };
    let changed_by = headers
        .get(CHANGED_BY_HEADER)
        .and_then(|value| value.to_str().ok());
    let call = ManagementCall {
        function_name: FUNCTION_NAME,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(&auth),
        parent_otel_span: None,
        http_request: None,
    };
    // B865's wrapper runs the alert, span and cache effects; a regeneration carries no cacheable object, so data is None
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let effects = NoEffects;
    let deps: ManagementDeps<'_, NoEffects, NoEffects, KeyCache> = ManagementDeps {
        alert: None,
        span: ManagementSpanDeps {
            transport: None,
            otel_v2_enabled: false,
            body_settings: &body_settings,
            limits: &limits,
        },
        cache: state.collabs.cache.as_ref(),
        default_auth: &auth,
        clock: Arc::new(SystemClock),
    };
    let server = state.collabs.server.as_ref();
    let collabs = &state.collabs;
    let handler = async {
        run::regenerate(
            collabs,
            tasks,
            &auth,
            &principal,
            key,
            data.as_mut(),
            changed_by,
        )
        .await
        .map_err(|failure| ManagementFailure {
            exception: ExceptionFacts::default(),
            error: errors::failure_response(server, &failure),
        })
        .and_then(|response| {
            response
                .project()
                .map(|projection| JsonData::Object(projection.resolved))
                .map_err(|error| ManagementFailure {
                    exception: ExceptionFacts::default(),
                    error: errors::failure_response(server, &CaughtFailure::from(error)),
                })
        })
    };
    match Box::pin(management_endpoint_wrapper::<
        JsonData,
        Response,
        _,
        NoEffects,
        NoEffects,
        KeyCache,
    >(call, deps, handler))
    .await
    {
        Ok(json) => Json(json).into_response(),
        Err(response) => response,
    }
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
