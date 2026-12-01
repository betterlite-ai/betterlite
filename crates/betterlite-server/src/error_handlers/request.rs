use axum::http::header;
use axum::http::{HeaderMap, Method, StatusCode};
use betterlite_error::proxy_exception::ProxyException;
// ast-grep-ignore: no-long-names
use betterlite_error::proxy_exception::model_access_denied::ModelAccessDeniedProxyException;
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_models::decisions::Json;
use serde::{Deserialize, Serialize};

use crate::admin_settings_views::denial::ModelAccessError;
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::request_error_span::ServerSpanLogger;

pub struct ErrorRequest<'request> {
    pub method: &'request Method,
    pub path: &'request str,
    pub headers: &'request HeaderMap,
    pub span: Option<LiveSpan>,
    pub span_logger: Option<&'request ServerSpanLogger>,
    pub otel_v2: bool,
    pub notices: &'request BugReportNotices,
    pub include_call_id_in_error_body: bool,
}

impl ErrorRequest<'_> {
    pub(super) fn content_type(&self) -> Option<&str> {
        self.headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
    }
}

// openai_exception_handler takes the ProxyException and its model-access-denied subclass
#[derive(Debug, Clone, Copy)]
pub enum ProxyFailure<'failure> {
    Exception(&'failure ProxyException),
    // ast-grep-ignore: no-long-names
    ModelDenied(&'failure ModelAccessDeniedProxyException),
}

impl<'failure> ProxyFailure<'failure> {
    #[must_use]
    pub const fn exception(self) -> &'failure ProxyException {
        match self {
            Self::Exception(exception) => exception,
            Self::ModelDenied(denial) => denial.as_proxy_exception(),
        }
    }

    #[must_use]
    pub const fn class_name(self) -> &'static str {
        match self {
            Self::Exception(_) => "ProxyException",
            Self::ModelDenied(_) => "ModelAccessDeniedProxyException",
        }
    }
}

impl ModelAccessError for ProxyFailure<'_> {
    // ast-grep-ignore: no-long-names
    fn model_access_denial(&self) -> Option<&ModelAccessDeniedProxyException> {
        match self {
            Self::Exception(_) => None,
            Self::ModelDenied(denial) => Some(*denial),
        }
    }
}

// StarletteHTTPException as the handlers see it
pub struct HttpException {
    pub status: StatusCode,
    pub detail: Json,
    pub headers: HeaderMap,
}

// public_validation_errors keeps only type, loc and msg for the response
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationIssue {
    #[serde(rename = "type")]
    pub error_type: String,
    pub loc: Vec<LocationPart>,
    pub msg: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LocationPart {
    Field(String),
    Index(usize),
}

// StandardLoggingPayloadSetup.get_error_information for an exception that is not a ProxyException
#[must_use]
pub fn failure_facts(class_name: &str, message: String, status: Option<u16>) -> ExceptionFacts {
    ExceptionFacts {
        class_name: class_name.to_owned(),
        class: None,
        message: Some(message),
        code: None,
        status_code: status,
        response_status_code: status,
        llm_provider: None,
        category: None,
        rate_limit_type: None,
        budget_entity_type: None,
        budget_entity_id: None,
        budget_limit: None,
        budget_spend: None,
        proxy_type: None,
        headers: None,
        response_headers: None,
        litellm_response_headers: None,
        traceback_lines: Vec::new(),
    }
}
