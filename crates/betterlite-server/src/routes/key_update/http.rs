use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::database_replica::availability::Availability;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::error_body::denial_response;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_patch_fields::Row;
use betterlite_server_management::key_update::error::caught;
use betterlite_server_management::key_update::run;
use betterlite_server_management::python_hooks::PythonHooks;
use tokio_util::task::TaskTracker;

use super::context::{UpdateCall, build_checks, build_context, build_effects};
use super::effects::ProductionEffects;
use super::support::failure;
use super::wiring::UpdateState;
use super::wrapper::{UpdateCache, management_deps};
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{AuthenticationFailure, ModelError, authentication_error};
use crate::key_fields::decode::decode_key_request;
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper,
};
use crate::routing::router_weights;
use betterlite_server_management::management_effects::data::ManagementData;
use secrecy::ExposeSecret;

pub(super) const UPDATE_PATH: &str = "/key/update";
const FUNCTION_NAME: &str = "update_key_fn";
const CHANGED_BY_HEADER: &str = "litellm-changed-by";

pub(super) type UpdateParts = (
    Option<Extension<AuthContext>>,
    Extension<TaskTracker>,
    Extension<Arc<PythonHooks>>,
    HeaderMap,
);

#[cfg_attr(test, mutants::skip)]
pub(super) async fn update(
    State(state): State<Arc<UpdateState>>,
    (context, Extension(tasks), Extension(python), headers): UpdateParts,
    body: Bytes,
) -> Response {
    let Some((auth, principal)) = authenticate(context) else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    if let Err(error) = router_weights::parse_request_settings(body.as_ref()) {
        let exception = ProxyException::new(ProxyExceptionInit {
            message: error.to_string(),
            error_type: "auth_error".to_owned(),
            param: Some("None".to_owned()),
            code: ExceptionCode::Status(400_i64),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        });
        return proxy_response(&exception);
    }
    let data = match request_from_body(&body) {
        Ok(data) => data,
        Err(response) => return *response,
    };
    let header = headers
        .get(CHANGED_BY_HEADER)
        .and_then(|value| value.to_str().ok());
    let caller = match CreateCaller::from_auth(&auth) {
        Ok(caller) => caller,
        Err(error) => return proxy_response(&caught(failure(error.to_string()))),
    };
    let call = UpdateCall {
        state: &state,
        auth: &auth,
        principal: &principal,
        caller: &caller,
        tasks: &tasks,
        python: &python,
        changed_by: header,
    };
    match Box::pin(run_update(call, data)).await {
        Ok(row) => Json(row).into_response(),
        Err(response) => *response,
    }
}

#[cfg_attr(test, mutants::skip)]
async fn run_update(call: UpdateCall<'_>, data: UpdateKeyRequest) -> Result<Row, Box<Response>> {
    let availability = Availability::default();
    let context = build_context(call.state, call.python, call.tasks, &availability).await;
    let checks = build_checks(call.state, &context);
    let effects = build_effects(&call, &context, &checks);
    Box::pin(run_wrapped(call.auth, &effects, data)).await
}

#[cfg_attr(test, mutants::skip)]
async fn run_wrapped(
    auth: &UserAPIKeyAuth,
    effects: &ProductionEffects<'_>,
    data: UpdateKeyRequest,
) -> Result<Row, Box<Response>> {
    let body_settings = RequestBodySettings::default();
    let limits = ApiLimits::default();
    let no_effects = NoEffects;
    let cache = UpdateCache {
        composed: effects.composed,
    };
    let deps = management_deps(auth, &cache, &body_settings, &limits, &no_effects);
    let key = data.base.key_fields.key.clone().flatten();
    let cached = key
        .as_ref()
        .map(ExposeSecret::expose_secret)
        .map(ManagementData::UpdateKey);
    let call = ManagementCall {
        function_name: FUNCTION_NAME,
        request_kwargs: JsonObject::new(),
        data: cached.as_ref(),
        user_api_key_dict: Some(auth),
        parent_otel_span: None,
        http_request: None,
    };
    let handler = async move {
        Box::pin(run(effects, data))
            .await
            .map_err(|proxy| ManagementFailure {
                exception: ExceptionFacts::default(),
                error: Box::new(proxy_response(&proxy)),
            })
    };
    Box::pin(management_endpoint_wrapper(call, deps, handler)).await
}

#[cfg_attr(test, mutants::skip)]
fn authenticate(context: Option<Extension<AuthContext>>) -> Option<(UserAPIKeyAuth, Principal)> {
    let principal = context?.0.principal;
    let auth = default_management_auth(principal.source_key.0.as_ref()).ok()?;
    Some((auth, principal))
}

#[cfg_attr(test, mutants::skip)]
fn request_from_body(body: &Bytes) -> Result<UpdateKeyRequest, Box<Response>> {
    let value = decode_key_request(body).map_err(|error| {
        Box::new(
            ModelError::Detail(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
        )
    })?;
    UpdateKeyRequest::read(&value).map_err(|error| {
        Box::new(
            ModelError::Detail(StatusCode::UNPROCESSABLE_ENTITY, error.to_string()).into_response(),
        )
    })
}

#[cfg_attr(test, mutants::skip)]
fn proxy_response(proxy: &ProxyException) -> Response {
    tracing::error!("Error updating key: {}", proxy.message);
    denial_response(proxy)
}
