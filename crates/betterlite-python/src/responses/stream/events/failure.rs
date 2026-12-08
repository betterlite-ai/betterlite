use betterlite_core::api::decisions_send::error::visible_message;
use betterlite_core::api::responses_stream_primitives::error_fields::StreamErrorObject;
use betterlite_core::api::responses_stream_primitives::failure::{
    map_stream_error_to_exception, mid_stream_fallback_eligible,
};
use betterlite_error::error::details::{MidStreamFallbackDetails, MidStreamStatus};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use super::StreamState;
use crate::responses::convert::ErrorPayload;

// the error and response.failed events become the exception LiteLLM maps them to
#[cfg_attr(test, mutants::skip)]
pub(super) fn event_failure(state: &StreamState, value: &Json, kind: &str) -> ErrorPayload {
    let fields = match value {
        Json::Object(fields) => Some(fields),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    };
    let error = match kind {
        "error" => fields.and_then(|map| object(map.get("error"))),
        "response.failed" => fields
            .and_then(|map| object(map.get("response")))
            .and_then(|response| object(response.get("error"))),
        _ => None,
    };
    let mapping = error.cloned().unwrap_or_default();
    let class = map_stream_error_to_exception(
        StreamErrorObject::Mapping(&mapping),
        &state.setup.model,
        &state.setup.custom_llm_provider,
        &state.redactor,
    );
    payload(state, &class)
}

// a stream that ends without a terminal event raises, or falls back before any output started
#[cfg_attr(test, mutants::skip)]
pub(super) fn ended_early(state: &StreamState) -> Result<Option<String>, ErrorPayload> {
    if state.terminal {
        return Ok(None);
    }
    let provider = if state.setup.custom_llm_provider.is_empty() {
        "provider"
    } else {
        &state.setup.custom_llm_provider
    };
    let message = format!(
        "{provider} closed the responses stream before any terminal event (response.completed, response.incomplete or response.failed)"
    );
    let class = ErrorClass::ApiConnection(Box::new(context(state, message)));
    if state.progress.output_started {
        return Err(ErrorPayload::from_class(&class, &state.setup));
    }
    let fallback = fallback(state, &class, 500, String::new());
    Err(ErrorPayload::from_class(&fallback, &state.setup))
}

#[cfg_attr(test, mutants::skip)]
pub(super) fn transport_failure(state: &StreamState, message: &str) -> ErrorPayload {
    let class = ErrorClass::ApiConnection(Box::new(context(state, message.to_owned())));
    if state.progress.output_started {
        return ErrorPayload::from_class(&class, &state.setup);
    }
    let fallback = fallback(state, &class, 503, String::new());
    ErrorPayload::from_class(&fallback, &state.setup)
}

// LiteLLM wraps an error event in MidStreamFallbackError when the class is fallback eligible
#[cfg_attr(test, mutants::skip)]
fn payload(state: &StreamState, class: &ErrorClass) -> ErrorPayload {
    if !mid_stream_fallback_eligible(class, Some(class.metadata().status_code)) {
        return ErrorPayload::from_class(class, &state.setup);
    }
    let fallback = fallback(
        state,
        class,
        class.metadata().status_code,
        state.generated.clone(),
    );
    ErrorPayload::from_class(&fallback, &state.setup)
}

// MidStreamFallbackError: str(original), the original's status, and the content yielded so far
#[cfg_attr(test, mutants::skip)]
fn fallback(
    state: &StreamState,
    original: &ErrorClass,
    status: u16,
    generated: String,
) -> ErrorClass {
    ErrorClass::MidStreamFallback(Box::new(MidStreamFallbackDetails {
        context: context(state, visible_message(original)),
        original_status: MidStreamStatus(status),
        generated_content: generated,
        is_pre_first_chunk: !state.progress.yielded_first,
    }))
}

#[cfg_attr(test, mutants::skip)]
fn context(state: &StreamState, message: String) -> ErrorContext {
    ErrorContext {
        message,
        model: Some(state.setup.model.clone()),
        provider: Some(state.setup.custom_llm_provider.clone()),
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}

#[cfg_attr(test, mutants::skip)]
const fn object(value: Option<&Json>) -> Option<&IndexMap<String, Json>> {
    match value {
        Some(Json::Object(fields)) => Some(fields),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}
