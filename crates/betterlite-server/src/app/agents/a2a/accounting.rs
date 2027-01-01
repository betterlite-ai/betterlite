use std::sync::Arc;

use async_trait::async_trait;
use betterlite_a2a::streaming_iterator::{StreamSuccessCall, StreamSuccessDispatch};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_redis::request_batch::lock;
use opentelemetry::Context;

use super::runtime::A2aRuntime;
use super::setup::Setup;
use crate::app::inference::success_logging::dispatch::{SuccessEntry, spawn_success_dispatch};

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
