use super::stream_codec::Live;
use opentelemetry::{Context, context::FutureExt as _};
use std::mem;
use std::ops::Deref;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::{HopRequest, HopSource, request_integer};
use betterlite_router::fallback_attempts::metadata::{include_fallback_errors, model_group};
use betterlite_router::retry_policy::eligibility::Availability;
use betterlite_router::router_core::candidates::without_blocked;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::routing_retries::attempt::{
    AttemptDispatch, AttemptFailure, AttemptRequest, ProviderFailure,
};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::HookStamps;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, RetryFailure, RouterError, SyncAnswer, SyncAttempt,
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

// A walk and its successors share the snapshot taken before the first attempt.
pub(super) struct Source {
    pub(super) kind: AttemptKind,
    pub(super) snapshot: Arc<DeploymentCatalog>,
    pub(super) stash: Mutex<Option<Answer>>,
    pub(super) pending: Arc<Mutex<Pending>>,
    pub(super) router: Arc<ProxyRouter>,
    pub(super) services: Arc<dyn RouteServices>,
    pub(super) chains: Arc<ParsedChains>,
}

// Only the last retry can supply facts when the successor selects this hop; the last stamps any attempt left are the hop's.
#[derive(Default)]
pub(super) struct Pending {
    pub(super) error: Option<RouterError>,
    pub(super) stamps: HookStamps,
}

pub(super) struct Dispatch<'hop, Shared> {
    source: Shared,
    hop: &'hop HopRequest,
    retain_facts: bool,
}

impl HopSource for Source {
    type Dispatch<'hop> = Dispatch<'hop, &'hop Self>;

    fn dispatch<'hop>(&'hop mut self, hop: &'hop HopRequest) -> Self::Dispatch<'hop> {
        Dispatch {
            source: self,
            hop,
            retain_facts: true,
        }
    }

    fn model_group_size(&self, model_group: &str) -> usize {
        let direct = WalkSource {
            source: self,
            retain_facts: true,
        };
        direct.model_group_size(model_group)
    }
}

pub(super) struct WalkSource<Shared> {
    pub(super) source: Shared,
    pub(super) retain_facts: bool,
}

impl<Shared> HopSource for WalkSource<Shared>
where
    Shared: Deref<Target = Source> + Clone + Send + Sync,
{
    type Dispatch<'hop>
        = Dispatch<'hop, Shared>
    where
        Self: 'hop;

    fn dispatch<'hop>(&'hop mut self, hop: &'hop HopRequest) -> Self::Dispatch<'hop> {
        Dispatch {
            source: self.source.clone(),
            hop,
            retain_facts: self.retain_facts,
        }
    }

    fn model_group_size(&self, model_group: &str) -> usize {
        self.source
            .snapshot
            .name_index
            .get(model_group)
            .map_or(0, Vec::len)
    }
}

impl<Shared> Dispatch<'_, Shared>
where
    Shared: Deref<Target = Source>,
{
    fn retry_failure(&self, failure: RetryFailure) -> AttemptFailure {
        let error = *failure.error;
        let mut pending = self
            .source
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let stamps = failure.pre_routing;
        pending.stamps.selection = stamps.selection.or_else(|| pending.stamps.selection.take());
        pending.stamps.model_group = stamps
            .model_group
            .or_else(|| pending.stamps.model_group.take());
        if self.retain_facts {
            pending.error = Some(error.clone());
        }
        drop(pending);
        // The retry engine has one ID slot, so pending preserves the provider stamp.
        let mut provider = provider_failure(error);
        if let Some(skip) = failure.retry_skip_deployment_id {
            provider.deployment_id = Some(skip);
        }
        AttemptFailure::Provider(Box::new(provider))
    }

    fn finish(&self, mut answer: Answer) -> Response {
        let marker = match &mut answer {
            Answer::Async(AsyncAnswer::Response(body))
            | Answer::Sync(SyncAnswer::Response(body)) => {
                if let Json::Object(fields) = body.as_mut() {
                    return Response::Object(mem::take(fields));
                }
                Response::Opaque
            }
            Answer::Async(AsyncAnswer::Stream(stream)) => {
                Response::Attributed(stream.hidden_params())
            }
            Answer::Sync(SyncAnswer::Stream(_)) => Response::Stream,
        };
        // The engine can stamp the metadata while the walk retains the live iterator.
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
impl<Shared> AttemptDispatch for Dispatch<'_, Shared>
where
    Shared: Deref<Target = Source> + Clone + Send + Sync,
{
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
            AttemptKind::Async(attempt) => attempt
                .call_for_retry(attempts)
                .with_context(Context::current_with_value(Live::default()))
                .await
                .map(Answer::Async),
            AttemptKind::Sync(attempt) => attempt
                .call(attempts)
                .await
                .map(Answer::Sync)
                .map_err(RetryFailure::from),
        }
        .map_err(|failure| self.retry_failure(failure))?;
        Ok(self.finish(answer))
    }

    // _async_get_healthy_deployments, whose lookup failure leaves no deployments, then the three chains as given
    async fn availability(&mut self) -> Result<Availability, RoutingError> {
        let source = self.source.clone();
        let group = Some(self.hop.model_group.as_str());
        let all = source
            .router
            .catalog_queries(&source.snapshot, &source.router.indexes_snapshot())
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
            context_window_fallbacks: chains.context_window.as_deref().map(<[_]>::len),
            content_policy_fallbacks: chains.content_policy.as_deref().map(<[_]>::len),
            regular_fallbacks: chains.fallbacks.as_deref().map(<[_]>::len),
        })
    }

    fn mock_rate_limit(&mut self, _model_group: &str) -> Result<(), ErrorClass> {
        Ok(())
    }
}
