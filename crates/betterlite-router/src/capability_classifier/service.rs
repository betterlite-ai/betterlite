use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use rust_decimal::Decimal;
use tokio::time::timeout;

use crate::capability_forecast::forecast::{Route, route};
use crate::classifier_context::images::{ClassifierGate, image_parts};
use crate::classifier_context::payload::task_asks;
use crate::classifier_message_text::markers::MarkerPair;
use crate::classifier_verdict::call::RequestKwargs;
use crate::llm_classifier::call::ClassifierCallError;
use crate::llm_classifier::circuit::ClassifierCircuit;
use crate::llm_classifier::outcome::CIRCUIT_OPEN_SIGNAL;

use super::call::{
    CallRequest, CapabilityCall, CapabilityCompletion, capability_call, messages_for_call,
};
use super::error::CapabilityError;
use super::outcome::Classification;
use super::settings::Settings;

// everything a capability classification reads from one request, after B384's extraction
pub struct CapabilityRequest<'request> {
    pub prompt: &'request str,
    pub request_kwargs: Option<&'request RequestKwargs>,
    pub messages: &'request [ChatMessage],
    pub markers: &'request [MarkerPair<'request>],
    pub encrypted_task: Option<&'request Json>,
}

// _capability_classifier_outcome over one router's resolved settings
pub struct CapabilityService {
    pub(crate) settings: Settings,
    completion: Arc<dyn CapabilityCompletion>,
    circuit: Option<ClassifierCircuit>,
}

impl CapabilityService {
    #[must_use]
    pub fn new(
        settings: Settings,
        completion: Arc<dyn CapabilityCompletion>,
        clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    ) -> Self {
        let circuit = settings
            .circuit_cooldown_seconds
            .map(|cooldown| ClassifierCircuit::new(cooldown, clock));
        Self {
            settings,
            completion,
            circuit,
        }
    }

    // permit, bounded call, and either the forecast's tier or the capable-tier fallback
    pub async fn classify(
        &self,
        request: &CapabilityRequest<'_>,
    ) -> Result<Classification, CapabilityError> {
        let Some(circuit) = self.circuit.as_ref() else {
            return self.attempted(self.attempt(request).await);
        };
        let Some(permit) = circuit.acquire_permit() else {
            return Ok(Classification::fallback(
                self.settings.capable_tier.clone(),
                Some(CIRCUIT_OPEN_SIGNAL),
            ));
        };
        let mut guard = PermitGuard::new(circuit, permit);
        match self.attempt(request).await {
            Attempt::Forecast { route, cost } => {
                guard.record_success();
                Ok(self.classified(route, cost))
            }
            Attempt::Cancelled => {
                guard.record_failure(false);
                Err(CapabilityError::Cancelled)
            }
            Attempt::Failed { is_timeout } => {
                guard.record_failure(is_timeout);
                Ok(Classification::fallback(
                    self.settings.capable_tier.clone(),
                    None,
                ))
            }
        }
    }

    fn attempted(&self, attempt: Attempt) -> Result<Classification, CapabilityError> {
        match attempt {
            Attempt::Forecast { route, cost } => Ok(self.classified(route, cost)),
            Attempt::Cancelled => Err(CapabilityError::Cancelled),
            Attempt::Failed { .. } => Ok(Classification::fallback(
                self.settings.capable_tier.clone(),
                None,
            )),
        }
    }

    fn classified(&self, route: Route, cost: Option<Decimal>) -> Classification {
        let tier = if route.meets_threshold {
            self.settings.efficient_tier.clone()
        } else {
            self.settings.capable_tier.clone()
        };
        Classification::capability(tier, route.forecast, cost)
    }

    // _classify_with_capability_llm plus its bounded await: a route, a cancellation, or a failure
    async fn attempt(&self, request: &CapabilityRequest<'_>) -> Attempt {
        let llm = &self.settings.llm;
        // a non-positive timeout is asyncio.wait_for's immediate TimeoutError, so the call never starts
        if llm.timeout.is_zero() {
            return Attempt::Failed { is_timeout: true };
        }
        let call = match self.prepare_call(request) {
            Ok(call) => call,
            Err(_error) => return Attempt::Failed { is_timeout: false },
        };
        let deadline = timeout(llm.timeout, self.completion.complete(&call)).await;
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
        match route(&self.settings.capability, reply.content.as_bytes()) {
            Ok(routed) => Attempt::Forecast {
                route: routed,
                cost: reply.cost,
            },
            Err(_error) => Attempt::Failed { is_timeout: false },
        }
    }

    fn prepare_call(
        &self,
        request: &CapabilityRequest<'_>,
    ) -> Result<CapabilityCall, CapabilityError> {
        let encrypted = request.encrypted_task.is_some();
        let asks = task_asks(request.prompt, request.messages, request.markers, encrypted)?;
        let images = image_parts(
            request.messages,
            ClassifierGate::CallsLlm,
            Some(&self.settings.llm.vision),
        )?;
        let messages = messages_for_call(&asks, &images, &self.settings.llm.system_prompt)?;
        capability_call(&CallRequest {
            kwargs: request.request_kwargs,
            model: &self.settings.llm.model,
            messages: &messages,
            response_format: self.settings.llm.response_format,
            max_output_tokens: self.settings.capability.max_output_tokens,
            reasoning_effort: self.settings.llm.reasoning_effort.as_deref(),
            encrypted_task: request.encrypted_task,
            timeout: self.settings.llm.timeout,
        })
    }
}

enum Attempt {
    Forecast { route: Route, cost: Option<Decimal> },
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
    const fn new(circuit: &'circuit ClassifierCircuit, permit: u64) -> Self {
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
