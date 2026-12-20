use std::collections::BTreeMap;
use std::time::TryFromFloatSecsError;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::eval_create_list::error::{
    EvalsCreateListError, EvalsCreateListFailureError,
};
use betterlite_core::api::eval_get_update::error::{
    EvalsGetUpdateError, EvalsGetUpdateFailureError,
};
use betterlite_core::api::eval_http::error::EvalHttpError;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_error::envelope::allowed_response_headers;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_openai::evals::error::EvalsError;
use betterlite_redact::secret::Redactor;

use crate::api::eval_call_route::EvalRouteError;
use crate::api::vector_store_routes::projection::wire_text;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::PreCallFailure;
use crate::sse_error_frames::exception_detail_parts;

#[derive(Debug, thiserror::Error)]
pub(super) enum CallError {
    #[error(transparent)]
    Admission(#[from] PreCallFailure),
    #[error(transparent)]
    Routing(#[from] EvalRouteError),
    #[error(transparent)]
    Hook(#[from] ProxyHookError),
    #[error("the {name} field is missing or has the wrong type")]
    Field {
        name: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("timeout must be a non-negative duration")]
    Timeout(#[from] TryFromFloatSecsError),
    #[error(transparent)]
    Collection(#[from] Box<EvalsCreateListFailureError>),
    #[error(transparent)]
    Retrieval(#[from] Box<EvalsGetUpdateFailureError>),
    #[error("could not convert the eval payload")]
    Payload(#[from] serde_json::Error),
    #[error(transparent)]
    Headers(#[from] ResponseRewriteError),
}

impl CallError {
    pub(super) fn for_hook(&self, redactor: &Redactor) -> ProxyHookError {
        match self {
            Self::Hook(original) => original.clone(),
            Self::Admission(PreCallFailure::Proxy(original)) => {
                ProxyHookError::Proxy(original.clone())
            }
            Self::Admission(PreCallFailure::Http { status, detail }) => ProxyHookError::Http {
                status: *status,
                detail: exception_detail_parts(detail).0,
            },
            Self::Admission(PreCallFailure::RateLimited(limited)) => ProxyHookError::Http {
                status: 429,
                detail: limited.message.clone(),
            },
            Self::Collection(_)
            | Self::Retrieval(_)
            | Self::Routing(_)
            | Self::Field { .. }
            | Self::Timeout(_)
            | Self::Payload(_)
            | Self::Headers(_) => {
                ProxyHookError::Other(redactor.redact_internal_details(&self.to_string()))
            }
        }
    }

    pub(super) fn exception(self, redactor: &Redactor) -> ProxyException {
        match self {
            Self::Admission(failure) => admission(failure),
            Self::Routing(error) => {
                let detail = error
                    .http_detail()
                    .unwrap_or_else(|| JsonValue::String(error.to_string()));
                http(error.status(), &detail)
            }
            Self::Hook(error) => hook(error),
            Self::Collection(error) => {
                let cause = if let EvalsCreateListError::Handler(source) = &error.error {
                    Some(source)
                } else {
                    None
                };
                provider(&error.class, cause, redactor)
            }
            Self::Retrieval(error) => {
                let cause = if let EvalsGetUpdateError::Handler(source) = &error.error {
                    Some(source)
                } else {
                    None
                };
                provider(&error.class, cause, redactor)
            }
            Self::Field { name, .. } => field(name),
            Self::Timeout(_) => field("timeout"),
            Self::Payload(_) | Self::Headers(_) => {
                http(500, &JsonValue::from("Eval processing failed"))
            }
        }
    }
}

fn hook(error: ProxyHookError) -> ProxyException {
    match error {
        ProxyHookError::Proxy(exception) => *exception,
        ProxyHookError::Http { status, detail }
        | ProxyHookError::GuardrailRaised {
            status,
            message: detail,
            ..
        } => http(status, &JsonValue::String(detail)),
        ProxyHookError::ModifyResponse(_)
        | ProxyHookError::SensitiveDataRoute(_)
        | ProxyHookError::RejectedRequest { .. }
        | ProxyHookError::Other(_) => http(500, &JsonValue::from("Eval hook failed")),
    }
}

fn admission(failure: PreCallFailure) -> ProxyException {
    match failure {
        PreCallFailure::Proxy(error) => *error,
        PreCallFailure::Http { status, detail } => http(status, &detail),
        PreCallFailure::RateLimited(limited) => {
            let mut exception = http(429, &limited.detail);
            if let Some(headers) = limited.headers {
                exception.headers = headers
                    .iter()
                    .filter_map(|(name, value)| {
                        Some((name.to_string(), value.to_str().ok()?.to_owned()))
                    })
                    .collect();
            }
            exception
        }
    }
}

fn provider(
    class: &ErrorClass,
    cause: Option<&EvalHttpError>,
    redactor: &Redactor,
) -> ProxyException {
    let metadata = class.metadata();
    let mut headers = metadata.allowed_response_headers;
    if let Some(EvalHttpError::Api(EvalsError::Provider { provider })) = cause
        && let Some(entries) = &provider.headers
    {
        let response = entries.iter().cloned().collect();
        headers = allowed_response_headers(&headers, &response);
        if let Some(retry) = response.get("retry-after") {
            headers.insert("retry-after".to_owned(), retry.clone());
        }
    }
    let status = metadata.status_code;
    ProxyException::new(ProxyExceptionInit {
        message: redactor.redact_internal_details(&class_message(class)),
        error_type: wire_text(&metadata.error_type)
            .unwrap_or_else(|| openai_error_type_for(status).to_owned()),
        param: wire_text(&metadata.param),
        code: ExceptionCode::Status(i64::from(status)),
        headers,
        openai_code: metadata.openai_code,
        provider_specific_fields: BTreeMap::new(),
    })
}

pub(super) fn http(status: u16, detail: &JsonValue) -> ProxyException {
    let (message, fields) = exception_detail_parts(detail);
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: openai_error_type_for(status).to_owned(),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: fields.unwrap_or_default(),
    })
}

fn field(name: &str) -> ProxyException {
    let message = format!("the {name} field is missing or has the wrong type");
    let mut error = http(400, &JsonValue::String(message));
    error.param = Some(name.to_owned());
    error
}
