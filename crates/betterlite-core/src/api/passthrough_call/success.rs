use std::sync::{Arc, Mutex as StdMutex, PoisonError};

use async_trait::async_trait;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_streams::flush::{
    StreamCollector, async_flush_passthrough, flush_passthrough,
};
use betterlite_logging::logging_success::dispatch::dispatch_success_handlers;
use betterlite_logging::logging_success::handler::SuccessHandler;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_models::decisions::Json;
use betterlite_openai::passthrough::transformation::BasePassthroughConfig as _;
use betterlite_openai::passthrough::transformation::PassthroughStreamCollector as _;
use betterlite_openai::passthrough::transformation::types::{
    PassthroughError, PassthroughLogging, PassthroughTarget, RelayCallType, RelayedResponse,
};
use tokio::sync::Mutex;

use super::config::PassthroughCallConfig;
use super::send::RelayContext;
use crate::passthrough_stream::logging::SpendLogging;
use crate::passthrough_stream::spend_collection::BoxedCollector;

// Everything one pass-through call logs through, shared by the caller, the call and its relay as LiteLLM shares one logging object
pub struct PassthroughLog {
    pub state: LoggingState,
    pub correlation: CorrelationContext,
    pub success: Option<Arc<OwnedSuccessHandler>>,
}

// The logging object the provider hooks write into: the call's own state behind one field
struct StateLogging<'state> {
    state: &'state mut LoggingState,
}

impl PassthroughLogging for StateLogging<'_> {
    fn set_call_type(&mut self, call_type: RelayCallType) {
        self.state.call_type = call_type.as_str().to_owned();
    }
}

// The relay's sink: the shared log and the target its spend flush reports
pub struct RelayLogging {
    pub(crate) log: Arc<Mutex<PassthroughLog>>,
    pub(crate) model: String,
    pub(crate) custom_llm_provider: String,
    pub(crate) endpoint: String,
}

#[async_trait]
impl SpendLogging<SuccessResult> for RelayLogging {
    type FlushError = PassthroughError;

    fn spend_target(&self) -> PassthroughTarget<'_> {
        PassthroughTarget {
            model: &self.model,
            custom_llm_provider: &self.custom_llm_provider,
            endpoint: &self.endpoint,
        }
    }

    async fn async_flush_collected_chunks(
        &self,
        collector: BoxedCollector<SuccessResult>,
    ) -> Result<(), PassthroughError> {
        let mut guard = self.log.lock().await;
        let Some(success) = guard.success.clone() else {
            return Ok(());
        };
        let handler = SuccessHandler::from(success.as_ref());
        let log = &mut *guard;
        let collector = CollectedChunks(StdMutex::new(collector));
        async_flush_passthrough(&handler, &mut log.state, &mut log.correlation, &collector).await
    }

    fn flush_collected_chunks(
        &self,
        collector: BoxedCollector<SuccessResult>,
    ) -> Result<(), PassthroughError> {
        let mut guard = self.log.blocking_lock();
        let Some(success) = guard.success.clone() else {
            return Ok(());
        };
        let handler = SuccessHandler::from(success.as_ref());
        let log = &mut *guard;
        let collector = CollectedChunks(StdMutex::new(collector));
        flush_passthrough(&handler, &mut log.state, &mut log.correlation, &collector)
    }
}

// B252's collector seam over B3572's Send-only box, so the borrow survives the async flush
struct CollectedChunks(StdMutex<BoxedCollector<SuccessResult>>);

impl StreamCollector for CollectedChunks {
    type Error = PassthroughError;

    fn build_logged_response(
        &self,
        state: &mut LoggingState,
    ) -> Result<Option<SuccessResult>, PassthroughError> {
        let collector = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let mut logging = StateLogging { state };
        collector.build_logged_response(&mut logging)
    }
}

// The @client wrapper's success log for a full reply: the provider's projected body reaches the callbacks before the call returns
pub(crate) async fn log_full_reply(context: &RelayContext<'_>, status_code: u16, body: &[u8]) {
    let mut guard = context.log.lock().await;
    let Some(success) = guard.success.clone() else {
        return;
    };
    let config = PassthroughCallConfig {
        tag: context.tag,
        environment: Arc::clone(&context.environment),
        aws: Arc::clone(&context.aws),
    };
    let target = PassthroughTarget {
        model: context.model,
        custom_llm_provider: context.provider,
        endpoint: context.endpoint,
    };
    let response = RelayedResponse { status_code, body };
    let result = {
        let mut logging_obj = StateLogging {
            state: &mut guard.state,
        };
        config.logging_non_streaming_response(
            &target,
            &response,
            &context.request_data,
            &mut logging_obj,
        )
    }
    .unwrap_or(SuccessResult::Other(Json::Null));
    let request = SuccessRequest {
        result,
        start_time: None,
        end_time: None,
        cache_hit: None,
        prefer_async_handlers: false,
        standard_logging_object: None,
        guardrail_snapshot: None,
    };
    let handler = SuccessHandler::from(success.as_ref());
    let log = &mut *guard;
    dispatch_success_handlers(&handler, &mut log.state, &mut log.correlation, &request).await;
}
