use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::messages_context_clear::error::ContextManagementError;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::engine::Walk;
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::{HopRequest, HopSource, request_integer};
use betterlite_router::fallback_attempts::metadata::{
    include_fallback_errors, model_group, request_metadata,
};
use betterlite_router::fallback_plans::groups::get_pre_routing_selection;
use betterlite_router::retry_policy::eligibility::Availability;
use betterlite_router::router_core::candidates::without_blocked;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::routing_retries::attempt::{
    AttemptDispatch, AttemptFailure, AttemptRequest, ProviderFailure,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_completion::ATTEMPTED_TARGETS;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, NoDeploymentFacts, RouterError, SyncAnswer, SyncAttempt,
};
use rand::Rng;

use super::chains::ParsedChains;
use super::errors::RETRY_SKIPPED;
use super::fallback_support::{fallback_error, provider_failure};
use crate::proxy_router::router::ProxyRouter;

// common_utils' arguments for a hop that already failed, read from the request before the walk takes it
pub(super) struct Resumed {
    pub(super) error: FallbackError,
    pub(super) group: Option<String>,
    pub(super) depth: i64,
    pub(super) max_fallbacks: i64,
    pub(super) include_fallback_errors: bool,
}

impl Resumed {
    pub(super) fn new(
        request: &RequestMap,
        failure: ErrorClass,
        max_fallbacks: i64,
    ) -> Result<Self, RouterError> {
        let integer = |key| request_integer(request, key).map_err(fallback_error);
        Ok(Self {
            error: FallbackError::Provider(Box::new(provider_failure(RouterError::from(failure)))),
            group: model_group(request).map_err(fallback_error)?,
            depth: integer("fallback_depth")?.unwrap_or(0_i64),
            max_fallbacks: integer("max_fallbacks")?.unwrap_or(max_fallbacks),
            include_fallback_errors: include_fallback_errors(request),
        })
    }
}

pub(super) enum AttemptKind {
    Async(Arc<dyn AsyncAttempt>),
    Sync(Arc<dyn SyncAttempt>),
}

pub(super) enum Answer {
    Async(AsyncAnswer),
    Sync(SyncAnswer),
}

// attempted_targets: the keys this request already walked, which the next hop's content-policy gate reads
pub(super) fn stamp_attempted(request: &mut RequestMap, walk: &Walk<'_, '_>, group: Option<&str>) {
    let mut keys = walk.state.attempted.keys.clone();
    let state = request_metadata(request);
    if let Some(failed) = get_pre_routing_selection(&state).or(group) {
        keys.insert(failed.to_owned());
    }
    let listed = keys.into_iter().map(Json::Text).collect();
    request.insert(String::from(ATTEMPTED_TARGETS), Json::List(listed));
}

pub(super) fn retain_failure(error: &mut FallbackError) -> FallbackError {
    // The engine needs the parent's class for events while the caller owns the original error.
    let event = FallbackError::Provider(Box::new(ProviderFailure {
        error: error.class(),
        deployment_id: None,
        deployment_num_retries: None,
        retry_after: None,
    }));
    mem::replace(error, event)
}

// What the walk drops from an attempt's error: the no-deployment facts, the provider's headers and the polyfill error.
pub(super) struct HeldFacts {
    no_deployment: Option<Box<NoDeploymentFacts>>,
    response_headers: Option<Box<ResponseHeaders>>,
    context: Option<Box<ContextManagementError>>,
}

// A walk and its successors share the snapshot taken before the first attempt.
pub(super) struct Source {
    pub(super) kind: AttemptKind,
    pub(super) snapshot: Arc<DeploymentCatalog>,
    pub(super) stash: Mutex<Option<Answer>>,
    // the walk keeps only an attempt's class and stamps its retry counts, so the facts it drops wait here by message for the error the walk returns
    pub(super) held: Option<Mutex<Vec<(String, HeldFacts)>>>,
    pub(super) router: Arc<ProxyRouter>,
    pub(super) services: Arc<dyn RouteServices>,
    pub(super) chains: Arc<ParsedChains>,
}

// Borrow the source for just this hop so the fallback future remains Send.
pub(super) struct Dispatch<'hop> {
    source: &'hop Source,
    hop: &'hop HopRequest,
}

impl Source {
    fn remember(&self, error: &RouterError) {
        if error.no_deployment.is_none()
            && error.response_headers.is_none()
            && error.context.is_none()
        {
            return;
        }
        let Some(recorded) = &self.held else {
            return;
        };
        if error.response_headers.is_some() {
            tracing::trace!(target: "retained_fallback_headers", "retained a fallback header copy");
        }
        let facts = HeldFacts {
            no_deployment: error.no_deployment.clone(),
            response_headers: error.response_headers.clone(),
            context: error.context.clone(),
        };
        recorded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((error.to_string(), facts));
    }

    // the latest attempt that failed with the returned error's message gives back what the walk dropped
    pub(super) fn with_held_facts(&self, mut error: RouterError) -> RouterError {
        let Some(recorded) = &self.held else {
            return error;
        };
        let held = recorded.lock().unwrap_or_else(PoisonError::into_inner);
        let message = error.to_string();
        let Some((_, facts)) = held
            .iter()
            .rfind(|(held_message, _)| *held_message == message)
        else {
            return error;
        };
        if let Some(no_deployment) = &facts.no_deployment {
            error.no_deployment = Some(no_deployment.clone());
        }
        if let Some(headers) = &facts.response_headers {
            error.response_headers = Some(headers.clone());
        }
        if let Some(context) = &facts.context {
            error.context = Some(context.clone());
        }
        error
    }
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
    fn finish(&self, mut answer: Answer) -> Response {
        let marker = match &mut answer {
            Answer::Async(AsyncAnswer::Response(body))
            | Answer::Sync(SyncAnswer::Response(body)) => {
                if let Json::Object(fields) = body.as_mut() {
                    return Response::Object(mem::take(fields));
                }
                Response::Opaque
            }
            Answer::Async(AsyncAnswer::Stream(_)) | Answer::Sync(SyncAnswer::Stream(_)) => {
                Response::Stream
            }
        };
        // The engine carries only a marker for streams and opaque answers, so keep the original for the caller.
        let mut held = self
            .source
            .stash
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *held = Some(answer);
        marker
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
        let answer = match &self.source.kind {
            AttemptKind::Async(attempt) => attempt.call(attempts).await.map(Answer::Async),
            AttemptKind::Sync(attempt) => attempt.call(attempts).await.map(Answer::Sync),
        }
        .map_err(|error| {
            self.source.remember(&error);
            AttemptFailure::Provider(Box::new(provider_failure(error)))
        })?;
        Ok(self.finish(answer))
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
