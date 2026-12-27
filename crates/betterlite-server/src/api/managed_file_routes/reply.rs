use std::fmt::Display;
use std::sync::Arc;

use axum::Json;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::executed_batch_input::row::batch_error;
use betterlite_core::api::file_content_route::{ErrorEnvelope, error_param_for};
use betterlite_error::proxy_exception::openai_error_type_for;
use betterlite_openai::files::records::FileDeleted;
use betterlite_openai::openai_base_config::Object;

use super::{Call, Failure, ServerState};
use crate::api::fine_tuning_reply;
use crate::api::fine_tuning_routes::ports::TuningError;
use crate::api::request_intake::IntakeFailure;
use crate::failure_hook::hook::FailureKey;
use crate::failure_hook::ports::RequestStatus;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::{FailureCall, route_hooks};

pub(super) struct Deleted {
    pub(super) file: FileDeleted,
    pub(super) hidden: Object,
}

pub(super) fn success(
    server: &ServerState,
    key: &UserAPIKeyAuth,
    data: &Object,
    reply: Deleted,
) -> Result<Response, Failure> {
    let logging = Arc::clone(&server.shared.proxy_logging);
    let id = data
        .get("litellm_call_id")
        .and_then(JsonValue::as_str)
        .unwrap_or_default()
        .to_owned();
    drop(server.shared.http.tracker.spawn(async move {
        route_hooks::update_request_status(&logging, &id, RequestStatus::Success).await;
    }));
    let headers = fine_tuning_reply::success_headers(
        env!("CARGO_PKG_VERSION"),
        server.config.sections.detailed_timing,
        key,
        &reply.hidden,
        None,
    )
    .map_err(|error| refused(500, &error))?;
    Ok((headers, Json(reply.file)).into_response())
}

pub(super) async fn failure(mut call: Call<'_>, mut error: Failure) -> Response {
    let route = call.parts.uri.path();
    let auth = call.caller.auth;
    let original = ProxyHookError::Proxy(error.clone());
    let hook = FailureCall {
        request_data: &mut call.data,
        error: &original,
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
    let logging = &call.state.server.shared.proxy_logging;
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
