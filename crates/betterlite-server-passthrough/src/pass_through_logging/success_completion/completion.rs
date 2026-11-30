use std::sync::Arc;

use async_trait::async_trait;
use betterlite_logging::passthrough_logging_state::logger::PassThroughEndpointLogging;
use betterlite_models::decisions::Json;
use http::StatusCode;
use thiserror::Error;

use crate::pass_through_logging::provider_dispatch::dispatcher::{
    NormalizedPassthroughPayload, ProviderLogDispatcher,
};
use crate::pass_through_logging::provider_dispatch::error::ProviderLogError;
use crate::pass_through_logging::provider_dispatch::input::ProviderLogInput;
use crate::pass_through_logging::provider_dispatch::shaping::body::{
    object_body, optional_object_body,
};

use self::dispatch::{
    DispatchCall, apply_request_cost, dispatch_parts, dispatch_response, object_map, provider_input,
};
use super::early_exit::{
    AssemblyAiCall, EarlyExitHandlers, STANDARD_PAYLOAD_KEY, TinyfishRunStart,
    TranscribeScheduleCall,
};
use super::exchange::decode_response_text;
use super::input::CompletionInput;
use super::path::{CompletionPath, CompletionRoute, select_completion_path};
use super::state::record_on_logging_object;

mod dispatch;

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
        self.normalize_llm_passthrough_logging_payload(input).await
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
                Ok(true)
            }
            CompletionPath::AssemblyAiLog => {
                self.early_exit
                    .assemblyai
                    .log(AssemblyAiCall::try_from(input)?);
                Ok(true)
            }
            CompletionPath::TranscribeSchedule => {
                self.schedule_transcribe(input);
                Ok(true)
            }
            CompletionPath::Normalize => Ok(false),
        }
    }

    fn schedule_transcribe(&self, input: &CompletionInput<'_>) {
        let mut kwargs = input.kwargs.clone();
        kwargs.entries.insert(
            STANDARD_PAYLOAD_KEY.to_owned(),
            input.state.payload.to_json(),
        );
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
            kwargs: &kwargs,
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

impl<'input> TryFrom<&'input CompletionInput<'input>> for AssemblyAiCall<'input> {
    type Error = SuccessCompletionError;

    fn try_from(input: &'input CompletionInput<'input>) -> Result<Self, Self::Error> {
        Ok(Self {
            exchange: input.upstream,
            response_body: Json::Object(object_body(input.response_body.as_ref())?),
            logging_obj: Arc::clone(&input.logging_obj),
            url_route: input.url_route,
            result: input.result,
            start_time: input.start_time,
            end_time: input.end_time,
            cache_hit: input.cache_hit,
            kwargs: &input.kwargs,
        })
    }
}
