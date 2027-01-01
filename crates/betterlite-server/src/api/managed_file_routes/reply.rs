use super::{Call, Failure, JsonValue, Object, Response, ServerState, UserAPIKeyAuth};
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::api::{fine_tuning_reply, request_intake::IntakeFailure};
use crate::failure_hook::{hook::FailureKey, ports::RequestStatus};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::{FailureCall, route_hooks};
use axum::{Json, response::IntoResponse as _};
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_core::api::executed_batch_input::row::batch_error;
use betterlite_core::api::file_content_route::{ErrorEnvelope, error_param_for};
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_openai::files::records::FileDeleted;
use std::{fmt::Display, sync::Arc};

pub(super) fn success(
    server: &ServerState,
    key: &UserAPIKeyAuth,
    data: &Object,
    file: FileDeleted,
    hidden: &Object,
) -> Result<Response, Failure> {
    let logging = Arc::clone(&server.shared.proxy_logging);
    let call_id = data.get("litellm_call_id").and_then(JsonValue::as_str);
    let id = call_id.unwrap_or_default().to_owned();
    drop(server.shared.http.tracker.spawn(async move {
        route_hooks::update_request_status(&logging, &id, RequestStatus::Success).await;
    }));
    let version = env!("CARGO_PKG_VERSION");
    let timing = server.config.sections.detailed_timing;
    let result = fine_tuning_reply::success_headers(version, timing, key, hidden, None);
    let headers = result.map_err(|error| refused(500, &error))?;
    Ok((headers, Json(file)).into_response())
}

pub(super) async fn failure(mut call: Call<'_>, mut error: Failure) -> Response {
    let route = call.parts.uri.path();
    let auth = call.caller.auth;
    let hook = FailureCall {
        request_data: &mut call.data,
        error: &ProxyHookError::Proxy(error.clone()),
        auth,
        key: FailureKey {
            request_route: Some(route.to_owned()),
            team_id: team_id(auth).map(str::to_owned),
            logged_key_metadata: Object::new(),
        },
        error_type: None,
        route: Some(route),
        traceback: None,
        logging: None,
    };
    let logging = call.state.server.shared.proxy_logging.as_ref();
    let _replacement = route_hooks::post_call_failure_hook(logging, hook).await;
    tracing::error!("litellm.proxy.proxy_server.delete_file(): Exception occured - {error}");
    error.param = error_param_for(error.param.as_deref());
    fine_tuning_reply::exception_response(&error)
}

pub(super) fn pre_call(error: TuningError) -> Failure {
    match error {
        TuningError::Proxy(exception) => exception,
        TuningError::Http { status, detail } => refused(status, &detail),
        TuningError::Raised {
            message, status, ..
        } => refused(status.unwrap_or(500), &message),
    }
}

pub(super) fn intake(error: IntakeFailure) -> Failure {
    let mut exception = batch_error(i64::from(error.status.as_u16()), &error.message);
    exception.param = error.param;
    error.error_type.clone_into(&mut exception.error_type);
    Box::new(exception)
}

pub(super) fn refused(status: u16, error: &dyn Display) -> Failure {
    let mut exception = batch_error(i64::from(status), &error.to_string());
    openai_error_type_for(status).clone_into(&mut exception.error_type);
    Box::new(exception)
}

pub(super) fn envelope(error: ErrorEnvelope) -> Failure {
    let mut exception = batch_error(i64::from(error.status), &error.message);
    exception.param = error.param;
    exception.error_type = error.error_type;
    Box::new(exception)
}
