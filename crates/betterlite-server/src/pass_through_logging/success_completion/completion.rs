use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::passthrough_logging_state::cost_per_request::set_cost_per_request;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_logging_state::logger::PassThroughEndpointLogging;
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
use thiserror::Error;

use crate::pass_through_logging::provider_dispatch::dispatcher::{
    NormalizedPassthroughPayload, ProviderLogDispatcher,
};
use crate::pass_through_logging::provider_dispatch::error::ProviderLogError;
use crate::pass_through_logging::provider_dispatch::input::{
    PassThroughResponseBody, ProviderLogInput, UpstreamResponseView,
};
use crate::pass_through_logging::provider_dispatch::shaping::body::{
    object_body, optional_object_body,
};

use super::early_exit::{
    AssemblyAiCall, EarlyExitHandlers, STANDARD_PAYLOAD_KEY, TinyfishRunStart,
    TranscribeScheduleCall,
};
use super::exchange::decode_response_text;
use super::input::CompletionInput;
use super::path::{CompletionPath, CompletionRoute, select_completion_path};
use super::state::{
    PassThroughRequestState, RESPONSE_COST_KEY, number_json, record_on_logging_object,
};

#[derive(Debug, Error)]
pub enum SuccessCompletionError {
    #[error("the pass-through response body could not be read")]
    Body(#[from] serde_json::Error),
    #[error(transparent)]
    Normalize(#[from] ProviderLogError),
    #[error("the upstream response status {status} is not an HTTP status code")]
    Status { status: u16 },
}

// B3606's normalize step behind a trait, so a caller can pin what the completion hands it.
#[async_trait]
pub trait PassthroughNormalizer: Send + Sync {
    async fn normalize(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<NormalizedPassthroughPayload, ProviderLogError>;
}

#[async_trait]
impl PassthroughNormalizer for ProviderLogDispatcher {
    async fn normalize(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<NormalizedPassthroughPayload, ProviderLogError> {
        ProviderLogDispatcher::normalize_llm_passthrough_logging_payload(self, input).await
    }
}

pub struct PassThroughSuccessCompletion {
    // B3605's logger and its injected dispatch reach the same handlers as the logging object's seam.
    pub logger: Arc<PassThroughEndpointLogging>,
    pub dispatcher: Arc<dyn PassthroughNormalizer>,
    pub early_exit: EarlyExitHandlers,
}

impl PassThroughSuccessCompletion {
    #[must_use]
    pub fn new(
        logger: Arc<PassThroughEndpointLogging>,
        dispatcher: Arc<dyn PassthroughNormalizer>,
        early_exit: EarlyExitHandlers,
    ) -> Self {
        Self {
            logger,
            dispatcher,
            early_exit,
        }
    }

    // pass_through_async_success_handler, in LiteLLM's order.
    pub async fn complete(
        &self,
        mut input: CompletionInput<'_>,
    ) -> Result<(), SuccessCompletionError> {
        record_on_logging_object(&*input.state, input.logging_obj.as_ref());
        if self.run_early_exit(&input)? {
            return Ok(());
        }
        self.normalize_and_dispatch(&mut input).await
    }

    // The TinyFish block is a plain if, so a run that is not async falls into the elif chain.
    fn run_early_exit(&self, input: &CompletionInput<'_>) -> Result<bool, SuccessCompletionError> {
        let route = CompletionRoute {
            url_route: input.url_route,
            custom_llm_provider: input.custom_llm_provider,
            request_method: &input.upstream.request_method,
            request_headers: &input.upstream.request_headers,
        };
        match select_completion_path(&route) {
            CompletionPath::TinyfishSkip
            | CompletionPath::AssemblyAiSkip
            | CompletionPath::LangfuseSkip => Ok(true),
            CompletionPath::TinyfishAsyncRun => {
                self.start_tinyfish(input)?;
                Ok(true)
            }
            CompletionPath::AssemblyAiLog => {
                self.log_assembly_ai(input)?;
                Ok(true)
            }
            CompletionPath::TranscribeSchedule => {
                self.schedule_transcribe(input);
                Ok(true)
            }
            CompletionPath::Normalize => Ok(false),
        }
    }

    fn start_tinyfish(&self, input: &CompletionInput<'_>) -> Result<(), SuccessCompletionError> {
        let body = optional_object_body(input.response_body.as_ref())?.map(Json::Object);
        self.early_exit
            .tinyfish
            .start_async_run_billing(TinyfishRunStart {
                response_body: body.as_ref(),
                logging_obj: Arc::clone(&input.logging_obj),
                result: input.result,
                start_time: input.start_time,
                cache_hit: input.cache_hit,
                kwargs: &input.kwargs,
            });
        Ok(())
    }

    fn log_assembly_ai(&self, input: &CompletionInput<'_>) -> Result<(), SuccessCompletionError> {
        self.early_exit.assemblyai.log(AssemblyAiCall {
            exchange: input.upstream,
            response_body: Json::Object(object_body(input.response_body.as_ref())?),
            logging_obj: Arc::clone(&input.logging_obj),
            url_route: input.url_route,
            result: input.result,
            start_time: input.start_time,
            end_time: input.end_time,
            cache_hit: input.cache_hit,
            kwargs: &input.kwargs,
        });
        Ok(())
    }

    fn schedule_transcribe(&self, input: &CompletionInput<'_>) {
        self.early_exit.transcribe.schedule(TranscribeScheduleCall {
            exchange: input.upstream,
            response_body: object_map(input.response_body.as_ref()),
            logging_obj: Arc::clone(&input.logging_obj),
            url_route: input.url_route,
            result: input.result,
            start_time: input.start_time,
            end_time: input.end_time,
            cache_hit: input.cache_hit,
            request_body: &input.request_body,
            log: Arc::clone(&input.logging_obj.dispatch),
            kwargs: &input.kwargs,
            payload: &input.state.payload,
        });
    }

    async fn normalize_and_dispatch(
        &self,
        input: &mut CompletionInput<'_>,
    ) -> Result<(), SuccessCompletionError> {
        let status = StatusCode::from_u16(input.upstream.status_code).map_err(|_error| {
            SuccessCompletionError::Status {
                status: input.upstream.status_code,
            }
        })?;
        let body = decode_response_text(&input.upstream.response_headers, &input.upstream.body);
        let normalized = self
            .dispatcher
            .normalize(provider_input(&mut *input, status, body.clone()))
            .await?;
        let (response, mut log_kwargs) = dispatch_parts(normalized, &body);
        apply_request_cost(&mut *input.state, &mut log_kwargs);
        record_on_logging_object(&*input.state, input.logging_obj.as_ref());
        log_kwargs.entries.insert(
            STANDARD_PAYLOAD_KEY.to_owned(),
            input.state.payload.to_json(),
        );
        dispatch_response(
            input.logging_obj.as_ref(),
            DispatchCall {
                response,
                start_time: input.start_time,
                end_time: input.end_time,
                cache_hit: input.cache_hit,
                kwargs: &log_kwargs,
            },
        )
        .await;
        Ok(())
    }
}

// B3606's ProviderLogInput, filled from the same call the early exits saw.
fn provider_input<'call>(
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
fn dispatch_parts(
    normalized: NormalizedPassthroughPayload,
    body: &UpstreamBodyText,
) -> (PassThroughResponse, PassThroughLoggingKwargs) {
    // ast-grep-ignore: no-long-names - LiteLLM's return_dict key
    let NormalizedPassthroughPayload {
        standard_logging_response_object,
        kwargs,
    } = normalized;
    let response = standard_logging_response_object.unwrap_or_else(|| {
        PassThroughResponse::Standard(PassThroughResponseObject {
            response: Json::Text(safe_response_text(body)),
        })
    });
    (response, kwargs)
}

fn object_map(response_body: Option<&PassThroughResponseBody>) -> Option<&JsonMap> {
    match response_body {
        Some(PassThroughResponseBody::Object(map)) => Some(map),
        Some(PassThroughResponseBody::List(_)) | None => None,
    }
}

// _set_cost_per_request runs on the handler's kwargs after normalize, and only writes a cost it set.
fn apply_request_cost(state: &mut PassThroughRequestState, kwargs: &mut PassThroughLoggingKwargs) {
    let mut response_cost = kwargs_response_cost(kwargs);
    set_cost_per_request(
        &mut state.call,
        &mut response_cost,
        state.payload.cost_per_request,
    );
    if let Some(cost) = response_cost {
        kwargs
            .entries
            .insert(RESPONSE_COST_KEY.to_owned(), number_json(cost));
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

struct DispatchCall<'call> {
    response: PassThroughResponse,
    start_time: DateTime<FixedOffset>,
    end_time: DateTime<FixedOffset>,
    cache_hit: bool,
    kwargs: &'call PassThroughLoggingKwargs,
}

// The logging object owns the state the success dispatch runs against; it is taken for the call and put back.
async fn dispatch_response(logging_obj: &StreamLoggingObject, call: DispatchCall<'_>) {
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
