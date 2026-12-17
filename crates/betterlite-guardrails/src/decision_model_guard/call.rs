use std::error::Error;
use std::sync::{Arc, Weak};

use betterlite_core::api::decisions_send::format::DecisionsOutput;
use betterlite_models::decisions::openai::{DecisionAnswer, DecisionQuestion};
use betterlite_models::judge_primitives::target::JudgeVia;
use thiserror::Error;
use tokio::runtime::{Handle, TryCurrentError};
use tokio::sync::{AcquireError, Semaphore};

use super::DecisionModelGuardrail;

#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    Router { fallbacks: [String; 0] },
    Sdk,
}

pub struct DecisionCall<'call> {
    pub route: Route,
    pub model: &'call str,
    pub input: &'call str,
    pub questions: &'call [DecisionQuestion],
    pub num_retries: u32,
    pub timeout: Option<f64>,
}

pub trait Decisions: Send + Sync {
    type Error: Error + Send + Sync + 'static;
    fn judge_target(&self, model: &str) -> JudgeVia;
    fn decide(
        &self,
        call: DecisionCall<'_>,
    ) -> impl Future<Output = Result<DecisionsOutput, Self::Error>> + Send;
}

#[derive(Debug, Error)]
pub(super) enum CallError<E: Error> {
    #[error("decisions call failed: {source}")]
    Upstream {
        #[source]
        source: E,
    },
    #[error("decisions call returned SystemOne, expected OpenAI format")]
    WrongFormat,
    #[error(transparent)]
    Closed(#[from] AcquireError),
}

impl<C: Decisions> DecisionModelGuardrail<C> {
    pub(super) async fn semaphore(&self) -> Result<Arc<Semaphore>, TryCurrentError> {
        let runtime = Handle::try_current()?.id();
        let mut active = self.limits.lock().await;
        if let Some(limit) = active.get(&runtime).and_then(Weak::upgrade) {
            return Ok(limit);
        }
        // Completed runtimes must not keep the guardrail's semaphore table growing.
        active.retain(|_id, limit| limit.strong_count() != 0);
        let limit = Arc::new(Semaphore::new(
            self.args.max_concurrent_decision_calls.get(),
        ));
        active.insert(runtime, Arc::downgrade(&limit));
        Ok(limit)
    }

    pub(super) async fn ask(
        &self,
        input: &str,
        limit: &Semaphore,
    ) -> Result<Vec<DecisionAnswer>, CallError<C::Error>> {
        let permit = limit.acquire().await?;
        let model = &self.args.decision_model;
        let route = match self.calls.judge_target(model) {
            JudgeVia::Router => Route::Router { fallbacks: [] },
            JudgeVia::Nothing | JudgeVia::Sdk => Route::Sdk,
        };
        let call = DecisionCall {
            route,
            model,
            input,
            questions: &self.questions,
            num_retries: 0,
            timeout: self.args.timeout,
        };
        let output = self
            .calls
            .decide(call)
            .await
            .map_err(|source| CallError::Upstream { source })?;
        drop(permit);
        match output {
            DecisionsOutput::OpenAi(response) => Ok(response.answers),
            DecisionsOutput::SystemOne(_) => Err(CallError::WrongFormat),
        }
    }
}
