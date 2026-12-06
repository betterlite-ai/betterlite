use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_logging::logging_failure::callbacks::FailureCallbacks;
use betterlite_logging::logging_failure::{FailureCall, FailureRecord, FailureReport};
use betterlite_logging::logging_metadata::exception::ExceptionFacts;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_logging::payload::lifecycle::LoggingLifecycle;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset};
use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;

use super::records::CallbackLogRecord;
use super::replay::{ReplayOutcome, ReplayPlan, ReplayTimeError, plan_replay};

#[derive(Debug, Clone, PartialEq, Serialize)]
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
    #[error("the logging state could not be built: {source}")]
    LoggingState {
        #[source]
        source: betterlite_logging::logging_state::LoggingStateError,
    },
    #[error("the replay target failed")]
    Target,
}

#[async_trait]
pub trait ReplayTarget: Send + Sync {
    async fn replay(&self, plan: ReplayPlan) -> Result<(), ReplayError>;
}

// The batch is sequential and a failed record never aborts the rest, as CallbackLogsReplayer.replay_batch does.
#[must_use]
pub async fn replay_batch(
    target: &dyn ReplayTarget,
    records: &[CallbackLogRecord],
    clock: &mut dyn FnMut() -> DateTime<FixedOffset>,
) -> CallbackLogsResponse {
    let mut processed = 0_usize;
    let mut failures = Vec::new();
    for (index, record) in records.iter().enumerate() {
        let replayed = match plan_replay(record, clock) {
            Ok(plan) => target.replay(plan).await,
            Err(error) => Err(ReplayError::Plan(error)),
        };
        match replayed {
            Ok(()) => processed += 1,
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
    registry: Arc<CallbackRegistry>,
    redactor: Arc<Redactor>,
}

impl CallbackReplayer {
    #[must_use]
    pub fn new(
        lifecycle: Arc<LoggingLifecycle>,
        registry: Arc<CallbackRegistry>,
        redactor: Arc<Redactor>,
    ) -> Self {
        Self {
            lifecycle,
            registry,
            redactor,
        }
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
        .map_err(|source| ReplayError::LoggingState { source })?;
        for (name, value) in details {
            state.model_call_details.insert(name, value);
        }
        let mut context = CorrelationContext::default();
        match outcome {
            ReplayOutcome::Success { response } => {
                let request = SuccessRequest {
                    result: SuccessResult::Other(response),
                    start_time: Some(start_time),
                    end_time: Some(end_time),
                    cache_hit: None,
                    prefer_async_handlers: true,
                    standard_logging_object: None,
                    guardrail_snapshot: None,
                };
                self.lifecycle
                    .success(&mut state, &mut context, &request)
                    .await;
            }
            ReplayOutcome::Failure { error_text } => {
                let mut record = FailureRecord::default();
                let report = FailureReport {
                    exception: Arc::new(ExceptionFacts {
                        class_name: "Exception".to_owned(),
                        message: Some(error_text),
                        ..ExceptionFacts::default()
                    }),
                    traceback: String::new(),
                    start_time: Some(start_time),
                    end_time: Some(end_time),
                };
                let callbacks = FailureCallbacks {
                    registry: self.registry.as_ref(),
                    dynamic: None,
                };
                let mut call = FailureCall {
                    state: &mut state,
                    record: &mut record,
                    context: &mut context,
                };
                self.lifecycle
                    .failure(&mut call, &report, &callbacks, true)
                    .await;
            }
        }
        Ok(())
    }
}
