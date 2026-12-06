use std::sync::Arc;

use betterlite_openai::chat::ChatMessage;
use rust_decimal::Decimal;

use crate::classifier_context::payload::{ContextRequest, build_context};
use crate::classifier_message_text::markers::MarkerPair;
use crate::classifier_verdict::call::RequestKwargs;
use crate::classifier_verdict::reply::parse_class_reply;
use crate::complexity_scoring::classify::Scorer;
use crate::complexity_scoring::tier::Tier;
use crate::tier_definitions::checks::ClassifierKind;

use super::call::{
    CallRequest, ClassifierCall, ClassifierCallError, ClassifierCompletion, classifier_call,
    messages_for_call,
};
use super::circuit::ClassifierCircuit;
use super::error::ClassifierError;
use super::outcome::{CIRCUIT_OPEN_SIGNAL, Classification, ClassifierOutcome};
use super::settings::{LlmSettings, Settings};
use super::short_circuit::Gate;

// everything one classification reads from the request, after B384's extraction and the config's bounds
pub struct ClassifierRequest<'request> {
    pub prompt: &'request str,
    pub system_prompt: Option<&'request str>,
    pub request_kwargs: Option<&'request RequestKwargs>,
    pub messages: &'request [ChatMessage],
    pub markers: &'request [MarkerPair<'request>],
    pub encrypted_task: bool,
}

// the llm, heuristic_first and hybrid classifier paths over one router's resolved settings
pub struct ClassifierService {
    pub(super) settings: Settings,
    pub(super) scorer: Scorer,
    completion: Arc<dyn ClassifierCompletion>,
    circuit: Option<ClassifierCircuit>,
}

impl ClassifierService {
    #[must_use]
    pub fn new(
        settings: Settings,
        scorer: Scorer,
        completion: Arc<dyn ClassifierCompletion>,
        clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    ) -> Self {
        let circuit = settings
            .circuit_cooldown_seconds
            .map(|cooldown| ClassifierCircuit::new(cooldown, clock));
        Self {
            settings,
            scorer,
            completion,
            circuit,
        }
    }

    // aclassify's heuristic_first, hybrid and llm arms; every other kind is the local scorer's
    pub async fn classify(
        &self,
        request: &ClassifierRequest<'_>,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        let kind = self.settings.classifier_type;
        let llm_configured = self.settings.llm.is_some();
        match kind {
            ClassifierKind::HeuristicFirst if llm_configured => {
                if request.encrypted_task {
                    return self.with_llm(request, None).await;
                }
                self.short_circuit(request, Gate::HeuristicFirst).await
            }
            ClassifierKind::Hybrid if llm_configured => {
                if request.encrypted_task {
                    return self.with_llm(request, None).await;
                }
                self.short_circuit(request, Gate::Hybrid).await
            }
            ClassifierKind::Llm => self.with_llm(request, None).await,
            ClassifierKind::Heuristic
            | ClassifierKind::HeuristicV2
            | ClassifierKind::Capability
            | ClassifierKind::LlmV2
            | ClassifierKind::Custom
            | ClassifierKind::Jev
            | ClassifierKind::HeuristicFirst
            | ClassifierKind::Hybrid => Ok(ClassifierOutcome::Classified(
                self.resolve_scored(request, None)?,
            )),
        }
    }

    // aclassify's last check: a kind that names the classifier without its config scores locally
    // _llm_classifier_outcome: permit, bounded call, success or the configured fallback
    pub(super) async fn with_llm(
        &self,
        request: &ClassifierRequest<'_>,
        scored: Option<Classification>,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        let Some(llm) = self.settings.llm.as_ref() else {
            return Ok(ClassifierOutcome::Classified(
                self.resolve_scored(request, scored)?,
            ));
        };
        let Some(circuit) = self.circuit.as_ref() else {
            return self.classify_with_llm(request, llm, scored).await;
        };
        let Some(permit) = circuit.acquire_permit() else {
            return self.failure_outcome(request, scored, Some(CIRCUIT_OPEN_SIGNAL));
        };
        let mut guard = PermitGuard::new(circuit, permit);
        match self.attempt(request, llm).await {
            Attempt::Verdict(tier, cost) => {
                guard.record_success();
                Ok(ClassifierOutcome::Classified(Classification::llm(
                    tier, cost,
                )))
            }
            Attempt::Cancelled => {
                guard.record_failure(false);
                Err(ClassifierError::Cancelled)
            }
            Attempt::Failed { is_timeout } => {
                guard.record_failure(is_timeout);
                self.failure_outcome(request, scored, None)
            }
        }
    }

