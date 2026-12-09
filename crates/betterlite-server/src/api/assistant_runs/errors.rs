use std::collections::BTreeMap;

use axum::http::Method;
use axum::response::Response;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::WireField;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use crate::api::request_intake::IntakeCaller;
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure};
use crate::error_handlers::unhandled::{UnhandledFailure, unhandled_error_response};
use crate::sse_error_frames::SseFailure;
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
    pub(crate) detail: Option<String>,
}

impl ExceptionView {
    pub(crate) fn plain(message: String) -> Self {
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
        Self {
            detail: Some(message.clone()),
            message,
            error_type: WireField::MISSING,
            param: WireField::MISSING,
            code: WireField::MISSING,
            status: Some(status),
        }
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

    // getattr(e, "code", getattr(e, "status_code", 500)), stringified by ProxyException's constructor
    fn code_text(&self) -> String {
        match &self.code {
            WireField::Missing(_) => self
                .status
                .map_or_else(|| String::from("500"), |status| status.to_string()),
            WireField::Null => String::from("None"),
            WireField::Text(text) => text.clone(),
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
        let exception_code = match &self.code {
            WireField::Missing(_) => ExceptionCode::Status(i64::from(self.status.unwrap_or(500))),
            WireField::Null => ExceptionCode::Text(String::from("None")),
            WireField::Text(text) => ExceptionCode::Text(text.clone()),
        };
        ProxyException::new(ProxyExceptionInit {
            message: self.message.clone(),
            error_type: self.type_text(),
            param: self.param_value(),
            code: exception_code,
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        })
    }

    // What produce_run_stream hands B7324 when it raised: the raw exception's attributes, with
    // the message as its detail so B7324's log line names the failure.
    pub(crate) fn to_sse_failure(&self) -> SseFailure {
        SseFailure {
            status_code: self.status,
            code: self.code_attribute(),
            error_type: self.type_attribute(),
            param: self.param_value(),
            detail: Some(Box::new(JsonValue::String(self.message.clone()))),
            provider_specific_fields: None,
        }
    }

    // sse_error_payload reads the raw exception run_thread's streaming branch raised: its
    // status_code, code, type and param attributes, and a detail only where the class has one.
    pub(crate) fn to_late_failure(&self) -> SseFailure {
        SseFailure {
            status_code: self.status,
            code: self.code_attribute(),
            error_type: self.type_attribute(),
            param: self.param_value(),
            // what the sanitizer frames as the message: the exception's detail, else its message
            detail: Some(Box::new(JsonValue::String(
                self.detail.clone().unwrap_or_else(|| self.message.clone()),
            ))),
            provider_specific_fields: None,
        }
    }

    pub(crate) fn from_sse_failure(failure: &SseFailure) -> Self {
        let message = failure
            .detail
            .as_deref()
            .map_or_else(String::new, |detail| {
                crate::sse_error_frames::exception_detail_parts(detail).0
            });
        Self {
            detail: Some(message.clone()),
            message,
            error_type: failure
                .error_type
                .as_ref()
                .map_or(WireField::MISSING, |text| WireField::Text(text.clone())),
            param: failure
                .param
                .as_ref()
                .map_or(WireField::Null, |text| WireField::Text(text.clone())),
            code: failure
                .code
                .as_ref()
                .map_or(WireField::MISSING, |text| WireField::Text(text.clone())),
            status: failure.status_code,
        }
    }

    // async_assistants_data_generator's error frame: message, type, param and the stringified status code.
    pub(crate) fn error_frame(&self) -> Vec<u8> {
        let mut error = betterlite_openai::openai_base_config::Object::new();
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
        let mut envelope = betterlite_openai::openai_base_config::Object::new();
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
    if exception.code.parse::<i64>().is_ok() {
        proxy_exception_response(request, ProxyFailure::Exception(&exception))
    } else {
        unhandled_error_response(
            request,
            &UnhandledFailure {
                exception_type: "ValueError",
                message: &exception.message,
                cause: None,
            },
        )
    }
}
