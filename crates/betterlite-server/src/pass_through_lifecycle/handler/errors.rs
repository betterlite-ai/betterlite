use std::collections::BTreeMap;
use std::error::Error;
use std::sync::Arc;

use betterlite_core::api::request_destination::RequestData;

use super::super::request_prep::errors::PrepareFailure;
use super::super::request_prep::types::{FailureCause, FailureContext, PreparedRequest};
use crate::guardrails::callback_caps::errors::{HttpException, ProxyException, ProxyHookError};

// ast-grep-ignore: no-long-names
const MAXIMUM_TRACEBACK_LINES_TO_LOG: usize = 100;

// the error the except blocks see, with whatever the try block had built when it was raised.
// The cause, the context and the guardrail data are boxed, since a Result with this error is
// returned from most of the handler and result_large_err caps the Err variant at 128 bytes.
pub(super) struct HandlerFailure {
    pub(super) cause: Box<FailureCause>,
    pub(super) context: Box<FailureContext>,
    pub(super) guardrail_data: Option<Box<RequestData>>,
    pub(super) traceback: String,
    pub(super) custom_llm_provider: Option<String>,
}

impl HandlerFailure {
    pub(super) fn from_prepare(failure: PrepareFailure, provider: Option<String>) -> Self {
        let PrepareFailure { error, context } = failure;
        Self {
            cause: Box::new(FailureCause::Other(root_message(&error))),
            traceback: traceback_of(&error),
            context,
            guardrail_data: None,
            custom_llm_provider: provider,
        }
    }

    pub(super) fn from_error(prepared: &PreparedRequest, error: &(dyn Error + 'static)) -> Self {
        Self {
            cause: Box::new(FailureCause::Other(root_message(error))),
            traceback: traceback_of(error),
            context: Box::new(context_of(prepared)),
            guardrail_data: None,
            custom_llm_provider: prepared.custom_llm_provider.clone(),
        }
    }
}

fn context_of(prepared: &PreparedRequest) -> FailureContext {
    FailureContext {
        call_id: prepared.call_id.clone(),
        url: Some(prepared.url.clone()),
        body: Some(prepared.body.clone()),
        kwargs: Some(prepared.kwargs.clone()),
        logging_obj: Some(Arc::clone(&prepared.logging_obj)),
    }
}

fn chain(error: &(dyn Error + 'static)) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = Some(error);
    while let Some(item) = current {
        parts.push(item.to_string());
        current = item.source();
    }
    parts
}

// traceback.format_exc(limit=MAXIMUM_TRACEBACK_LINES_TO_LOG) over the error and its sources
fn traceback_of(error: &(dyn Error + 'static)) -> String {
    let text = chain(error).join("\n");
    text.lines()
        .take(MAXIMUM_TRACEBACK_LINES_TO_LOG)
        .collect::<Vec<_>>()
        .join("\n")
}

// str(e): the deepest cause's message, which is the hook's own message for a hook failure
pub(super) fn root_message(error: &(dyn Error + 'static)) -> String {
    chain(error).pop().unwrap_or_default()
}

pub(super) fn cause_message(cause: &FailureCause) -> String {
    match cause {
        FailureCause::ModifyResponse(error) => error.message.clone(),
        FailureCause::Http(error) => error.detail.clone(),
        FailureCause::Proxy(error) => error.message.clone(),
        FailureCause::Other(message) => message.clone(),
    }
}

// CustomGuardrail._is_guardrail_intervention: a modified response or a blocking HTTP status
pub(super) const fn is_guardrail_intervention(cause: &FailureCause) -> bool {
    match cause {
        FailureCause::ModifyResponse(_) => true,
        FailureCause::Http(error) => matches!(error.status, 400 | 403 | 422),
        FailureCause::Proxy(_) | FailureCause::Other(_) => false,
    }
}

// openai_error_type's fallback: the type a status code stands for when the error carries none
pub(super) const fn openai_error_type_for(status: u16) -> &'static str {
    match status {
        401 => "authentication_error",
        403 => "permission_error",
        429 => "rate_limit_error",
        below_500 if below_500 < 500 => "invalid_request_error",
        _ => "internal_server_error",
    }
}

// openai_error_type, openai_error_param and error_status_code over the status the failure carries
pub(super) fn mapped_proxy_exception(
    message: &str,
    status: u16,
    headers: BTreeMap<String, String>,
) -> ProxyException {
    ProxyException {
        message: message.to_owned(),
        error_type: openai_error_type_for(status).to_owned(),
        param: None,
        code: status.to_string(),
        headers,
    }
}

// the failure hook port takes the merged exception; the pass-through hooks take the typed cause
pub(super) fn failure_cause(error: &ProxyHookError) -> FailureCause {
    match error {
        ProxyHookError::Http { status, detail } => FailureCause::Http(HttpException {
            status: *status,
            detail: detail.clone(),
        }),
        ProxyHookError::Proxy(exception) => FailureCause::Proxy((**exception).clone()),
        ProxyHookError::ModifyResponse(modified) => {
            FailureCause::ModifyResponse((**modified).clone())
        }
        ProxyHookError::GuardrailRaised { message, .. } => FailureCause::Other(message.clone()),
        ProxyHookError::SensitiveDataRoute(error) => FailureCause::Other(error.to_string()),
        ProxyHookError::RejectedRequest { message, .. } => FailureCause::Other(message.clone()),
        ProxyHookError::Other(message) => FailureCause::Other(message.clone()),
    }
}