    // the same call with no breaker between it and the completion
    async fn classify_with_llm(
        &self,
        request: &ClassifierRequest<'_>,
        llm: &LlmSettings,
        scored: Option<Classification>,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        let attempt = self.attempt(request, llm).await;
        self.attempted(attempt, request, scored)
    }

    // the verdict of one attempt, or the fallback outcome that replaces it
    fn attempted(
        &self,
        attempt: Attempt,
        request: &ClassifierRequest<'_>,
        scored: Option<Classification>,
    ) -> Result<ClassifierOutcome, ClassifierError> {
        match attempt {
            Attempt::Verdict(tier, cost) => Ok(ClassifierOutcome::Classified(Classification::llm(
                tier, cost,
            ))),
            Attempt::Cancelled => Err(ClassifierError::Cancelled),
            Attempt::Failed { .. } => self.failure_outcome(request, scored, None),
        }
    }

    // _classify_with_llm plus its bounded await: the verdict, a cancellation, or a fallback-worthy failure
    async fn attempt(&self, request: &ClassifierRequest<'_>, llm: &LlmSettings) -> Attempt {
        let call = match self.prepare_call(request, llm) {
            Ok(call) => call,
            Err(_error) => return Attempt::Failed { is_timeout: false },
        };
        let deadline = tokio::time::timeout(llm.timeout, self.completion.complete(&call)).await;
        let reply = match deadline {
            Err(_elapsed) => return Attempt::Failed { is_timeout: true },
            Ok(Err(ClassifierCallError::Cancelled)) => return Attempt::Cancelled,
            Ok(Err(error)) => {
                return Attempt::Failed {
                    is_timeout: matches!(error, ClassifierCallError::Timeout),
                };
            }
            Ok(Ok(reply)) => reply,
        };
        match parse_class_reply(reply.content.as_bytes(), &self.settings.tier_set) {
            Ok(verdict) => Attempt::Verdict(verdict.tier, reply.cost),
            Err(_error) => Attempt::Failed { is_timeout: false },
        }
    }

    fn prepare_call(
        &self,
        request: &ClassifierRequest<'_>,
        llm: &LlmSettings,
    ) -> Result<ClassifierCall, ClassifierError> {
        let context = build_context(&ContextRequest {
            prompt: request.prompt,
            system_prompt: request.system_prompt,
            request_kwargs: request.request_kwargs,
            messages: request.messages,
            markers: request.markers,
            encrypted_task: request.encrypted_task,
            settings: &self.settings.context,
            gate: self.settings.gate,
            vision: Some(&self.settings.vision),
        })?;
        let messages = messages_for_call(&context, &llm.system_prompt)?;
        classifier_call(&CallRequest {
            kwargs: request.request_kwargs,
            model: &llm.model,
            messages: &messages,
            response_format: &llm.response_format,
            reasoning_effort: llm.reasoning_effort.as_deref(),
            timeout: llm.timeout,
        })
    }
}

enum Attempt {
    Verdict(Tier, Option<Decimal>),
    Cancelled,
    Failed { is_timeout: bool },
}

// the permit is recorded exactly once: by an explicit outcome, or by the drop that means cancellation
struct PermitGuard<'circuit> {
    circuit: &'circuit ClassifierCircuit,
    permit: u64,
    armed: bool,
}

impl<'circuit> PermitGuard<'circuit> {
    fn new(circuit: &'circuit ClassifierCircuit, permit: u64) -> Self {
        Self {
            circuit,
            permit,
            armed: true,
        }
    }

    fn record_success(&mut self) {
        self.circuit.record_success(self.permit);
        self.armed = false;
    }

    fn record_failure(&mut self, is_timeout: bool) {
        self.circuit.record_failure(self.permit, is_timeout);
        self.armed = false;
    }
}

impl Drop for PermitGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.circuit.record_failure(self.permit, false);
        }
    }
}
