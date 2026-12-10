use std::future::Future;
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::audit_events::Settings as AuditPolicy;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::caller_identity::audit_identity;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::management_effects::data::ManagementData;
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementDeps, ManagementFailure, NoEffects, SystemClock,
    default_management_auth, management_endpoint_wrapper,
};
use betterlite_server_management::management_payload::otel_span::ManagementSpanDeps;
use betterlite_server_management::proxy_request_contracts::user::UpdateUserRequest;
use betterlite_server_management::user_update::effects::UserUpdateEffects;
use betterlite_server_management::user_update::error::UserUpdateError;
use betterlite_server_management::user_update::service::{
    UpdateCaller, UpdateSettings, update_single_user,
};
use chrono::Utc;
use tokio_util::task::TaskTracker;

use crate::auth::auth_identity::AuthContext;
use crate::error_body::{denial_response, unauthenticated};
use crate::state::ServerState;

use self::state::{RouteCache, UserUpdateRouteState, update_effects};

mod error;
mod request;
mod state;
mod tests;

const UPDATE_PATH: &str = "/user/update";

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    Router::new()
        .route(UPDATE_PATH, post(update_user_handler))
        .with_state(Arc::new(UserUpdateRouteState::build(state)))
}

// The user_update route: the body decodes first, then B052's AuthContext names the caller and B865 wraps the call.
#[cfg_attr(test, mutants::skip)]
async fn update_user_handler(
    State(state): State<Arc<UserUpdateRouteState>>,
    authenticated: Option<Extension<AuthContext>>,
    Extension(tasks): Extension<TaskTracker>,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = authenticated else {
        return unauthenticated();
    };
    let request = match request::decode(body.as_ref()) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    // LiteLLM parses the body before the endpoint runs, and this check refuses the endpoint itself.
    if let Some(error) = audit_callback_rejection(&state.server.config.sections.audit_events) {
        return denial_response(&error.route_exception());
    }
    Box::pin(respond(&state, &request, &context, tasks)).await
}

#[cfg_attr(test, mutants::skip)]
async fn respond(
    state: &UserUpdateRouteState,
    request: &UpdateUserRequest,
    context: &AuthContext,
    tasks: TaskTracker,
) -> Response {
    let presented = context.principal.source_key.0.clone();
    let Some(parts) = read_caller(context, presented.as_ref()) else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    };
    let (auth, caller, identity) = parts;
    let effects = update_effects(state, &auth, identity, tasks);
    let settings = update_settings(state);
    let update_caller = UpdateCaller {
        caller: &caller,
        changed_by: None,
        password_prevalidated: false,
    };
    // LiteLLM's wrapper deletes the request's user_id from the cache even when it names no user.
    let target_id = request.user_id.clone();
    let data = target_id.as_deref().map(ManagementData::UpdateUser);
    let call = ManagementCall {
        function_name: "user_update",
        request_kwargs: JsonObject::new(),
        data: data.as_ref(),
        user_api_key_dict: presented.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    let limits = ApiLimits::default();
    let deps = management_deps(state, &auth, &limits);
    let future = update_future(request, &update_caller, &settings, &effects);
    let handler = async move { future.await.map_err(|failure| *failure) };
    finish(Box::pin(management_endpoint_wrapper::<
        JsonData,
        UserUpdateError,
        _,
        NoEffects,
        NoEffects,
        RouteCache,
    >(call, deps, handler)))
    .await
}

#[cfg_attr(test, mutants::skip)]
fn read_caller(
    context: &AuthContext,
    presented: Option<&UserAPIKeyAuth>,
) -> Option<(UserAPIKeyAuth, CreateCaller, CallerIdentity)> {
    let Ok(auth) = default_management_auth(presented) else {
        tracing::error!("the user update caller cannot be read");
        return None;
    };
    let Ok(caller) = CreateCaller::from_auth(&auth) else {
        tracing::error!("the user update caller fields cannot be read");
        return None;
    };
    let Ok(identity) = audit_identity(&context.principal) else {
        tracing::error!("the user update audit identity cannot be read");
        return None;
    };
    Some((auth, caller, identity))
}

#[cfg_attr(test, mutants::skip)]
fn update_settings(state: &UserUpdateRouteState) -> UpdateSettings<'_> {
    UpdateSettings {
        config: &state.server.config.sections.user_update,
        budget_reset: &state.server.config.sections.budget_reset,
        now: Utc::now(),
        database: &state.zones,
    }
}

#[cfg_attr(test, mutants::skip)]
fn management_deps<'deps>(
    state: &'deps UserUpdateRouteState,
    auth: &'deps UserAPIKeyAuth,
    limits: &'deps ApiLimits,
) -> ManagementDeps<'deps, NoEffects, NoEffects, RouteCache> {
    ManagementDeps {
        alert: None,
        span: ManagementSpanDeps {
            transport: None,
            otel_v2_enabled: false,
            body_settings: &state.server.config.sections.request_body,
            limits,
        },
        cache: &state.cache,
        default_auth: auth,
        clock: Arc::new(SystemClock),
    }
}

#[cfg_attr(test, mutants::skip)]
async fn update_future(
    request: &UpdateUserRequest,
    caller: &UpdateCaller<'_>,
    settings: &UpdateSettings<'_>,
    effects: &dyn UserUpdateEffects,
) -> Result<JsonData, Box<ManagementFailure<UserUpdateError>>> {
    update_single_user(request, caller, settings, effects)
        .await
        .map_err(|error| {
            Box::new(ManagementFailure {
                exception: error::facts(&error),
                error,
            })
        })
}

// audit_log_callbacks needs the proxy's loaded callback registry, which this route does not own.
#[cfg_attr(test, mutants::skip)]
fn audit_callback_rejection(settings: &AuditPolicy) -> Option<UserUpdateError> {
    let configured = &settings.audit_log_callbacks;
    if configured.is_empty() || !settings.is_audit_logging_enabled(None) {
        return None;
    }
    let message = format!(
        "litellm_settings.audit_log_callbacks is configured ({}) but this route cannot deliver audit callbacks",
        configured.join(", ")
    );
    Some(UserUpdateError::http_error(500, &message))
}

#[cfg_attr(test, mutants::skip)]
async fn finish<F>(future: F) -> Response
where
    F: Future<Output = Result<JsonData, UserUpdateError>>,
{
    match future.await {
        Ok(response) => Json(response).into_response(),
        Err(error) => denial_response(&error.route_exception()),
    }
}
