use std::future::Future;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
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
use betterlite_server_management::key_management::caller::KeyCaller;
use betterlite_server_management::key_management::flow::{
    KeyManagementSettings, generate_key, generate_service_account_key,
};
use serde::Deserialize;

use super::KeyManagementState;
use super::effects::ProductionEffects;
use super::errors::{
    RouteError, caught_proxy, exception_failure, internal_response, management_failure, render,
};
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{ModelError, unauthenticated};
use crate::key_access::service_account::TeamDirectory;
use crate::key_create::caller::CreateCaller;
use crate::key_fields::decode::decode_key_request;
use crate::key_fields::error::DecodeError;
use crate::key_fields::request::GenerateKeyRequest;
use crate::key_fields::response::GenerateKeyResponse;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};

const NORMAL_FUNCTION: &str = "generate_key_fn";
const SERVICE_FUNCTION: &str = "generate_service_account_key_fn";

// What both routes know before the handler runs; the decoded request and its changed-by header come separately.
struct Call<'call> {
    state: &'call KeyManagementState,
    auth: &'call UserAPIKeyAuth,
    principal: &'call Principal,
    settings: &'call KeyManagementSettings<'call>,
}

pub(super) async fn generate(
    State(state): State<Arc<KeyManagementState>>,
    caller: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    enter(state, caller, &headers, &body, false).await
}

pub(super) async fn generate_service_account(
    State(state): State<Arc<KeyManagementState>>,
    caller: Option<Extension<AuthContext>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    enter(state, caller, &headers, &body, true).await
}

async fn enter(
    state: Arc<KeyManagementState>,
    caller: Option<Extension<AuthContext>>,
    headers: &HeaderMap,
    body: &[u8],
    service: bool,
) -> Response {
    let Some(context) = caller else {
        return unauthenticated();
    };
    let principal = context.0.principal;
    let source_key = principal.source_key.0.clone();
    let Ok(auth) = default_management_auth(source_key.as_ref()) else {
        return internal_response();
    };
    let data = match decode(body) {
        Ok(data) => data,
        Err(response) => return response,
    };
    let settings = settings(&state);
    let call = Call {
        state: &state,
        auth: &auth,
        principal: &principal,
        settings: &settings,
    };
    let outcome = if service {
        wrap(
            &call,
            SERVICE_FUNCTION,
            service_body(&call, data, changed_by(headers)),
        )
        .await
    } else {
        wrap(
            &call,
            NORMAL_FUNCTION,
            normal_body(&call, data, changed_by(headers)),
        )
        .await
    };
    respond(outcome)
}

// B865's wrapper around one handler: no alert, no parent span and no cached key, as both generate routes pass.
async fn wrap<'call, Handler>(
    call: &'call Call<'call>,
    function_name: &'call str,
    handler: Handler,
) -> Result<JsonData, RouteError>
where
    Handler: Future<Output = Result<JsonData, ManagementFailure<RouteError>>> + Send + 'call,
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
        handler,
    )
    .await
}

async fn normal_body(
    call: &Call<'_>,
    mut data: GenerateKeyRequest,
    changed_by: Option<String>,
) -> Result<JsonData, ManagementFailure<RouteError>> {
    let effects = ProductionEffects::new(call.state, call.auth, call.principal);
    let caller = key_caller(call.auth).map_err(|error| failure(call, false, error.to_string()))?;
    let response = generate_key(
        &effects,
        &mut data,
        &caller,
        call.principal,
        call.settings,
        changed_by.as_deref(),
    )
    .await
    .map_err(|proxy| management_failure(RouteError::Normal(proxy)))?;
    projected(&response).map_err(|message| failure(call, false, message))
}

async fn service_body(
    call: &Call<'_>,
    mut data: GenerateKeyRequest,
    changed_by: Option<String>,
) -> Result<JsonData, ManagementFailure<RouteError>> {
    let effects = ProductionEffects::new(call.state, call.auth, call.principal);
    let caller = key_caller(call.auth).map_err(|error| failure(call, true, error.to_string()))?;
    let directory = call.state.database.as_deref().map(|store| TeamRepository {
        database: RepositoryTeamDatabase {
            db: store,
            writer_db: store,
        },
        use_writer: true,
    });
    let teams = directory
        .as_ref()
        .map(|repository| repository as &dyn TeamDirectory);
    match generate_service_account_key(
        &effects,
        teams,
        &mut data,
        &caller,
        call.principal,
        call.settings,
        changed_by.as_deref(),
    )
    .await
    {
        Ok(response) => projected(&response).map_err(|message| failure(call, true, message)),
        Err(error) => Err(management_failure(RouteError::Service(error))),
    }
}

fn failure(call: &Call<'_>, service: bool, message: String) -> ManagementFailure<RouteError> {
    let error = if service {
        RouteError::Service(exception_failure(message))
    } else {
        RouteError::Normal(caught_proxy(
            &*call.state.server,
            exception_failure(message),
        ))
    };
    management_failure(error)
}

fn settings(state: &KeyManagementState) -> KeyManagementSettings<'static> {
    KeyManagementSettings {
        org_admin: state.server.config.sections.org_admin_keys.clone(),
        key_generation: state
            .server
            .config
            .sections
            .key_access
            .key_generation
            .clone(),
        hook: None,
    }
}

fn projected(response: &GenerateKeyResponse) -> Result<JsonData, String> {
    match response.project() {
        Ok(projection) => Ok(JsonData::Object(projection.resolved)),
        Err(error) => Err(error.to_string()),
    }
}

fn respond(outcome: Result<JsonData, RouteError>) -> Response {
    match outcome {
        Ok(body) => Json(body).into_response(),
        Err(error) => render(error),
    }
}

fn decode(body: &[u8]) -> Result<GenerateKeyRequest, Response> {
    match decode_key_request(body).and_then(|value| GenerateKeyRequest::read(&value)) {
        Ok(request) => Ok(request),
        Err(error) => Err(validation_error(&error)),
    }
}

fn validation_error(error: &DecodeError) -> Response {
    ModelError::Detail(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response()
}

fn changed_by(headers: &HeaderMap) -> Option<String> {
    let value = headers.get("litellm-changed-by")?;
    Some(value.to_str().ok()?.to_owned())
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
        team_service_account: created.team_service_account,
        is_session_token: created.is_session_token,
        is_ui_session_team_key,
        parent_otel_span: span.parent_otel_span,
    })
}
