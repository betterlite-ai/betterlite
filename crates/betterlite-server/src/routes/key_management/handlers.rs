use std::future::Future;
use std::sync::Arc;

use crate::routing::router_weights;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, OriginalUri, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::{ParentOtelSpan, UserAPIKeyAuth};
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_repository::repository::{
    TeamDatabase as RepositoryTeamDatabase, TeamRepository,
};
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::key_management::caller::{CallerFlag, KeyCaller};
use betterlite_server_management::key_management::error::{CaughtFailure, DetailValue};
use betterlite_server_management::key_management::flow::{
    KeyManagementSettings, RouteCall, generate_key, generate_service_account_key,
};
use betterlite_server_management::python_hooks::slots::LoadedHook;
use serde::Deserialize;
use tokio_util::task::TaskTracker;

use super::effects::ProductionEffects;
use super::errors::{
    RouteError, caught_proxy, exception_failure, internal_response, management_failure, render,
};
use super::{KeyManagementState, SERVICE_ACCOUNT_GENERATE_PATH};
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{ModelError, unauthenticated};
use crate::key_access::service_account::TeamDirectory;
use crate::key_create_caller::CreateCaller;
use crate::key_fields::decode::decode_key_request;
use crate::key_fields::request::GenerateKeyRequest;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::routes::key_update::hooks::LoadedHooks;

const NORMAL_FUNCTION: &str = "generate_key_fn";
const SERVICE_FUNCTION: &str = "generate_service_account_key_fn";

// What both routes know before the handler runs; the decoded request and its changed-by header come separately.
struct Call<'call> {
    state: &'call KeyManagementState,
    auth: &'call UserAPIKeyAuth,
    principal: &'call Principal,
    settings: &'call KeyManagementSettings<'call>,
    tasks: &'call TaskTracker,
}

// Both paths mount this handler; the request path picks the service-account flow.
pub(super) async fn generate(
    State(state): State<Arc<KeyManagementState>>,
    caller: Option<Extension<AuthContext>>,
    (OriginalUri(uri), headers): (OriginalUri, HeaderMap),
    Extension(tasks): Extension<TaskTracker>,
    body: Bytes,
) -> Response {
    let Some(Extension(AuthContext { principal })) = caller else {
        return unauthenticated();
    };
    let Ok(auth) = default_management_auth(principal.source_key.0.as_ref()) else {
        return internal_response();
    };
    let service = uri.path() == SERVICE_ACCOUNT_GENERATE_PATH;
    let data = match decode_request(&state, service, body.as_ref()) {
        Ok(data) => data,
        Err(response) => return *response,
    };
    let hooks = match route_hooks(&state, service).await {
        Ok(hooks) => hooks,
        Err(response) => return *response,
    };
    let settings = route_settings(&state, hooks.hooks.generate.as_ref());
    let call = Call {
        state: &state,
        auth: &auth,
        principal: &principal,
        settings: &settings,
        tasks: &tasks,
    };
    let changed_by = headers
        .get("litellm-changed-by")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    respond_generation(&call, &hooks, data, changed_by, service).await
}

async fn respond_generation(
    call: &Call<'_>,
    hooks: &LoadedHooks,
    data: GenerateKeyRequest,
    changed_by: Option<String>,
    service: bool,
) -> Response {
    let function_name = if service {
        SERVICE_FUNCTION
    } else {
        NORMAL_FUNCTION
    };
    Box::pin(wrap(
        call,
        function_name,
        run_flow(call, hooks, data, changed_by.as_deref(), service),
    ))
    .await
    .map_or_else(|error| render(*error), |json| Json(json).into_response())
}

async fn route_hooks(
    state: &KeyManagementState,
    service: bool,
) -> Result<Arc<LoadedHooks>, Box<Response>> {
    let hooks = state.loaded_hooks().await;
    let Some(error) = hooks.error.as_ref() else {
        return Ok(hooks);
    };
    let route = if service {
        RouteError::Service(error.clone())
    } else {
        RouteError::Normal(caught_proxy(&state.server, error))
    };
    Err(Box::new(render(route)))
}

