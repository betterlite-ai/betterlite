use std::collections::BTreeMap;

use axum::Json;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::request_intake::IntakeCaller;
use crate::error_handlers::request::ErrorRequest;
use crate::error_handlers::unhandled::{UnhandledFailure, unhandled_error_response};
use crate::sse_error_frames::{SseFailure, exception_detail_parts};
use crate::state::ServerState;

pub(crate) mod failures;
pub(crate) mod inputs;
pub(crate) mod provider;

// The exception attributes proxy_server.py reads with getattr: absent, present and null, or present with text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExceptionView {
    pub(crate) message: String,
    pub(crate) error_type: WireField,
    pub(crate) param: WireField,
    pub(crate) code: WireField,
    pub(crate) status: Option<u16>,
    // getattr(e, "detail", ...): only HTTPException and litellm's RateLimitError carry one
    pub(crate) detail: Option<Box<str>>,
}

impl ExceptionView {
    pub(crate) const fn plain(message: String) -> Self {
        Self {
            message,
            error_type: WireField::MISSING,
            param: WireField::MISSING,
            code: WireField::MISSING,
            status: None,
            detail: None,
        }
    }

    // FastAPI's HTTPException: a status_code and a detail, no message/type/param/code attributes
    pub(crate) fn http(message: String, status: u16) -> Self {
        let detail = Some(message.clone().into_boxed_str());
        let mut view = Self::plain(message);
        view.detail = detail;
        view.status = Some(status);
        view
    }

    // getattr(e, "code", None) as B7324's SseFailure carries it: absent and null both read as unset
    fn code_attribute(&self) -> Option<String> {
        match &self.code {
            WireField::Missing(_) | WireField::Null => None,
            WireField::Text(text) => Some(text.clone()),
        }
    }

    fn type_attribute(&self) -> Option<String> {
        match &self.error_type {
            WireField::Missing(_) | WireField::Null => None,
            WireField::Text(text) => Some(text.clone()),
        }
    }

    // getattr(e, "type", "None")
    fn type_text(&self) -> String {
        match &self.error_type {
            WireField::Missing(_) | WireField::Null => String::from("None"),
            WireField::Text(text) => text.clone(),
        }
    }

    // getattr(e, "param", "None"): a present null stays null in the ProxyException body
    fn param_value(&self) -> Option<String> {
        match &self.param {
            WireField::Missing(_) => Some(String::from("None")),
            WireField::Null => None,
            WireField::Text(text) => Some(text.clone()),
        }
    }

    // async_assistants_data_generator: code=getattr(e, "status_code", 500), ignoring any code attribute
    fn generator_code(&self) -> String {
        self.status
            .map_or_else(|| String::from("500"), |status| status.to_string())
    }

    // getattr(e, "type", "None") reaches to_dict as given: the string default or null.
    fn wire_type(&self) -> JsonValue {
        match &self.error_type {
            WireField::Missing(_) => JsonValue::String(String::from("None")),
            WireField::Null => JsonValue::Null,
            WireField::Text(text) => JsonValue::String(text.clone()),
        }
    }

    // getattr(e, "param", "None") reaches to_dict as given, string default included
    fn wire_param(&self) -> JsonValue {
        match &self.param {
            WireField::Missing(_) => JsonValue::String(String::from("None")),
            WireField::Null => JsonValue::Null,
            WireField::Text(text) => JsonValue::String(text.clone()),
        }
    }

    pub(crate) fn to_proxy_exception(&self) -> ProxyException {
        let init = ProxyExceptionInit {
            message: self.message.clone(),
            error_type: self.type_text(),
            param: self.param_value(),
            code: self.proxy_code(),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        };
        ProxyException::new(init)
    }

    // int(exc.code) as openai_exception_handler reads it, with a missing code as the status
    fn proxy_code(&self) -> ExceptionCode {
        match &self.code {
            WireField::Missing(_) => ExceptionCode::Status(i64::from(self.status.unwrap_or(500))),
            WireField::Null => ExceptionCode::Text(String::from("None")),
            WireField::Text(text) => ExceptionCode::Text(text.clone()),
        }
    }

