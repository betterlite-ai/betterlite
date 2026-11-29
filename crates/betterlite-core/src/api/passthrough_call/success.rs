use std::sync::{Arc, Mutex as StdMutex, PoisonError};

use async_trait::async_trait;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_streams::flush::{StreamCollector, async_flush_passthrough};
use betterlite_logging::logging_success::dispatch::dispatch_success_handlers;
use betterlite_logging::logging_success::handler::SuccessHandler;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::passthrough::transformation::PassthroughStreamCollector;
use betterlite_openai::passthrough::transformation::types::{
    PassthroughError, PassthroughLogging, PassthroughTarget, RelayCallType, RelayedReply,
    RelayedResponse,
};
use tokio::sync::Mutex;

use super::config::PassthroughCallConfig;
use super::logged;
use super::send::RelayContext;
use crate::passthrough_stream::logging::SpendLogging;
use crate::passthrough_stream::spend_collection::BoxedCollector;

mod blocking;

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
        call_type.as_str().clone_into(&mut self.state.call_type);
    }

    fn logging_state(&mut self) -> Option<&mut LoggingState> {
        Some(&mut *self.state)
    }
}
// An AWS port logs a Bedrock ModelResponse; the call's own result carries it as the chat reply
pub(crate) struct PortStreamCollector<'port> {
    pub(crate) inner: Box<dyn PassthroughStreamCollector<Logged = Json> + Send + 'port>,
}
impl PassthroughStreamCollector for PortStreamCollector<'_> {
    type Logged = SuccessResult;

    fn add(&mut self, chunk: &[u8]) {
        self.inner.add(chunk);
    }

    fn build_logged_response(
        &self,
        logging_obj: &mut dyn PassthroughLogging,
    ) -> Result<Option<SuccessResult>, PassthroughError> {
        let logged = self.inner.build_logged_response(logging_obj)?;
        Ok(logged.map(SuccessResult::Chat))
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
        let chunks = CollectedChunks(StdMutex::new(collector));
        let result =
            async_flush_passthrough(&handler, &mut log.state, &mut log.correlation, &chunks).await;
        drop(guard);
        result
    }

    fn flush_collected_chunks(
        &self,
        collector: BoxedCollector<SuccessResult>,
    ) -> Result<(), PassthroughError> {
        blocking::flush(self, collector)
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

// The provider hook's answer for a full reply, or Json null when no config logs it.
fn logged_result(
    config: &PassthroughCallConfig,
    target: &PassthroughTarget<'_>,
    reply: RelayedReply<'_>,
    request_data: &Object,
    state: &mut LoggingState,
) -> SuccessResult {
    let mut logging_obj = StateLogging { state };
    logged::logging_non_streaming_response(config, target, reply, request_data, &mut logging_obj)
        .unwrap_or(SuccessResult::Other(Json::Null))
}

// The @client wrapper's success log for a full reply: the provider's projected body reaches the callbacks before the call returns
pub(crate) async fn log_full_reply(
    context: &RelayContext<'_>,
    status_code: u16,
    headers: &[(String, String)],
    body: &[u8],
) {
    let mut guard = context.log.lock().await;
    let Some(success) = guard.success.clone() else {
        return;
    };
    let config = context.config();
    let target = PassthroughTarget {
        model: context.model,
        custom_llm_provider: context.provider,
        endpoint: context.endpoint,
    };
    let response = RelayedResponse { status_code, body };
    let result = logged_result(
        &config,
        &target,
        RelayedReply {
            response: &response,
            headers,
        },
        &context.request_data,
        &mut guard.state,
    );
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
    drop(guard);
}
