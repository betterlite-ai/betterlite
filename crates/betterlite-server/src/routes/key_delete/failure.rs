use std::collections::BTreeMap;

use axum::http::{HeaderMap, Method};
use axum::response::Response;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_server_management::key_delete::error::KeyDeleteError;

use super::deps::KeyDeleteState;
use crate::api::proxy_diagnostics::BugReportNotices;
use crate::api::proxy_endpoint_support::{CaughtException, HttpFailure, handle_exception_on_proxy};
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure, failure_facts};

const NULL_DELETE_PARAM: &str = "keys";

pub(super) struct DeleteFailure {
    exception: ProxyException,
}

impl DeleteFailure {
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn from_key_delete(error: KeyDeleteError, notices: &BugReportNotices) -> Self {
        if matches!(error, KeyDeleteError::NullDeleteResult) {
            let proxy = ProxyException::new(ProxyExceptionInit {
                message: error.detail(),
                error_type: "internal_server_error".to_owned(),
                param: Some(NULL_DELETE_PARAM.to_owned()),
                code: ExceptionCode::Status(500),
                headers: BTreeMap::new(),
                openai_code: None,
                provider_specific_fields: BTreeMap::new(),
            });
            return Self::proxied(proxy, notices);
        }
        Self::http(error.status_code(), &error.detail(), notices)
    }

    #[cfg_attr(test, mutants::skip)]
    pub(super) fn internal(error: &KeyDeleteError, notices: &BugReportNotices) -> Self {
        Self::http(error.status_code(), &error.detail(), notices)
    }

    #[cfg_attr(test, mutants::skip)]
    fn http(status_code: u16, detail: &str, notices: &BugReportNotices) -> Self {
        let caught = CaughtException::Http(HttpFailure {
            status_code,
            detail: detail.to_owned(),
        });
        Self {
            exception: handle_exception_on_proxy(caught, None, notices, None),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    fn proxied(exception: ProxyException, notices: &BugReportNotices) -> Self {
        Self {
            exception: handle_exception_on_proxy(
                CaughtException::Proxy(exception),
                None,
                notices,
                None,
            ),
        }
    }

    #[cfg_attr(test, mutants::skip)]
    pub(super) fn facts(&self) -> ExceptionFacts {
        let status = self.exception.code.parse::<u16>().ok();
        failure_facts("ProxyException", self.exception.message.clone(), status)
    }
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn error_response(
    state: &KeyDeleteState,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    failure: DeleteFailure,
) -> Response {
    let request = ErrorRequest {
        method,
        path,
        headers,
        span: None,
        span_logger: None,
        otel_v2: false,
        notices: &state.notices,
        include_call_id_in_error_body: false,
    };
    proxy_exception_response(request, ProxyFailure::Exception(&failure.exception))
}
