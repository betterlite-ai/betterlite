use super::chat::BridgedReply;
use super::{dispatch::Dispatched, provider::Provider};
use async_trait::async_trait;
use betterlite_core::api::response_id_traversal::response_id::{ResponseRewriteError, transcode};
use betterlite_core::api::responses_agentic_execution::executor::{
    AnthropicContinuation, ContinuationExecutor, ResponsesContinuation,
};
use betterlite_core::api::responses_create::{bridge::Created, call::ResponsesCreateCall};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState, LoggingStateError};
use betterlite_models::decisions::Json;
use chrono::{DateTime, FixedOffset};
use serde::Serialize;
use serde_json::value::RawValue;
use std::time::Duration;
use uuid::Uuid;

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
    #[error("a Responses continuation requires a buffered Responses answer")]
    Answer,
    #[error("an Anthropic continuation requires the messages executor")]
    Anthropic,
}

#[derive(Serialize)]
struct LogSeed<'call> {
    model: &'call str,
    call_type: &'static str,
    start_time: DateTime<FixedOffset>,
    litellm_call_id: &'call str,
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
        let mut nested = self.provider.clone();
        nested.bridged = BridgedReply::default();
        let dispatched = Dispatched::new(nested, self.logging(&call.model)?, None);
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

impl Continuation {
    pub(super) fn logging(&self, model: &str) -> Result<LoggingState, ContinuationError> {
        let init: LoggingInit = transcode(&LogSeed {
            model,
            call_type: "aresponses",
            start_time: chrono::Utc::now().fixed_offset(),
            litellm_call_id: &self.call_id,
            function_id: Uuid::new_v4().to_string(),
        })?;
        let mut context = CorrelationContext::default();
        Ok(LoggingState::new(
            init,
            CorrelationSetup {
                context: &mut context,
                settings: CorrelationSettings::default(),
            },
            &self.provider.server.executor.redactor,
            || Uuid::new_v4().to_string(),
            || Duration::ZERO,
        )?)
    }
}
