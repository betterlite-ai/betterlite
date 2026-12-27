use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_logging::logging_failure::callbacks::FailureCallbacks;
use betterlite_logging::logging_failure::{FailureCall, FailureRecord, FailureReport};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingState, LoggingStateError};
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_logging::payload::lifecycle::LoggingLifecycle;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset};
use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;

use super::records::CallbackLogRecord;
use super::replay::{ReplayOutcome, ReplayPlan, ReplayTimeError, plan_replay};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallbackLogFailure {
    pub index: usize,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallbackLogsResponse {
    pub processed: usize,
    pub failed: usize,
    pub failures: Vec<CallbackLogFailure>,
}

#[derive(Debug, Error)]
pub enum ReplayError {
    #[error(transparent)]
    Plan(#[from] ReplayTimeError),
    #[error("the logging state could not be built: {0}")]
    LoggingState(#[source] LoggingStateError),
    #[error("the replay target failed")]
    Target,
}

#[async_trait]
pub trait ReplayTarget: Send + Sync {
    async fn replay(&self, plan: ReplayPlan) -> Result<(), ReplayError>;
}

// The batch is sequential, a failed record never aborts the rest, and the clock is Send so a handler's future stays Send.
#[must_use]
pub async fn replay_batch(
    target: &dyn ReplayTarget,
    records: &[CallbackLogRecord],
    clock: &mut (dyn FnMut() -> DateTime<FixedOffset> + Send),
) -> CallbackLogsResponse {
    let mut processed = 0_usize;
    let mut failures = Vec::new();
    for (index, record) in records.iter().enumerate() {
        let replayed = match plan_replay(record, clock) {
            Ok(plan) => target.replay(plan).await,
            Err(error) => Err(ReplayError::Plan(error)),
        };
        match replayed {
            Ok(()) => processed = processed.saturating_add(1),
            Err(error) => {
                tracing::error!(index, %error, "CallbackLogsReplayer: failed to replay record");
                failures.push(CallbackLogFailure {
                    index,
                    error: error.to_string(),
                });
            }
        }
    }
    CallbackLogsResponse {
        processed,
        failed: failures.len(),
        failures,
    }
}

// Replays a batch through the server's B250 success and B251 failure handlers, which own the callback fan-out.
pub struct CallbackReplayer {
    lifecycle: Arc<LoggingLifecycle>,
    registry: Arc<RwLock<CallbackRegistry>>,
    redactor: Arc<Redactor>,
}

impl CallbackReplayer {
    #[must_use]
    pub const fn new(
        lifecycle: Arc<LoggingLifecycle>,
        registry: Arc<RwLock<CallbackRegistry>>,
        redactor: Arc<Redactor>,
    ) -> Self {
        Self {
            lifecycle,
            registry,
            redactor,
        }
    }

    async fn replay_success(
        &self,
        state: &mut LoggingState,
        context: &mut CorrelationContext,
        window: (DateTime<FixedOffset>, DateTime<FixedOffset>),
        response: Json,
    ) {
        let request = SuccessRequest {
            result: SuccessResult::Other(response),
            start_time: Some(window.0),
            end_time: Some(window.1),
            cache_hit: None,
            prefer_async_handlers: true,
            standard_logging_object: None,
            guardrail_snapshot: None,
        };
        self.lifecycle.success(state, context, &request).await;
    }

    async fn replay_failure(
        &self,
        state: &mut LoggingState,
        context: &mut CorrelationContext,
        window: (DateTime<FixedOffset>, DateTime<FixedOffset>),
        error_text: String,
    ) {
        let mut record = FailureRecord::default();
        let report = FailureReport {
            exception: Arc::new(ExceptionFacts {
                class_name: "Exception".to_owned(),
                class: None,
                message: Some(error_text),
                code: None,
                status_code: None,
                response_status_code: None,
                llm_provider: None,
                category: None,
                rate_limit_type: None,
                budget_entity_type: None,
                budget_entity_id: None,
                budget_limit: None,
                budget_spend: None,
                proxy_type: None,
                headers: None,
                response_headers: None,
                litellm_response_headers: None,
                traceback_lines: Vec::new(),
            }),
            traceback: String::new(),
            start_time: Some(window.0),
            end_time: Some(window.1),
        };
        let callbacks = FailureCallbacks {
            registry: self.registry.as_ref(),
            dynamic: None,
        };
        let mut call = FailureCall {
            state,
            record: &mut record,
            context,
        };
        self.lifecycle
            .failure(&mut call, &report, &callbacks, true)
            .await;
    }
}

#[async_trait]
impl ReplayTarget for CallbackReplayer {
    async fn replay(&self, plan: ReplayPlan) -> Result<(), ReplayError> {
        let ReplayPlan {
            init,
            details,
            start_time,
            end_time,
            outcome,
        } = plan;
        let mut correlation = CorrelationContext::default();
        let mut state = LoggingState::new(
            init,
            CorrelationSetup {
                context: &mut correlation,
                settings: CorrelationSettings::default(),
            },
            &self.redactor,
            || Uuid::new_v4().to_string(),
            || Duration::ZERO,
        )
        .map_err(ReplayError::LoggingState)?;
        state.model_call_details.extend(details);
        let mut context = CorrelationContext::default();
        let window = (start_time, end_time);
        match outcome {
            ReplayOutcome::Success { response } => {
                self.replay_success(&mut state, &mut context, window, response)
                    .await;
            }
            ReplayOutcome::Failure { error_text } => {
                self.replay_failure(&mut state, &mut context, window, error_text)
                    .await;
            }
        }
        Ok(())
    }
}