// B865's wrapper around one handler: no alert, no parent span and no cached key, as both generate routes pass.
async fn wrap<'call, Handler>(
    call: &'call Call<'call>,
    function_name: &'call str,
    handler: Handler,
) -> Result<JsonData, Box<RouteError>>
where
    Handler: Future<Output = Result<JsonData, Box<ManagementFailure<RouteError>>>> + Send + 'call,
{
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let no_effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &no_effects, call.auth);
    let management_call = ManagementCall {
        function_name,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: Some(call.auth),
        parent_otel_span: None,
        http_request: None,
    };
    management_endpoint_wrapper::<JsonData, RouteError, _, NoEffects, NoEffects, NoEffects>(
        management_call,
        deps,
        async move { handler.await.map_err(|failure| *failure) },
    )
    .await
    .map_err(Box::new)
}

async fn run_flow(
    call: &Call<'_>,
    hooks: &LoadedHooks,
    mut data: GenerateKeyRequest,
    changed_by: Option<&str>,
    service: bool,
) -> Result<JsonData, Box<ManagementFailure<RouteError>>> {
    let effects = ProductionEffects::new(call.state, hooks, call.auth, call.principal, call.tasks);
    let caller = key_caller(call.auth)
        .map_err(|error| Box::new(failure(call, service, error.to_string())))?;
    let route = RouteCall {
        caller: &caller,
        principal: call.principal,
        settings: call.settings.clone(),
        changed_by,
    };
    let response = if service {
        let directory = team_directory(call.state);
        let teams = directory
            .as_ref()
            .map(|repository| -> &dyn TeamDirectory { repository });
        generate_service_account_key(&effects, teams, &mut data, &route)
            .await
            .map_err(|error| Box::new(management_failure(RouteError::Service(error))))?
    } else {
        generate_key(&effects, &mut data, &route)
            .await
            .map_err(|proxy| Box::new(management_failure(RouteError::Normal(*proxy))))?
    };
    response
        .project()
        .map(|projection| JsonData::Object(projection.resolved))
        .map_err(|error| Box::new(failure(call, service, error.to_string())))
}

fn route_settings<'hook>(
    state: &KeyManagementState,
    hook: Option<&'hook LoadedHook>,
) -> KeyManagementSettings<'hook> {
    let sections = &state.server.config.sections;
    KeyManagementSettings {
        org_admin: sections.org_admin_keys.clone(),
        key_generation: sections.key_access.key_generation.clone(),
        hook,
    }
}

fn team_directory(state: &KeyManagementState) -> Option<TeamRepository<'_>> {
    state.database.as_deref().map(|store| TeamRepository {
        database: RepositoryTeamDatabase {
            db: store,
            writer_db: store,
        },
        use_writer: true,
    })
}

fn failure(call: &Call<'_>, service: bool, message: String) -> ManagementFailure<RouteError> {
    let error = if service {
        RouteError::Service(exception_failure(message))
    } else {
        RouteError::Normal(caught_proxy(
            &call.state.server,
            &exception_failure(message),
        ))
    };
    management_failure(error)
}

// Both generate routes reject router_settings values over the one MiB bound before decoding either request shape.
fn decode_request(
    state: &KeyManagementState,
    service: bool,
    body: &[u8],
) -> Result<GenerateKeyRequest, Box<Response>> {
    if let Err(error) = router_weights::parse_request_settings(body) {
        let failure = CaughtFailure::Http {
            status: StatusCode::BAD_REQUEST.as_u16(),
            detail: DetailValue::Text(error.to_string()),
        };
        let route = if service {
            RouteError::Service(failure)
        } else {
            RouteError::Normal(caught_proxy(&state.server, &failure))
        };
        return Err(Box::new(render(route)));
    }
    decode_key_request(body)
        .and_then(|value| GenerateKeyRequest::read(&value))
        .map_err(|error| {
            Box::new(
                ModelError::Detail(StatusCode::UNPROCESSABLE_ENTITY, error.to_string())
                    .into_response(),
            )
        })
}

#[derive(Deserialize)]
struct AuthSpan {
    #[serde(default)]
    parent_otel_span: Option<ParentOtelSpan>,
}

fn key_caller(auth: &UserAPIKeyAuth) -> Result<KeyCaller, serde_json::Error> {
    let created = CreateCaller::from_auth(auth)?;
    let span: AuthSpan = serde_json::from_value(serde_json::to_value(auth)?)?;
    let is_ui_session_team_key = created.is_ui_session_token();
    Ok(KeyCaller {
        user_id: created.user_id,
        user_role: created.user_role,
        team_id: created.team_id,
        team_service_account: CallerFlag(created.team_service_account),
        is_session_token: CallerFlag(created.is_session_token),
        is_ui_session_team_key: CallerFlag(is_ui_session_team_key),
        parent_otel_span: span.parent_otel_span,
    })
}
