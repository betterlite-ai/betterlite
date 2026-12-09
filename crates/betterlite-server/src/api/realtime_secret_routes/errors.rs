use std::collections::BTreeMap;
use std::fmt::Display;

use axum::response::Response;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};

use super::hooks::{FailureInfo, HookError};

// Which handler raised, so an HTTPException's message is extracted the way its source branch does
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    ClientSecret,
    Transcription,
}

impl Route {
    // LiteLLM's call_type, one per handler
    pub(crate) const fn call_type(self) -> &'static str {
        match self {
            Self::ClientSecret => "acreate_realtime_client_secret",
            Self::Transcription => "acreate_realtime_transcription_session",
        }
    }

    fn http_message(self, status: u16, detail: &str) -> String {
        match self {
            Self::ClientSecret => format!("{status}: {detail}"),
            Self::Transcription => detail.to_owned(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Raised {
    #[error("{}", .0.message)]
    Proxy(Box<ProxyException>),
    #[error("{status}: {detail}")]
    Http { status: u16, detail: String },
    #[error("{message}")]
    Other {
        message: String,
        status: Option<u16>,
    },
}

impl From<String> for Raised {
    fn from(message: String) -> Self {
        Self::Other {
            message,
            status: None,
        }
    }
}

impl From<(String, u16)> for Raised {
    fn from((message, status): (String, u16)) -> Self {
        Self::Other {
            message,
            status: Some(status),
        }
    }
}

impl Raised {
    pub(crate) fn internal<E>(error: &E) -> Self
    where
        E: Display + ?Sized,
    {
        Self::Other {
            message: error.to_string(),
            status: None,
        }
    }

    pub(crate) fn hook(error: HookError) -> Self {
        match error {
            HookError::Proxy(exception) => Self::Proxy(exception),
            HookError::Http { status, detail } => Self::Http { status, detail },
            HookError::Other { message } => Self::Other {
                message,
                status: None,
            },
        }
    }

    pub(crate) fn failure_info(&self) -> FailureInfo<'_> {
        match self {
            Self::Proxy(exception) => FailureInfo {
                proxy: Some(exception),
                message: exception.message.clone(),
                status: None,
            },
            Self::Http { status, detail } => FailureInfo {
                proxy: None,
                message: format!("{status}: {detail}"),
                status: Some(*status),
            },
            Self::Other { message, status } => FailureInfo {
                proxy: None,
                message: message.clone(),
                status: *status,
            },
        }
    }

    pub(crate) fn into_proxy(self, route: Route) -> ProxyException {
        match self {
            Self::Proxy(exception) => *exception,
            Self::Http { status, detail } => ProxyException::new(ProxyExceptionInit {
                message: route.http_message(status, &detail),
                error_type: openai_error_type_for(status).to_owned(),
                param: None,
                code: ExceptionCode::Status(i64::from(status)),
                headers: BTreeMap::new(),
                openai_code: None,
                provider_specific_fields: BTreeMap::new(),
            }),
            Self::Other { message, status } => {
                let answer_status = status.unwrap_or(500_u16);
                ProxyException::new(ProxyExceptionInit {
                    message,
                    error_type: openai_error_type_for(answer_status).to_owned(),
                    param: None,
                    code: ExceptionCode::Status(i64::from(answer_status)),
                    headers: BTreeMap::new(),
                    openai_code: None,
                    provider_specific_fields: BTreeMap::new(),
                })
            }
        }
    }
}

// B003's unhandled500 answer for everything after the route's try block
pub(crate) fn internal_answer() -> Response {
    const BODY: &[u8] =
        br#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;
    super::response::json_answer(500, BODY.to_vec())
}

// The decoded contract was a different variant than the endpoint asked for
pub(crate) fn shape_error() -> Raised {
    Raised::Other {
        message: String::from("the realtime record is not the expected shape"),
        status: None,
    }
}
