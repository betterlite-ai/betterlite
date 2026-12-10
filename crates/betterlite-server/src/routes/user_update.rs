use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::caller_identity::caller_identity;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::management_effects::data::ManagementData;
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementDeps, ManagementFailure, NoEffects, SystemClock,
    default_management_auth, management_endpoint_wrapper,
};
use betterlite_server_management::management_payload::otel_span::ManagementSpanDeps;
use betterlite_server_management::proxy_request_contracts::user::UpdateUserRequest;
use betterlite_server_management::user_update::error::UserUpdateError;
use betterlite_server_management::user_update::service::{
    UpdateCaller, UpdateSettings, update_single_user,
};
use chrono::Utc;

use crate::auth::auth_identity::AuthContext;
use crate::error_body::{denial_response, unauthenticated};
use crate::state::ServerState;

use self::state::{RouteCache, UserUpdateRouteState, update_effects};

mod error;
mod request;
mod state;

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
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = authenticated else {
        return unauthenticated();
    };
    let request = match request::decode(body.as_ref()) {
        Ok(request) => request,
        Err(response) => return *response,
    };
    respond(&state, request, &context).await
}

#[cfg_attr(test, mutants::skip)]
async fn respond(
    state: &UserUpdateRouteState,
    request: UpdateUserRequest,
    context: &AuthContext,
) -> Response {
    let presented = context.principal.source_key.0.clone();
    let Ok(auth) = default_management_auth(presented.as_ref()) else {
        tracing::error!("the user update caller cannot be read");
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    };
    let Ok(caller) = CreateCaller::from_auth(&auth) else {
        tracing::error!("the user update caller fields cannot be read");
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    };
    let Ok(identity) = caller_identity(&context.principal) else {
        tracing::error!("the user update audit identity cannot be read");
        return (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response();
    };
    let effects = update_effects(state, &auth, identity);
    let settings = UpdateSettings {
        config: &state.server.config.sections.user_update,
        budget_reset: &state.server.config.sections.budget_reset,
        now: Utc::now(),
        database: &state.zones,
    };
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
    let deps: ManagementDeps<'_, NoEffects, NoEffects, RouteCache> = ManagementDeps {
        alert: None,
        span: ManagementSpanDeps {
            transport: None,
            otel_v2_enabled: false,
            body_settings: &state.server.config.sections.request_body,
            limits: &limits,
        },
        cache: &state.cache,
        default_auth: &auth,
        clock: Arc::new(SystemClock),
    };
    let future = async move {
        update_single_user(&request, &update_caller, &settings, &effects)
            .await
            .map_err(|error| ManagementFailure {
                exception: error::facts(&error),
                error,
            })
    };
    match Box::pin(management_endpoint_wrapper::<
        JsonData,
        UserUpdateError,
        _,
        NoEffects,
        NoEffects,
        RouteCache,
    >(call, deps, future))
    .await
    {
        Ok(response) => Json(response).into_response(),
        Err(error) => denial_response(&error.route_exception()),
    }
}
