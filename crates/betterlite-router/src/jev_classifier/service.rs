use std::sync::Arc;

use betterlite_models::reload::CatalogInput;
use betterlite_models::source::CatalogStore;
use tokio::time::timeout;

use crate::classifier_context::payload::{ContextRequest, build_context};
use crate::complexity_scoring::classify::Scorer;
use crate::llm_classifier::circuit::{ClassifierCircuit, PermitGuard};
use crate::llm_classifier::error::ClassifierError;
use crate::llm_classifier::outcome::CIRCUIT_OPEN_SIGNAL;
use crate::llm_classifier::service::{ClassifierRequest, FallbackSource};
use crate::tier_definitions::checks::ClassifierFallback;
use crate::tier_definitions::model::TierSet;

use super::dispatch::{dispatch, http_call};
use super::failure::fallback;
use super::settings::{Settings, Transport};
use super::transport::{JevCall, JevDispatch, JevHttpCall, JevTransport};
use super::verdict::{JevClassification, criteria, evaluate};
use super::wire::build_jev_request;

pub struct JevServiceDeps<Source = CatalogStore> {
    pub transport: Arc<dyn JevTransport>,
    pub scorer: Scorer,
    pub catalog: Arc<Source>,
    pub observer: Option<Arc<dyn super::logging::JevResponseObserver>>,
    pub clock: Arc<dyn Fn() -> f64 + Send + Sync>,
}

// one router's JEV path: the settings, the local scorer its fallback uses, and the timeout breaker
pub struct JevClassifierService {
    pub(super) settings: Settings,
    pub(super) transport: Arc<dyn JevTransport>,
    pub(super) scorer: Scorer,
    pub(super) model_cost: Arc<CatalogStore>,
    pub(super) observer: Option<Arc<dyn super::logging::JevResponseObserver>>,
    pub(super) circuit: Option<ClassifierCircuit>,
}

impl JevClassifierService {
    #[must_use]
    pub fn new<Source>(settings: Settings, deps: JevServiceDeps<Source>) -> Self
    where
        Source: CatalogInput,
    {
        let circuit = settings
            .circuit_cooldown_seconds
            .map(|cooldown| ClassifierCircuit::new(cooldown, deps.clock));
        Self {
            settings,
            transport: deps.transport,
            scorer: deps.scorer,
            model_cost: deps.catalog.into_store(),
            observer: deps.observer,
            circuit,
        }
    }

    // _jev_classifier_outcome: encrypted-task and circuit gates, then the bounded call, then the fallback
    pub async fn classify(
        &self,
        request: &ClassifierRequest<'_>,
    ) -> Result<JevClassification, ClassifierError> {
        if request.encrypted_task.is_some() {
            return fallback(self, request, None);
        }
        let Some(circuit) = self.circuit.as_ref() else {
            return match self.attempt(request).await {
                Attempt::Verdict(classification) => Ok(*classification),
                Attempt::TimedOut | Attempt::Failed => fallback(self, request, None),
            };
        };
        let Some(permit) = circuit.acquire_permit() else {
            return fallback(self, request, Some(CIRCUIT_OPEN_SIGNAL));
        };
        let mut guard = PermitGuard::new(circuit, permit);
        match self.attempt(request).await {
            Attempt::Verdict(classification) => {
                guard.record_success();
                Ok(*classification)
            }
            Attempt::TimedOut => {
                guard.record_failure(true);
                fallback(self, request, None)
            }
            Attempt::Failed => {
                guard.record_failure(false);
                fallback(self, request, None)
            }
        }
    }

    // the verdict, or asyncio.wait_for's timeout measured over the whole client call
    async fn attempt(&self, request: &ClassifierRequest<'_>) -> Attempt {
        let Some(call) = self.outbound(request) else {
            return Attempt::Failed;
        };
        match timeout(self.settings.timeout, evaluate(self, &call, request)).await {
            Err(_elapsed) => Attempt::TimedOut,
            Ok(attempt) => attempt,
        }
    }

    // build_jev_request plus the branch's client arguments, both from the parent request alone
    fn outbound(&self, request: &ClassifierRequest<'_>) -> Option<Outbound> {
        let context = build_context(&ContextRequest {
            prompt: request.prompt,
            system_prompt: request.system_prompt,
            request_kwargs: request.request_kwargs,
            messages: request.messages,
            markers: request.markers,
            encrypted_task: request.encrypted_task.is_some(),
            settings: &self.settings.context,
            gate: self.settings.gate,
            vision: Some(&self.settings.vision),
        })
        .ok()?;
        let body = build_jev_request(
            &context.user_payload,
            None,
            &self.settings.model,
            &self.settings.instructions,
            criteria(&self.settings.tier_set),
        );
        match &self.settings.transport {
            Transport::Deployment { deployment_name } => Some(Outbound::Decisions(Box::new(
                dispatch(request, &body, deployment_name, self.settings.timeout).ok()?,
            ))),
            Transport::Http { api_base, api_key } => Some(Outbound::Http(Box::new(
                http_call(api_base, api_key, &body, self.settings.timeout).ok()?,
            ))),
        }
    }
}

// the call one branch sends; the borrow keeps the transport's argument borrowing the branch's data
pub(super) enum Outbound {
    Decisions(Box<JevDispatch>),
    Http(Box<JevHttpCall>),
}

impl Outbound {
    pub(super) fn borrow(&self) -> JevCall<'_> {
        match self {
            Self::Decisions(dispatch) => JevCall::Decisions(dispatch),
            Self::Http(call) => JevCall::Http(call),
        }
    }
}

// one bounded call's result: the verdict, a timeout the breaker records, or any other failure
pub(super) enum Attempt {
    Verdict(Box<JevClassification>),
    TimedOut,
    Failed,
}

impl FallbackSource for JevClassifierService {
    fn fallback_settings(&self) -> (&TierSet, ClassifierFallback) {
        (&self.settings.tier_set, self.settings.classifier_fallback)
    }

    fn local_scorer(&self) -> &Scorer {
        &self.scorer
    }
}