    // sse_error_payload reads the raw exception's status_code, code, type, param and detail attributes.
    pub(crate) fn to_late_failure(&self) -> SseFailure {
        SseFailure {
            status_code: self.status,
            code: self.code_attribute(),
            error_type: self.type_attribute(),
            param: self.param_value(),
            // what the sanitizer frames as the message: the exception's detail, else its message
            detail: Some(Box::new(JsonValue::String(
                self.detail
                    .as_deref()
                    .map_or_else(|| self.message.clone(), ToOwned::to_owned),
            ))),
            provider_specific_fields: None,
        }
    }

    pub(crate) fn from_sse_failure(failure: &SseFailure) -> Self {
        let message = failure
            .detail
            .as_deref()
            .map_or_else(String::new, |detail| exception_detail_parts(detail).0);
        let error_type = failure
            .error_type
            .as_ref()
            .map_or(WireField::MISSING, |text| WireField::Text(text.clone()));
        let param = failure
            .param
            .as_ref()
            .map_or(WireField::Null, |text| WireField::Text(text.clone()));
        let code = failure
            .code
            .as_ref()
            .map_or(WireField::MISSING, |text| WireField::Text(text.clone()));
        Self {
            detail: Some(message.clone().into_boxed_str()),
            message,
            error_type,
            param,
            code,
            status: failure.status_code,
        }
    }

    // async_assistants_data_generator's error frame: message, type, param and the stringified status code.
    pub(crate) fn error_frame(&self) -> Vec<u8> {
        let mut error = JsonMap::new();
        error.insert(
            String::from("message"),
            JsonValue::String(self.message.clone()),
        );
        error.insert(String::from("type"), self.wire_type());
        error.insert(String::from("param"), self.wire_param());
        error.insert(
            String::from("code"),
            JsonValue::String(self.generator_code()),
        );
        let mut envelope = JsonMap::new();
        envelope.insert(String::from("error"), JsonValue::Object(error));
        format!("data: {}\n\n", JsonValue::Object(envelope)).into_bytes()
    }
}

// openai_exception_handler does int(exc.code); a code that cannot be an int reaches the unhandled 500.
pub(crate) fn route_error(
    server: &ServerState,
    caller: &IntakeCaller,
    view: &ExceptionView,
) -> Response {
    let exception = view.to_proxy_exception();
    if exception.code.parse::<i64>().is_ok() {
        // to_dict writes the attributes as getattr found them: the shared type string serves an absent or
        // textual type, and only a present-null type keeps the view's null
        let body = ErrorResponse {
            error: ErrorObject {
                message: exception.message.clone(),
                error_type: match &view.error_type {
                    WireField::Null => WireField::Null,
                    WireField::Missing(_) | WireField::Text(_) => {
                        WireField::Text(exception.error_type.clone())
                    }
                },
                param: exception
                    .param
                    .clone()
                    .map_or(WireField::Null, WireField::Text),
                code: WireField::Text(exception.code.clone()),
            },
        };
        let status = status_for_code(&exception.code);
        (status, Json(body)).into_response()
    } else {
        unhandled_run_error(server, caller, &exception.message)
    }
}

// the route's except for a code int() rejects: the shared unhandled 500 reports the ValueError and its message
fn unhandled_run_error(server: &ServerState, caller: &IntakeCaller, message: &str) -> Response {
    let request = ErrorRequest {
        method: &Method::POST,
        path: caller.uri.path(),
        headers: &caller.headers,
        span: None,
        span_logger: None,
        otel_v2: false,
        notices: server.proxy_diagnostics.notices.as_ref(),
        include_call_id_in_error_body: server
            .config
            .sections
            .error_body_call_id
            .include_call_id_in_error_body,
    };
    unhandled_error_response(
        request,
        &UnhandledFailure {
            exception_type: "ValueError",
            message,
            cause: None,
        },
    )
}

// error_handlers::handlers::failure_status: the numeric code picks the HTTP status, anything else 500
fn status_for_code(code: &str) -> StatusCode {
    code.parse::<u16>()
        .ok()
        .and_then(|status| StatusCode::from_u16(status).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}
