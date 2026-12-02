use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_error::rate_limit::ProxyRateLimitError;
use betterlite_guardrails::guardrail_base::failure::ModifyResponseFailure;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::anthropic_messages_routes::hooks::HookError;
use crate::messages_call::steps::CallStepError;
use crate::messages_call::{CallFailure, Context, MessagesCallError};
use crate::pre_call::failure::{PreCallError, PreCallFailure};

pub(crate) mod answer;
pub(crate) mod blocked;
pub(crate) mod convert;
pub(crate) mod diagnostics;

const CALL_ID_HEADER: &str = "x-litellm-call-id";

// The failure as the route holds it: the typed exception plus the request data the processor had
pub(crate) struct MessagesFailure {
    pub(crate) kind: FailureKind,
    pub(crate) data: JsonMap,
}

pub(crate) enum FailureKind {
    Proxy(Box<ProxyException>),
    Http { status: u16, detail: JsonValue },
    Context(Context),
    Blocked(Box<ModifyResponseFailure>),
    Ordinary(Box<OrdinaryFailure>),
}

// Anything that is not a ProxyException or an HTTPException, with the fields LiteLLM's helpers read
pub(crate) struct OrdinaryFailure {
    pub(crate) status: u16,
    pub(crate) message: String,
    pub(crate) error_type: Option<String>,
    pub(crate) param: Option<String>,
    pub(crate) timeout: Option<f64>,
}

impl MessagesFailure {
    pub(crate) fn from_pre_call(error: PreCallError) -> Self {
        let kind = match error.failure {
            PreCallFailure::Proxy(failure) => FailureKind::Proxy(failure),
            PreCallFailure::RateLimited(failure) => {
                FailureKind::Proxy(Box::new(rate_limited_exception(&failure)))
            }
            PreCallFailure::Http { status, detail } => FailureKind::Http { status, detail },
        };
        Self {
            kind,
            data: error.data,
        }
    }

    pub(crate) fn from_call(error: MessagesCallError, data: JsonMap) -> Self {
        let status = error.status();
        let detail = error.http_detail();
        let message = error.to_string();
        let kind = match error {
            MessagesCallError::Steps(step @ CallStepError::MissingParam { .. }) => {
                FailureKind::Proxy(Box::new(missing_param_exception(&step)))
            }
            MessagesCallError::Steps(CallStepError::MockParamsDisabled { .. })
            | MessagesCallError::NotFound(_) => FailureKind::Http {
                status,
                detail: detail.unwrap_or_default(),
            },
            MessagesCallError::Call(failure) => FailureKind::Ordinary(Box::new(ordinary(&failure))),
            MessagesCallError::Context(context) => FailureKind::Context(context),
            MessagesCallError::Blocked
            | MessagesCallError::MissingModel
            | MessagesCallError::UserConfig => FailureKind::Ordinary(Box::new(OrdinaryFailure {
                status,
                message,
                error_type: None,
                param: None,
                timeout: None,
            })),
        };
        Self { kind, data }
    }
}

impl From<HookError> for FailureKind {
    fn from(error: HookError) -> Self {
        match error {
            HookError::ModifyResponse(failure) => Self::Blocked(failure),
            HookError::Http { status, detail } => Self::Http { status, detail },
            HookError::Other { message } => Self::Ordinary(Box::new(OrdinaryFailure {
                status: 500,
                message,
                error_type: None,
                param: None,
                timeout: None,
            })),
        }
    }
}

fn rate_limited_exception(failure: &ProxyRateLimitError) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: failure.message.clone(),
        error_type: "rate_limit_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(429),
        headers: failure
            .headers
            .as_ref()
            .map_or_else(BTreeMap::new, |headers| {
                headers
                    .iter()
                    .filter_map(|(name, value)| {
                        value
                            .to_str()
                            .ok()
                            .map(|text| (name.as_str().to_owned(), text.to_owned()))
                    })
                    .collect()
            }),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

fn missing_param_exception(step: &CallStepError) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: step.to_string(),
        error_type: step.error_type().unwrap_or_default().to_owned(),
        param: step.param().map(str::to_owned),
        code: ExceptionCode::Status(400),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

fn ordinary(failure: &CallFailure) -> OrdinaryFailure {
    OrdinaryFailure {
        status: failure.status.unwrap_or(500),
        message: failure.message.clone(),
        error_type: failure.error_type.clone(),
        param: failure.param.clone(),
        timeout: failure.timeout,
    }
}
