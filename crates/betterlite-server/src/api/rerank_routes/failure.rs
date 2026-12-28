use std::collections::BTreeMap;
use std::fmt::Display;

use betterlite_core::api::rerank_provider_plan::plan::RerankException;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_error::envelope::WireField;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};

use betterlite_logging::analytics::python::repr;
use serde::Serialize;

use crate::api::request_intake::IntakeFailure;
use crate::guardrails::callback_caps::errors::ProxyHookError;

use super::decode::RerankDecodeError;

// The four attributes LiteLLM's rerank except block reads off whatever was raised
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub(crate) struct RerankFailure {
    pub(crate) status_code: Option<u16>,
    pub(crate) code: Option<String>,
    pub(crate) error_type: Option<String>,
    pub(crate) param: Option<String>,
    pub(crate) message: String,
    pub(crate) is_http_exception: bool,
}

impl From<UserConfigRefusal> for RerankFailure {
    fn from(refusal: UserConfigRefusal) -> Self {
        let status = refusal.status();
        let (message, param) = match refusal {
            UserConfigRefusal::Invalid { message, param } => (message, param),
            UserConfigRefusal::Build(message) => (message, None),
        };
        Self {
            status_code: Some(status),
            code: None,
            error_type: Some(openai_error_type_for(status).to_owned()),
            param,
            message,
            is_http_exception: false,
        }
    }
}

impl RerankFailure {
    pub(crate) fn internal<T>(error: &T) -> Self
    where
        T: Display + ?Sized,
    {
        Self {
            status_code: None,
            code: None,
            error_type: None,
            param: None,
            message: error.to_string(),
            is_http_exception: false,
        }
    }

    // an HTTPException the route answers as str(e): its status, then the repr of its detail dict
    pub(crate) fn http_detail<Detail>(status: u16, detail: &Detail) -> Self
    where
        Detail: Serialize,
    {
        repr(detail).map_or_else(
            |failure| Self::internal(&failure),
            |text| Self::http_exception(status, &text),
        )
    }

    // FastAPI's HTTPException prints as "status: detail"
    pub(crate) fn http_exception(status: u16, detail: &str) -> Self {
        Self {
            status_code: Some(status),
            code: None,
            error_type: None,
            param: None,
            message: format!("{status}: {detail}"),
            is_http_exception: true,
        }
    }

    const fn raised(message: String) -> Self {
        Self {
            status_code: None,
            code: None,
            error_type: None,
            param: None,
            message,
            is_http_exception: false,
        }
    }

    pub(crate) fn from_decode(error: RerankDecodeError) -> Self {
        match error {
            RerankDecodeError::Limits(limit) => {
                let fields = limit.fields();
                Self {
                    status_code: Some(fields.status),
                    code: None,
                    error_type: Some(fields.error_type.to_owned()),
                    param: Some(fields.param.to_owned()),
                    message: limit.to_string(),
                    is_http_exception: true,
                }
            }
            RerankDecodeError::Body(source) => Self::internal(&source),
        }
    }

    pub(crate) fn from_intake(failure: IntakeFailure) -> Self {
        let IntakeFailure {
            status,
            error_type,
            param,
            message,
        } = failure;
        Self {
            status_code: Some(status.as_u16()),
            code: None,
            error_type: Some(error_type.to_owned()),
            param,
            message,
            is_http_exception: true,
        }
    }

    // exception_type() has already mapped the SDK failure; its status, type and param are the wire values
    pub(crate) fn from_exception(exception: RerankException) -> Self {
        let RerankException { class, message } = exception;
        let metadata = class.metadata();
        Self {
            status_code: Some(metadata.status_code),
            code: None,
            error_type: wire_text(metadata.error_type),
            param: wire_text(metadata.param),
            message,
            is_http_exception: false,
        }
    }

    pub(crate) fn from_hook(error: &ProxyHookError) -> Self {
        match error {
            ProxyHookError::Http { status, detail } => Self::http_exception(*status, detail),
            ProxyHookError::Proxy(exception) => Self {
                status_code: None,
                code: Some(exception.code.clone()),
                error_type: Some(exception.error_type.clone()),
                param: exception.param.clone(),
                message: exception.message.clone(),
                is_http_exception: false,
            },
            ProxyHookError::GuardrailRaised {
                message, status, ..
            } => Self {
                status_code: Some(*status),
                code: None,
                error_type: None,
                param: None,
                message: message.clone(),
                is_http_exception: true,
            },
            ProxyHookError::SensitiveDataRoute(failure) => Self::raised(failure.to_string()),
            ProxyHookError::ModifyResponse(failure) => Self::raised(failure.to_string()),
            ProxyHookError::RejectedRequest { message, .. }
            | ProxyHookError::Provider { message, .. }
            | ProxyHookError::Other(message) => Self::raised(message.clone()),
        }
    }

    // LiteLLM answers the request's call id even when the failure happened before the body parsed
    pub(crate) fn to_proxy_exception(&self, call_id: &str) -> ProxyException {
        let status =
            self.carried_status()
                .unwrap_or(if self.is_http_exception { 400 } else { 500 });
        let fallback = openai_error_type_for(status);
        let error_type = self
            .error_type
            .as_deref()
            .filter(|text| *text != "None")
            .map_or_else(|| String::from(fallback), str::to_owned);
        let param = self
            .param
            .as_deref()
            .filter(|text| *text != "None")
            .map(str::to_owned);
        let mut headers = BTreeMap::new();
        headers.insert(String::from("x-litellm-call-id"), call_id.to_owned());
        ProxyException::new(ProxyExceptionInit {
            message: self.message.clone(),
            error_type,
            param,
            code: ExceptionCode::Status(i64::from(status)),
            headers,
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        })
    }

    // error_status_code: an int status_code first, then ProxyException's decimal-string code
    fn carried_status(&self) -> Option<u16> {
        self.status_code
            .or_else(|| self.code.as_deref().and_then(decimal_status))
    }
}

pub(super) fn wire_text(field: WireField) -> Option<String> {
    match field {
        WireField::Text(text) => Some(text),
        WireField::Null | WireField::Missing(_) => None,
    }
}

pub(super) fn decimal_status(text: &str) -> Option<u16> {
    if text.is_empty() || !text.as_bytes().iter().all(u8::is_ascii_digit) {
        return None;
    }
    text.parse::<u16>().ok()
}
