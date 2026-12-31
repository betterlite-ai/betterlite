use std::mem;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_a2a::streaming_iterator::{StreamSuccessCall, StreamSuccessDispatch};
use betterlite_core::agents::provider::a2a::LiteLLMSendMessageResponse;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::events::update_completion_start_time;
use betterlite_logging::logging_state::parked_stream::ParkedAssembled;
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_models::decisions::Json;
use betterlite_redis::request_batch::lock;
use indexmap::IndexMap;
use opentelemetry::Context;

use super::runtime::A2aRuntime;
use super::setup::Setup;
use crate::app::inference::success_logging::FullReply;
use crate::app::inference::success_logging::dispatch::{SuccessEntry, spawn_success_dispatch};

impl A2aRuntime {
    // The send route always defers until its post-call hook returns. Its own assembled slot keeps concurrent replies separate.
    pub(super) fn park_reply(
        &self,
        logging: &mut LoggingState,
        reply: &LiteLLMSendMessageResponse,
    ) {
        let response = match serde_json::to_value(reply).and_then(serde_json::from_value) {
            Ok(value) => value,
            Err(error) => {
                tracing::warn!(%error, "the agent reply could not be logged");
                return;
            }
        };
        update_completion_start_time(logging, self.success.handler.clock.now());
        logging.parked.assembled = Some(ParkedAssembled {
            response,
            cache_hit: None,
        });
    }

    pub(super) fn log_reply(
        &self,
        logging: &mut LoggingState,
        response: Json,
    ) -> Result<(), LoggingStateError> {
        let reply = FullReply {
            result: SuccessResult::Typed(response),
            answered_at: logging
                .completion_start_time
                .unwrap_or_else(|| self.success.handler.clock.now()),
        };
        let state = self.take_logging(logging)?;
        self.success.log_full_reply(&state, reply);
        if let Some(setup) = Context::current().get::<Arc<Setup>>() {
            let _queued = setup.deferred.set(());
        }
        Ok(())
    }

    // Both A2A ports lend the log at the end of the call. The tracked callback needs to own it after the request returns.
    fn take_logging(
        &self,
        logging: &mut LoggingState,
    ) -> Result<Arc<Mutex<LoggingState>>, LoggingStateError> {
        let init = LoggingInit {
            model: logging.model.clone(),
            call_type: logging.call_type.clone(),
            start_time: logging.start_time,
            litellm_call_id: logging.litellm_call_id.clone(),
            function_id: logging.function_id.clone(),
            litellm_trace_id: Some(logging.litellm_trace_id.clone()),
            messages: None,
            stream: logging.stream,
            kwargs: IndexMap::new(),
            litellm_params: IndexMap::new(),
            callback_dynamic_params: IndexMap::new(),
            trusted_callback_vars: Vec::new(),
            standard_built_in_tools_params: IndexMap::new(),
            dynamic_callbacks: DynamicCallbacks::default(),
            applied_guardrails: None,
            request_logging: RequestLoggingFlags::default(),
            callback_policy: CallbackPolicy::default(),
        };
        let setup = CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        };
        let replacement =
            LoggingState::new(init, setup, &self.redactor, String::new, || Duration::ZERO)?;
        Ok(Arc::new(Mutex::new(mem::replace(logging, replacement))))
    }
}

#[async_trait]
impl StreamSuccessDispatch for &A2aRuntime {
    async fn dispatch(&mut self, logging: &mut LoggingState, call: StreamSuccessCall) {
        let state = match self.take_logging(logging) {
            Ok(state) => state,
            Err(error) => {
                tracing::warn!(%error, "the agent stream log could not be transferred");
                return;
            }
        };
        let request = SuccessRequest {
            result: SuccessResult::Other(call.result),
            start_time: Some(call.start_time),
            end_time: Some(call.end_time),
            cache_hit: call.cache_hit,
            prefer_async_handlers: call.prefer_async_handlers,
            standard_logging_object: None,
            guardrail_snapshot: None,
        };
        match spawn_success_dispatch(
            &self.success.handler,
            &self.success.tracker,
            state,
            request,
            SuccessEntry::Dispatch,
        ) {
            Ok(logged) => {
                if let Some(setup) = Context::current().get::<Arc<Setup>>() {
                    *lock(&setup.logged) = Some(logged);
                }
            }
            Err(error) => tracing::warn!(%error, "the agent stream log was not queued"),
        }
    }
}
