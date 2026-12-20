use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::hops::{HopRequest, HopSource};
use betterlite_router::retry_policy::eligibility::Availability;
use betterlite_router::router_core::candidates::without_blocked;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::routing_retries::attempt::{
    AttemptDispatch, AttemptFailure, AttemptRequest,
};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, SyncAnswer, SyncAttempt,
};
use rand::Rng;

use super::chains::ParsedChains;
use super::errors::RETRY_SKIPPED;
use super::fallback_support::provider_failure;
use crate::proxy_router::router::ProxyRouter;

#[derive(Clone)]
pub(super) enum AttemptKind {
    Async(Arc<dyn AsyncAttempt>),
    Sync(Arc<dyn SyncAttempt>),
}

pub(super) enum Answer {
    Async(AsyncAnswer),
    Sync(SyncAnswer),
}

// A walk and its successors share the snapshot taken before the first attempt.
pub(super) struct Source {
    pub(super) kind: AttemptKind,
    pub(super) snapshot: Arc<DeploymentCatalog>,
    pub(super) stash: Mutex<Option<Answer>>,
    pub(super) router: Arc<ProxyRouter>,
    pub(super) services: Arc<dyn RouteServices>,
    pub(super) chains: Arc<ParsedChains>,
}

// Borrow the source for just this hop so the fallback future remains Send.
pub(super) struct Dispatch<'hop> {
    source: &'hop Source,
    hop: &'hop HopRequest,
}

impl HopSource for Source {
    type Dispatch<'hop> = Dispatch<'hop>;

    fn dispatch<'hop>(&'hop mut self, hop: &'hop HopRequest) -> Self::Dispatch<'hop> {
        Dispatch { source: self, hop }
    }

    fn model_group_size(&self, model_group: &str) -> usize {
        self.snapshot
            .name_index
            .get(model_group)
            .map_or(0, Vec::len)
    }
}

impl Dispatch<'_> {
    fn finish(&self, answer: Answer) -> Result<Response, AttemptFailure> {
        let fields = match &answer {
            Answer::Async(AsyncAnswer::Response(body)) => object_fields(body),
            Answer::Async(AsyncAnswer::Stream(_)) => None,
            Answer::Sync(SyncAnswer::Response(body)) => object_fields(body),
            Answer::Sync(SyncAnswer::Stream(_)) => None,
        };
        if let Some(fields) = fields {
            return Ok(Response::Object(fields));
        }
        // The engine carries only a marker for streams and opaque answers, so keep the original for the caller.
        let streaming = matches!(
            &answer,
            Answer::Async(AsyncAnswer::Stream(_)) | Answer::Sync(SyncAnswer::Stream(_))
        );
        let mut held = self
            .source
            .stash
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *held = Some(answer);
        if streaming {
            Ok(Response::Stream)
        } else {
            Ok(Response::Opaque)
        }
    }
}

#[async_trait]
impl AttemptDispatch for Dispatch<'_> {
    type Response = Response;

    async fn attempt<R>(
        &mut self,
        request: AttemptRequest<'_>,
        _random: &mut R,
    ) -> Result<Response, AttemptFailure>
    where
        R: Rng + Send,
    {
        let mut attempts = self.hop.request.clone();
        if request.skipped_deployment_ids.is_empty() {
            attempts.shift_remove(RETRY_SKIPPED);
        } else {
            let skipped = request
                .skipped_deployment_ids
                .iter()
                .cloned()
                .map(Json::Text)
                .collect();
            attempts.insert(RETRY_SKIPPED.to_owned(), Json::List(skipped));
        }
        match &self.source.kind {
            AttemptKind::Async(attempt) => match attempt.call(attempts).await {
                Ok(answer) => self.finish(Answer::Async(answer)),
                Err(error) => Err(AttemptFailure::Provider(Box::new(provider_failure(error)))),
            },
            AttemptKind::Sync(attempt) => match attempt.call(attempts).await {
                Ok(answer) => self.finish(Answer::Sync(answer)),
                Err(error) => Err(AttemptFailure::Provider(Box::new(provider_failure(error)))),
            },
        }
    }

    // _async_get_healthy_deployments, whose lookup failure leaves no deployments, then the three chains as given
    async fn availability(&mut self) -> Result<Availability, RoutingError> {
        let source = self.source;
        let group = Some(self.hop.model_group.as_str());
        let all = source
            .router
            .catalog_queries(&source.snapshot)
            .lookup
            .get_model_list(group, None)
            .unwrap_or_default();
        let all_deployments = all.len();
        let ids: Vec<String> = without_blocked(all)
            .iter()
            .filter_map(DeploymentSpec::id)
            .map(str::to_owned)
            .collect();
        let cooling = source.services.cooling_deployments(&ids).await;
        let healthy = ids.iter().filter(|id| !cooling.contains(*id)).count();
        let chains = &source.chains;
        Ok(Availability {
            healthy_deployments: healthy,
            all_deployments,
            context_window_fallbacks: chains.context_window.as_ref().map(Vec::len),
            content_policy_fallbacks: chains.content_policy.as_ref().map(Vec::len),
            regular_fallbacks: chains.fallbacks.as_ref().map(Vec::len),
        })
    }

    fn mock_rate_limit(&mut self, _model_group: &str) -> Result<(), ErrorClass> {
        Ok(())
    }
}

fn object_fields(body: &Json) -> Option<JsonObject> {
    if let Json::Object(fields) = body {
        Some(fields.clone())
    } else {
        None
    }
}
