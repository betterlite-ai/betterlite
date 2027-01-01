use super::{dispatch::Dispatched, provider::Provider};
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_agentic_execution::executor::{
    AnthropicContinuation, ContinuationExecutor, ResponsesContinuation,
};
use betterlite_core::api::responses_create::{bridge::Created, call::ResponsesCreateCall};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::routes::CallType;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_models::decisions::Json;
use chrono::{DateTime, FixedOffset};
use serde::Serialize;
use serde_json::value::RawValue;
use std::time::Duration;

pub(super) struct Continuation {
    pub(super) provider: Provider,
    pub(super) call_id: String,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum ContinuationError {
    #[error(transparent)]
    Rewrite(#[from] ResponseRewriteError),
    #[error(transparent)]
    Logging(#[from] LoggingStateError),
    #[error(transparent)]
    Dispatch(#[from] DispatchError),
    #[error("the gateway clock is outside the logging timestamp range")]
    Timestamp,
    #[error("a Responses continuation requires a buffered Responses answer")]
    Answer,
    #[error("an Anthropic continuation requires the messages executor")]
    Anthropic,
}

#[derive(Serialize)]
struct LogSeed<'call> {
    model: &'call str,
    call_type: CallType,
    start_time: DateTime<FixedOffset>,
    litellm_call_id: String,
    function_id: String,
}

#[async_trait]
impl ContinuationExecutor for Continuation {
    type Error = ContinuationError;
    async fn responses(&self, call: &ResponsesContinuation) -> Result<Box<RawValue>, Self::Error> {
        let mut fields = call.params.clone();
        fields.extend(call.kwargs.clone());
        fields.insert("input".to_owned(), transcode(&call.input)?);
        fields.insert("model".to_owned(), Json::Text(call.model.clone()));
        let mut request: ResponsesCreateCall = transcode(&fields)?;
        request.model = self.provider.deployment.litellm_model.clone();
        request.api_base = Some(self.provider.deployment.api_base.clone());
        request.api_key = self.provider.deployment.api_key.clone();
        request.timeout = Some(self.provider.deployment.timeout_seconds);
        // the nested call has a bridge slot of its own, so its chat answer never stands in for the request's
        let state = logging(
            &self.provider.server,
            &call.model,
            CallType::Aresponses,
            Some(&self.call_id),
        )?;
        let dispatched = Dispatched::new(self.provider.mcp_round(), state, None);
        let answer = dispatched.execute(request).await?;
        match answer {
            Created::Responses(stamped) => Ok(transcode(&stamped.response)?),
            Created::Raw(raw) => Ok(raw),
            Created::Live(_) | Created::Synthetic(_) | Created::Chat(_) => {
                Err(ContinuationError::Answer)
            }
        }
    }
    async fn anthropic_messages(
        &self,
        _call: &AnthropicContinuation,
    ) -> Result<Box<RawValue>, Self::Error> {
        Err(ContinuationError::Anthropic)
    }
}

pub(super) fn logging(
    server: &ServerState,
    model: &str,
    call_type: CallType,
    call_id: Option<&str>,
) -> Result<LoggingState, ContinuationError> {
    let executor = &server.executor;
    let next_id = || (executor.next_id)().to_string();
    let start = i64::try_from((executor.clock)())
        .ok()
        .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
        .ok_or(ContinuationError::Timestamp)?;
    let init: LoggingInit = transcode(&LogSeed {
        model,
        call_type,
        start_time: start.fixed_offset(),
        litellm_call_id: call_id.map_or_else(next_id, str::to_owned),
        function_id: next_id(),
    })?;
    let mut context = CorrelationContext::default();
    Ok(LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        },
        &executor.redactor,
        next_id,
        || Duration::from_secs((executor.clock)()),
    )?)
}
