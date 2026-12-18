use std::sync::Arc;

use thiserror::Error;
use tokio::time::timeout;

use crate::classifier_verdict::call::RequestKwargs;
use crate::classifier_verdict::diagnostics::{
    RejectedReply, RejectionDiagnostic, classifier_reply_is_private,
};
use crate::llm_classifier::call::{ClassifierCallError, ClassifierReply};
use crate::llm_classifier::circuit::{ClassifierCircuit, PermitGuard};
use crate::llm_classifier::error::ClassifierError;
use crate::llm_classifier::outcome::CIRCUIT_OPEN_SIGNAL;
use crate::llm_classifier::service::ClassifierRequest;

use super::call::{PrepareError, SolverCall, SolverCompletion};
use super::decision::classify;
use super::error::TwoSolverError;
use super::outcome::{OutcomeSource, SolverOutcome};
use super::reply::parse_solver_reply;
use super::settings::SolverSettings;

#[derive(Debug, Error)]
enum AttemptError {
    #[error(transparent)]
    Prepare(#[from] PrepareError),
    #[error(transparent)]
    Call(#[from] ClassifierCallError),
}

pub struct TwoSolverService {
    settings: SolverSettings,
    completion: Arc<dyn SolverCompletion>,
    circuit: Option<ClassifierCircuit>,
}

impl TwoSolverService {
    #[must_use]
    pub fn new(
        settings: SolverSettings,
        completion: Arc<dyn SolverCompletion>,
        clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    ) -> Self {
        let circuit = settings
            .circuit_cooldown_seconds
            .map(|seconds| ClassifierCircuit::new(seconds, clock));
        Self {
            settings,
            completion,
            circuit,
        }
    }

    pub async fn classify(
        &self,
        request: &ClassifierRequest<'_>,
    ) -> Result<SolverOutcome, ClassifierError> {
        let mut guard = if let Some(circuit) = &self.circuit {
            let Some(permit) = circuit.acquire_permit() else {
                let mut denied = SolverOutcome::from_verdict(
                    &self.settings,
                    OutcomeSource::Fallback("LLM classifier circuit is open"),
                    None,
                );
                denied.signals.push(CIRCUIT_OPEN_SIGNAL.to_owned());
                return Ok(denied);
            };
            Some(PermitGuard::new(circuit, permit))
        } else {
            None
        };
        let reply = match self.attempt(request).await {
            Ok(reply) => reply,
            Err(AttemptError::Call(ClassifierCallError::Cancelled)) => {
                return Err(ClassifierError::Cancelled);
            }
            Err(error) => {
                if let Some(permit) = guard.as_mut() {
                    permit.record_failure(matches!(
                        error,
                        AttemptError::Call(ClassifierCallError::Timeout)
                    ));
                }
                return Ok(SolverOutcome::from_verdict(
                    &self.settings,
                    OutcomeSource::Fallback("LLM classifier failed"),
                    None,
                ));
            }
        };
        Ok(self.outcome(&reply, request.request_kwargs, guard.as_mut()))
    }

    fn outcome(
        &self,
        reply: &ClassifierReply,
        kwargs: Option<&RequestKwargs>,
        guard: Option<&mut PermitGuard<'_>>,
    ) -> SolverOutcome {
        let verdict = match parse_solver_reply(reply.content.as_bytes()) {
            Ok(verdict) => verdict,
            Err(error) => {
                log_rejection(
                    &error,
                    &reply.content,
                    kwargs,
                    self.settings.turn_off_message_logging,
                );
                return SolverOutcome::from_verdict(
                    &self.settings,
                    OutcomeSource::Fallback("Invalid LLM V2 forecast"),
                    reply.cost,
                );
            }
        };
        if let Some(permit) = guard {
            permit.record_success();
        }
        let decision = classify(&self.settings.config, verdict);
        SolverOutcome::from_verdict(
            &self.settings,
            OutcomeSource::Classified(Box::new(decision)),
            reply.cost,
        )
    }

    async fn attempt(
        &self,
        request: &ClassifierRequest<'_>,
    ) -> Result<ClassifierReply, AttemptError> {
        if self.settings.timeout.is_zero() {
            return Err(AttemptError::Call(ClassifierCallError::Timeout));
        }
        let call = SolverCall::prepare(&self.settings, request)?;
        timeout(call.timeout, self.completion.complete(&call))
            .await
            .unwrap_or(Err(ClassifierCallError::Timeout))
            .map_err(AttemptError::Call)
    }
}

fn log_rejection(
    error: &TwoSolverError,
    content: &str,
    kwargs: Option<&RequestKwargs>,
    turn_off_message_logging: bool,
) {
    if matches!(error, TwoSolverError::ReplyTooLarge { .. }) {
        tracing::warn!(
            "ComplexityRouter: classifier verdict rejected ({error}); raw reply withheld (the reply exceeds the parsing limit)"
        );
        return;
    }
    let diagnostic = rejection(error, content, kwargs, turn_off_message_logging);
    tracing::warn!("{diagnostic}");
}

pub(super) fn rejection(
    error: &TwoSolverError,
    content: &str,
    kwargs: Option<&RequestKwargs>,
    turn_off_message_logging: bool,
) -> RejectionDiagnostic {
    if classifier_reply_is_private(kwargs, turn_off_message_logging) {
        // Serde's schema errors may quote a rejected value from the reply.
        return RejectionDiagnostic {
            problems: "Invalid LLM V2 forecast".to_owned(),
            reply: RejectedReply::Withheld,
        };
    }
    RejectionDiagnostic {
        problems: error.to_string(),
        reply: RejectedReply::Raw(content.to_owned()),
    }
}
