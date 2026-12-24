use std::collections::HashMap;
use std::error::Error;
use std::num::NonZeroUsize;
use std::sync::{Arc, Weak};

use betterlite_config::sections::guardrail_params::decision_check::DecisionModelCheck;
use betterlite_core::api::decisions_send::format::DecisionsOutput;
use betterlite_models::decisions::openai::{DecisionAnswer, DecisionQuestion, PredicateQuestion};
use betterlite_models::judge_primitives::target::JudgeVia;
use thiserror::Error;
use tokio::runtime::{Handle, Id, TryCurrentError};
use tokio::sync::{AcquireError, Mutex, Semaphore};

use super::init::DecisionModelArgs;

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
pub(super) enum CallError<E> {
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

pub(super) struct Caller<C> {
    calls: C,
    questions: Vec<DecisionQuestion>,
    pub(super) limits: Mutex<HashMap<Id, Weak<Semaphore>>>,
}

impl<C: Decisions> Caller<C> {
    pub(super) fn new(calls: C, checks: &[DecisionModelCheck]) -> Self {
        let questions = checks
            .iter()
            .map(|check| {
                DecisionQuestion::Predicate(PredicateQuestion {
                    name: Some(check.name.clone()),
                    instructions: check.instructions.clone(),
                })
            })
            .collect();
        Self {
            calls,
            questions,
            limits: Mutex::default(),
        }
    }

    pub(super) async fn semaphore(
        &self,
        size: NonZeroUsize,
    ) -> Result<Arc<Semaphore>, TryCurrentError> {
        let runtime = Handle::try_current()?.id();
        let mut active = self.limits.lock().await;
        if let Some(limit) = active.get(&runtime).and_then(Weak::upgrade) {
            return Ok(limit);
        }
        // Completed runtimes must not keep the guardrail's semaphore table growing.
        active.retain(|_id, limit| limit.strong_count() != 0);
        let limit = Arc::new(Semaphore::new(size.get()));
        active.insert(runtime, Arc::downgrade(&limit));
        drop(active);
        Ok(limit)
    }

    pub(super) async fn ask(
        &self,
        args: &DecisionModelArgs,
        input: &str,
        limit: &Semaphore,
    ) -> Result<Vec<DecisionAnswer>, CallError<C::Error>> {
        let permit = limit.acquire().await?;
        let model = &args.decision_model;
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
            timeout: args.timeout,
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
