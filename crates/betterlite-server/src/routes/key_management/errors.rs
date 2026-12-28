use std::panic::Location;

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_error::envelope::DetailBody;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_server_management::key_management::error::{CaughtFailure, DetailValue};
use serde::Serialize;

use crate::api::proxy_endpoint_support::{
    CaughtException, FailureFacts, HttpFailure, handle_exception_on_proxy,
};
use crate::error_body::ModelError;
use crate::management_effects::wrapper::ManagementFailure;
use crate::sso_login_entry::response;
use crate::state::ServerState;

// The failure either route answers with: the normal route wraps it in B2400's ProxyException, the service route keeps its FastAPI shape.
pub(super) enum RouteError {
    Normal(ProxyException),
    Service(CaughtFailure),
}

pub(super) fn management_failure(error: RouteError) -> ManagementFailure<RouteError> {
    // the wrapper reads these facts only when the call carries a live parent span, and these routes pass none
    ManagementFailure {
        exception: ExceptionFacts::default(),
        error,
    }
}

pub(super) const fn exception_failure(message: String) -> CaughtFailure {
    CaughtFailure::Failure {
        class: "Exception",
        message,
    }
}

pub(super) fn render(error: RouteError) -> Response {
    match error {
        RouteError::Normal(proxy) => response::proxy_exception(&proxy),
        RouteError::Service(failure) => render_service(&failure),
    }
}

fn render_service(failure: &CaughtFailure) -> Response {
    match failure {
        CaughtFailure::Http { status, detail } => detail_response(*status, detail),
        CaughtFailure::Proxy(proxy) => response::proxy_exception(proxy),
        CaughtFailure::Failure { .. } => internal_response(),
    }
}

#[derive(Serialize)]
struct ErrorMessage<'detail> {
    error: &'detail str,
}

// HTTPException keeps its FastAPI body: the detail string itself, or the {"error": ...} mapping.
fn detail_response(status: u16, detail: &DetailValue) -> Response {
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    match detail {
        DetailValue::Text(text) => ModelError::Detail(code, text.clone()).into_response(),
        DetailValue::Error(message) => (
            code,
            Json(DetailBody {
                detail: ErrorMessage { error: message },
            }),
        )
            .into_response(),
    }
}

#[derive(Serialize)]
struct InternalBody<'body> {
    error: InternalMessage<'body>,
}

#[derive(Serialize)]
struct InternalMessage<'body> {
    message: &'body str,
    r#type: &'body str,
}

// FastAPI's generic handler for an exception no endpoint caught.
pub(super) fn internal_response() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(InternalBody {
            error: InternalMessage {
                message: "Internal server error",
                r#type: "internal_server_error",
            },
        }),
    )
        .into_response()
}

// B2400's handle_exception_on_proxy, which the normal route calls for every failure it catches.
pub(super) fn caught_proxy(state: &ServerState, failure: &CaughtFailure) -> ProxyException {
    let exception = match failure {
        CaughtFailure::Http { status, detail } => CaughtException::Http(HttpFailure {
            status_code: *status,
            detail: detail.text().to_owned(),
        }),
        CaughtFailure::Proxy(proxy) => CaughtException::Proxy(proxy.as_ref().clone()),
        CaughtFailure::Failure { class, message } => CaughtException::Failure(FailureFacts {
            message,
            exception_type: class,
            status_code: None,
            param: None,
            database_error: None,
            location: Location::caller(),
        }),
    };
    handle_exception_on_proxy(exception, None, &*state.proxy_diagnostics.notices, None)
}
