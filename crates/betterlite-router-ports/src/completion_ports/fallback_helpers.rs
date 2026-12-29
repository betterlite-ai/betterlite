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
use betterlite_router::model_group_info::row::configured_limits;
use betterlite_router::model_rate_limits::deployment::model;
use betterlite_router::retry_policy::eligibility::Availability;
use betterlite_router::router_core::candidates::without_blocked;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::headers::{self, Response};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_observations::counter::CounterSink as _;
use betterlite_router::router_observations::{keys::usage_keys, logged::request_facts};
use betterlite_router::routing_retries::attempt::{
    AttemptDispatch, AttemptFailure, AttemptRequest, ProviderFailure,
};
use betterlite_router::routing_retries::{headers::install_retry_headers, trail::RetryTrail};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, RouterError, RouterStream, SyncAnswer, SyncAttempt,
};
use rand::Rng;
use serde_json::Number;

use super::chains::ParsedChains;
use super::errors::{RETRY_SKIPPED, text};
use super::fallback_support::{fallback_error, provider_failure};
use crate::proxy_router::router::ProxyRouter;
use crate::router_caches::Callbacks;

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
    // Only the last retry can supply facts when the successor selects this hop.
    pub(super) pending: Arc<Mutex<Option<RouterError>>>,
    pub(super) router: Arc<ProxyRouter>,
    pub(super) services: Arc<dyn RouteServices>,
    pub(super) chains: Arc<ParsedChains>,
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
        let slot = &self.source.stash;
        let mut held = slot.lock().unwrap_or_else(PoisonError::into_inner);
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
            AttemptKind::Async(attempt) => attempt.call(attempts).await.map(Answer::Async),
            AttemptKind::Sync(attempt) => attempt.call(attempts).await.map(Answer::Sync),
        }
        .map_err(|error| {
            if self.retain_facts {
                let slot = &self.source.pending;
                let mut pending = slot.lock().unwrap_or_else(PoisonError::into_inner);
                *pending = Some(error.clone());
            }
            AttemptFailure::Provider(Box::new(provider_failure(error)))
        })?;
        let function = text(&self.hop.request, "original_function");
        if function == Some("_atext_completion")
            && let Answer::Async(AsyncAnswer::Stream(inner)) = answer
        {
            let routed = Routed(inner, request.trail.clone());
            return Ok(self.finish(Answer::Async(AsyncAnswer::Stream(Box::new(routed)))));
        }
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
            context_window_fallbacks: chains.context_window.as_ref().map(Vec::len),
            content_policy_fallbacks: chains.content_policy.as_ref().map(Vec::len),
            regular_fallbacks: chains.fallbacks.as_ref().map(Vec::len),
        })
    }
    fn mock_rate_limit(&mut self, _model_group: &str) -> Result<(), ErrorClass> {
        Ok(())
    }
}
// The retry engine receives only a marker for this stream.
struct Routed(Box<dyn RouterStream>, RetryTrail);
#[async_trait]
impl RouterStream for Routed {
    async fn next_chunk(&mut self) -> Result<Option<Json>, RouterError> {
        self.0.next_chunk().await
    }
    async fn close(&mut self) {
        self.0.close().await;
    }
    fn hidden_params(&self) -> RequestMap {
        let response = Response::Attributed(self.0.hidden_params());
        let Some(mut prepared) = headers::prepare_response(response) else {
            return RequestMap::new();
        };
        install_retry_headers(&mut prepared, &self.1);
        prepared.hidden_params()
    }
}
impl<T: ?Sized> Callbacks<T> {
    pub(crate) fn text_headers(&self, params: &RequestMap) -> RequestMap {
        let Some(mut response) = headers::prepare_response(Response::Stream) else {
            return RequestMap::new();
        };
        headers::apply_response_model_id(&mut response, Some(params));
        let route = (request_facts(params).model_group, self.source.current());
        if let (Some(group), Ok(router)) = route {
            let snapshot = router.catalog_snapshot();
            let extra = headers::ensure_additional_headers(&mut response);
            let key = "x-litellm-model-group".to_owned();
            extra.insert(key, Json::Text(group.to_owned()));
            let now = self.clock.now().to_utc();
            let rows = snapshot.models.iter();
            let mut limits = [("requests", 0_i64, 0_i64), ("tokens", 0_i64, 0_i64)];
            for row in rows.filter(|row| row.model_name == group) {
                let fields = (configured_limits(row), row.id(), model(row));
                let (Ok(rates), Some(id), Some(name)) = fields else {
                    continue;
                };
                let keys = usage_keys(id, name, now);
                let counts = [(rates.rpm, keys.rpm), (rates.tpm, keys.tpm)];
                for ((_, total, used), (limit, key)) in limits.iter_mut().zip(counts) {
                    *total = total.saturating_add(limit.unwrap_or(0));
                    *used = used.saturating_add(self.counters.read(&key).unwrap_or(0));
                }
            }
            for (name, total, used) in limits {
                if total > 0 {
                    let remaining = total.saturating_sub(used);
                    let count = |value: i64| Json::Number(Number::from(value));
                    extra.insert(format!("x-ratelimit-limit-{name}"), count(total));
                    extra.insert(format!("x-ratelimit-remaining-{name}"), count(remaining));
                }
            }
        }
        response.hidden_params()
    }
}
