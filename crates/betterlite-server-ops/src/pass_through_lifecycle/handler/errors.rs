use std::{collections::BTreeMap, error::Error, sync::Arc};

use betterlite_core::api::request_destination::RequestData;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};

use super::super::request_prep::errors::{PassThroughError, PrepareFailure};
use super::super::request_prep::types::{FailureCause, FailureContext, PreparedRequest};
use betterlite_server_guardrails::guardrails::callback_caps::errors::{
    HttpException, ProxyHookError,
};

const MAXIMUM_TRACEBACK_LINES_TO_LOG: usize = 100;

// the error the except blocks see, boxed to keep the Err variant under result_large_err's cap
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
            cause: Box::new(cause_of(&error)),
            traceback: traceback_of(&error),
            context,
            guardrail_data: None,
            custom_llm_provider: provider,
        }
    }

    pub(super) fn from_error(prepared: &PreparedRequest, error: &(dyn Error + 'static)) -> Self {
        Self {
            cause: Box::new(cause_of(error)),
            traceback: traceback_of(error),
            context: Box::new(context_of(prepared)),
            guardrail_data: None,
            custom_llm_provider: prepared.custom_llm_provider.clone(),
        }
    }
}

// the hook's typed exception through HookRaised; a message-only Hook keeps its deepest message
fn cause_of(error: &(dyn Error + 'static)) -> FailureCause {
    let failure = error.downcast_ref::<PassThroughError>();
    let Some(PassThroughError::HookRaised { source }) = failure else {
        return FailureCause::Other(chain(error).pop().unwrap_or_default());
    };
    failure_cause(source)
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

pub(super) fn chain(error: &(dyn Error + 'static)) -> Vec<String> {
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

// CustomGuardrail._is_guardrail_intervention: a modified response or a blocking HTTP status
pub(super) const fn is_guardrail_intervention(cause: &FailureCause) -> bool {
    match cause {
        FailureCause::ModifyResponse(_) => true,
        FailureCause::Http(error) => matches!(error.status, 400 | 403 | 422),
        FailureCause::Proxy(_) | FailureCause::Other(_) => false,
    }
}

// openai_error_type, openai_error_param and error_status_code over the status the failure carries
pub(super) fn mapped_proxy_exception(
    message: &str,
    status: u16,
    headers: BTreeMap<String, String>,
) -> Box<ProxyException> {
    Box::new(ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: openai_error_type_for(status).to_owned(),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers,
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    }))
}

// the failure hook port takes the merged exception; the pass-through hooks take the typed cause
pub(super) fn failure_cause(hook_error: &ProxyHookError) -> FailureCause {
    match hook_error {
        ProxyHookError::Http { status, detail } => FailureCause::Http(HttpException {
            status: *status,
            detail: detail.clone(),
        }),
        ProxyHookError::Proxy(exception) => FailureCause::Proxy((**exception).clone()),
        ProxyHookError::ModifyResponse(modified) => {
            FailureCause::ModifyResponse((**modified).clone())
        }
        ProxyHookError::GuardrailRaised { status, .. } => FailureCause::Http(HttpException {
            status: *status,
            detail: hook_error.to_string(),
        }),
        ProxyHookError::RejectedRequest { message, .. }
        | ProxyHookError::Provider { message, .. }
        | ProxyHookError::Other(message) => FailureCause::Other(message.clone()),
        ProxyHookError::SensitiveDataRoute(source) => FailureCause::Other(source.to_string()),
    }
}
