use super::{
    errors,
    events::Diagnostics,
    run::{self, Call, Input},
};
use crate::{
    auth::auth_identity::AuthContext,
    error_body::{AuthenticationFailure, authentication_error},
    state::{
        ServerState,
        auth_key_lookup::{SharedCacheEviction, Slot},
    },
};
use axum::{
    Json,
    body::Bytes,
    extract::{Extension, OriginalUri, State},
    http::HeaderMap,
    response::{IntoResponse as _, Response},
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::key_fields::{
    bulk::BulkUpdateTeamKeysRequest,
    decode::{TypedValue, decode_key_request},
    error::DecodeError,
};
use betterlite_server_management::{
    key_bulk_update::request,
    key_policy_fields::hooks::KeyHooks,
    key_update_write::effects::UpdatedDelivery,
    management_effects::wrapper::{
        ManagementCall, ManagementDeps, ManagementFailure, NoEffects, SystemClock,
        default_management_auth, management_endpoint_wrapper as wrap,
    },
    management_payload::otel_span::ManagementSpanDeps,
};
use std::sync::Arc;
use tokio_util::task::TaskTracker;

#[cfg_attr(test, mutants::skip)]
pub(super) async fn handle(
    State(state): State<Arc<ServerState>>,
    (context, Extension(tasks), OriginalUri(uri), headers, hooks, delivery): (
        Option<Extension<AuthContext>>,
        Extension<TaskTracker>,
        OriginalUri,
        HeaderMap,
        Option<Extension<Arc<KeyHooks>>>,
        Option<Extension<Arc<dyn UpdatedDelivery>>>,
    ),
    body: Bytes,
) -> Response {
    let Some(Extension(identity)) = context else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let auth = match default_management_auth(identity.principal.source_key.0.as_ref()) {
        Ok(auth) => auth,
        Err(_) => return authentication_error(&AuthenticationFailure::Missing),
    };
    let value = match decode_key_request(&body) {
        Ok(value) => value,
        Err(error) => return errors::validation(&error, None),
    };
    let input = match decode(&value, uri.path()) {
        Ok(data) => data,
        Err(error) => return errors::validation(&error, Some(&value.json)),
    };
    let installed = hooks.map_or_else(|| Arc::new(KeyHooks::default()), |Extension(found)| found);
    let sink: Arc<dyn UpdatedDelivery> = match delivery {
        Some(Extension(found)) => found,
        None => Arc::new(Diagnostics),
    };
    let call = Call {
        auth: &auth,
        principal: &identity.principal,
        input: &input,
        tasks: &tasks,
        hooks: &installed,
        delivery: &sink,
        changed_by: headers
            .get("litellm-changed-by")
            .and_then(|header| header.to_str().ok()),
    };
    wrapped(&state, &auth, call).await
}

#[cfg_attr(test, mutants::skip)]
async fn wrapped(state: &Arc<ServerState>, auth: &UserAPIKeyAuth, call: Call<'_>) -> Response {
    let function_name = match call.input {
        Input::Ordinary(_) => "bulk_update_keys",
        Input::Team(_) => "bulk_update_team_keys",
    };
    let management = ManagementCall {
        function_name,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    };
    let eviction = SharedCacheEviction {
        invalidation: Slot::composed(&state.auth_key_lookup)
            .map(|composed| Arc::clone(&composed.invalidation)),
    };
    let settings = Settings::default();
    let limits = ApiLimits::default();
    let deps = ManagementDeps {
        alert: None,
        span: ManagementSpanDeps {
            transport: None,
            otel_v2_enabled: false,
            body_settings: &settings,
            limits: &limits,
        },
        cache: &eviction,
        default_auth: auth,
        clock: Arc::new(SystemClock),
    };
    complete(management, deps, state, call).await
}

#[cfg_attr(test, mutants::skip)]
async fn complete(
    management: ManagementCall<'_>,
    deps: ManagementDeps<'_, NoEffects, NoEffects, SharedCacheEviction>,
    state: &Arc<ServerState>,
    call: Call<'_>,
) -> Response {
    let handler = async {
        run::execute(state, call)
            .await
            .map_err(|error| ManagementFailure {
                exception: ExceptionFacts::default(),
                error: errors::response(&error),
            })
    };
    match Box::pin(wrap::<_, _, _, NoEffects, NoEffects, _>(
        management, deps, handler,
    ))
    .await
    {
        Ok(response) => Json(response).into_response(),
        Err(response) => response,
    }
}

#[cfg_attr(test, mutants::skip)]
fn decode(value: &TypedValue, path: &str) -> Result<Input, DecodeError> {
    if path == "/team/key/bulk_update" {
        return Ok(Input::Team(Box::new(BulkUpdateTeamKeysRequest::read(
            value,
        )?)));
    }
    request::ordinary(value)?;
    Ok(Input::Ordinary(value.clone()))
}
