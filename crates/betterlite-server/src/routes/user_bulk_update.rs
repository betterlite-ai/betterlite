use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_logging::logging_metadata::exception::failure_facts;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::management_effects::wrapper::{
    ManagementCall, ManagementDeps, ManagementFailure, NoEffects, SystemClock,
    default_management_auth, management_endpoint_wrapper,
};
use betterlite_server_management::management_payload::otel_span::ManagementSpanDeps;
use betterlite_server_management::user_bulk_update::error::BulkError;
use betterlite_server_management::user_bulk_update::postgres::PostgresBulk;
use betterlite_server_management::user_bulk_update::{BulkContext, bulk_user_update};
use betterlite_server_management::user_contracts::bulk_update::BulkUpdateUserRequest;
use betterlite_server_management::user_contracts::decode_bulk_user_request;
use betterlite_server_management::user_update::service::{UpdateCaller, UpdateSettings};
use chrono::Utc;
use tokio_util::task::TaskTracker;

use self::state::BulkState;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::unauthenticated;
use crate::routes::customer_validation::validation_error;
use crate::state::ServerState;
use crate::state::auth_key_lookup::{SharedCacheEviction, Slot};

mod audit;
mod response;
mod state;

#[cfg_attr(test, mutants::skip)]
pub(crate) fn routes(server: &Arc<ServerState>) -> Router {
    Router::new()
        .route("/user/bulk_update", post(handler))
        .with_state(Arc::new(BulkState::build(server)))
}

#[cfg_attr(test, mutants::skip)]
async fn handler(
    State(state): State<Arc<BulkState>>,
    auth: Option<Extension<AuthContext>>,
    Extension(tasks): Extension<TaskTracker>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(Extension(context)) = auth else {
        return unauthenticated();
    };
    let request = match decode_bulk_user_request(body.as_ref(), BulkUpdateUserRequest::from_value) {
        Ok(request) => request,
        Err(error) => return validation_error("value_error", format!("Value error, {error}")),
    };
    let changed_by = headers
        .get("litellm-changed-by")
        .and_then(|value| value.to_str().ok());
    match Box::pin(execute(&state, &request, &context, changed_by, tasks)).await {
        Ok(result) => result,
        Err(error) => response::error(&error),
    }
}

#[cfg_attr(test, mutants::skip)]
async fn execute(
    state: &BulkState,
    request: &BulkUpdateUserRequest,
    context: &AuthContext,
    changed_by: Option<&str>,
    tasks: TaskTracker,
) -> Result<Response, BulkError> {
    let auth = default_management_auth(context.principal.source_key.0.as_ref())
        .map_err(|_error| BulkError::ResponseShape)?;
    let caller = CreateCaller::from_auth(&auth)?;
    if state.store.is_some() {
        audit::check_callbacks(&state.server.config.sections.audit_events)?;
    }
    let effects = state.effects(
        auth.clone(),
        caller.identity(),
        changed_by.map(str::to_owned),
        tasks,
    );
    let backend = PostgresBulk {
        users: &effects,
        checker: &state.checker,
    };
    let call_context = BulkContext {
        caller: UpdateCaller {
            caller: &caller,
            changed_by,
            password_prevalidated: false,
        },
        settings: UpdateSettings {
            config: &state.server.config.sections.user_update,
            budget_reset: &state.server.config.sections.budget_reset,
            now: Utc::now(),
            database: &state.zones,
        },
        effects: &backend,
    };
    managed(state, request, &call_context, &auth).await
}

#[cfg_attr(test, mutants::skip)]
async fn managed(
    state: &BulkState,
    request: &BulkUpdateUserRequest,
    context: &BulkContext<'_>,
    auth: &UserAPIKeyAuth,
) -> Result<Response, BulkError> {
    let cache = SharedCacheEviction {
        invalidation: Slot::composed(&state.server.auth_key_lookup)
            .map(|composed| Arc::clone(&composed.invalidation)),
    };
    let limits = ApiLimits::default();
    let deps: ManagementDeps<'_, NoEffects, NoEffects, _> = ManagementDeps {
        alert: None,
        span: ManagementSpanDeps {
            transport: None,
            otel_v2_enabled: false,
            body_settings: &state.server.config.sections.request_body,
            limits: &limits,
        },
        cache: &cache,
        default_auth: auth,
        clock: Arc::new(SystemClock),
    };
    let call = ManagementCall {
        function_name: "bulk_user_update",
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    };
    let result = management_endpoint_wrapper(call, deps, async {
        bulk_user_update(request, context)
            .await
            .map_err(|error| ManagementFailure {
                exception: failure_facts("HTTPException", error.to_string(), Some(error.status())),
                error,
            })
    })
    .await?;
    Ok(Json(result).into_response())
}
