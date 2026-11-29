use std::sync::PoisonError;

use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::passthrough_logging_state::cost_per_request::set_cost_per_request;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::response::{
    PassThroughResponse, PassThroughResponseObject, UpstreamBodyText, safe_response_text,
};
use betterlite_logging::passthrough_stream_logging::object::{
    StreamLoggingObject, StreamSuccessCall,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset};
use http::StatusCode;
use serde_json::Number;

use crate::pass_through_logging::provider_dispatch::dispatcher::NormalizedPassthroughPayload;
use crate::pass_through_logging::provider_dispatch::input::{
    PassThroughResponseBody, ProviderLogInput, UpstreamResponseView,
};

use super::super::early_exit::STANDARD_PAYLOAD_KEY;
use super::super::input::CompletionInput;
use super::super::state::{PassThroughRequestState, RESPONSE_COST_KEY};

// B3606's ProviderLogInput, filled from the same call the early exits saw.
pub(super) fn provider_input<'call>(
    input: &'call mut CompletionInput<'_>,
    status: StatusCode,
    body: UpstreamBodyText,
) -> ProviderLogInput<'call> {
    ProviderLogInput {
        logging_obj: input.logging_obj.as_ref(),
        response: UpstreamResponseView {
            status_code: status,
            response_headers: &input.upstream.response_headers,
            body,
        },
        request_method: input.upstream.request_method.as_str(),
        request_url: &input.upstream.request_url,
        request_headers: &input.upstream.request_headers,
        call_log: &mut *input.call_log,
        response_body: input.response_body.clone(),
        request_body: &input.request_body,
        url_route: input.url_route,
        result: input.result,
        start_time: input.start_time,
        end_time: input.end_time,
        cache_hit: input.cache_hit,
        custom_llm_provider: input.custom_llm_provider,
        kwargs: std::mem::take(&mut input.kwargs),
    }
}

// Step 4 and the handler's kwargs, in the shape step 5 and step 6 read.
pub(super) fn dispatch_parts(
    normalized: NormalizedPassthroughPayload,
    body: &UpstreamBodyText,
) -> (PassThroughResponse, PassThroughLoggingKwargs) {
    let NormalizedPassthroughPayload {
        // ast-grep-ignore: no-long-names - LiteLLM's return_dict key
        standard_logging_response_object: response_object,
        kwargs,
    } = normalized;
    let response = response_object.unwrap_or_else(|| {
        PassThroughResponse::Standard(PassThroughResponseObject {
            response: Json::Text(safe_response_text(body)),
        })
    });
    (response, kwargs)
}

pub(super) fn object_map(response_body: Option<&PassThroughResponseBody>) -> Option<&JsonMap> {
    match response_body {
        Some(PassThroughResponseBody::Object(map)) => Some(map),
        Some(PassThroughResponseBody::List(_)) | None => None,
    }
}

// _set_cost_per_request runs on the handler's kwargs after normalize, and only writes a cost it set.
pub(super) fn apply_request_cost(
    state: &mut PassThroughRequestState,
    kwargs: &mut PassThroughLoggingKwargs,
) {
    let mut response_cost = kwargs_response_cost(kwargs);
    set_cost_per_request(
        &mut state.call,
        &mut response_cost,
        state.payload.cost_per_request,
    );
    if let Some(cost) = response_cost {
        kwargs.entries.insert(
            RESPONSE_COST_KEY.to_owned(),
            Number::from_f64(cost).map_or(Json::Null, Json::Number),
        );
    }
}

fn kwargs_response_cost(kwargs: &PassThroughLoggingKwargs) -> Option<f64> {
    match kwargs.entries.get(RESPONSE_COST_KEY) {
        Some(Json::Number(number)) => number.as_f64(),
        Some(Json::Null)
        | Some(Json::Bool(_))
        | Some(Json::Text(_))
        | Some(Json::List(_))
        | Some(Json::Object(_))
        | None => None,
    }
}

pub(super) struct DispatchCall<'call> {
    pub(super) response: PassThroughResponse,
    pub(super) start_time: DateTime<FixedOffset>,
    pub(super) end_time: DateTime<FixedOffset>,
    pub(super) cache_hit: bool,
    pub(super) kwargs: &'call PassThroughLoggingKwargs,
}

// The logging object owns the state the success dispatch runs against; it is taken for the call and put back.
pub(super) async fn dispatch_response(logging_obj: &StreamLoggingObject, call: DispatchCall<'_>) {
    let taken = logging_obj
        .slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let Some(mut state) = taken else {
        tracing::error!("the pass-through logging state was taken before the success dispatch");
        return;
    };
    logging_obj
        .dispatch
        .dispatch_success(StreamSuccessCall {
            state: &mut state.logging,
            correlation: &mut state.correlation,
            result: SuccessResult::from(call.response),
            start_time: call.start_time,
            end_time: call.end_time,
            cache_hit: call.cache_hit,
            kwargs: call.kwargs,
        })
        .await;
    *logging_obj
        .slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(state);
}
