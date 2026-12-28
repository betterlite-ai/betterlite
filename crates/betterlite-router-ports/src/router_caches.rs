pub mod attempts;
pub mod generic_attempts;
pub mod reads;
pub mod scheduler;

mod tests;

use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_error::error::ErrorClass;
use betterlite_router::cooldown_decisions::config::{
    CooldownDecisionError, cooldown_policy, cooldown_settings,
};
use betterlite_router::cooldown_policy::counter::AllowedFailsStore;
use betterlite_router::cooldown_policy::failed_call::{FailedCall, retry_after_delay};
use betterlite_router::cooldown_policy::service::{
    CooldownAttempt, CooldownPolicyService, CooldownSource,
};
use betterlite_router::cooldown_state::cooldown::CooldownCache;
use betterlite_router::cooldown_state::store::StoreCooldowns;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::router_observations::{
    RouterObservations,
    failure::on_async_failure,
    logged::{counted_tokens, deployment_usage, failure_event, request_facts},
    success::{ObservationMetadata, SuccessEvent, on_success},
    usage::DeploymentUsage,
};
use betterlite_router::router_predicates::params::ResolvedProvider;
use betterlite_router::routing_state::Settings as CounterSettings;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::{Clock, RoutingValueStore, StoreError, local_store};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use betterlite_sdk::router_call_types::ports::Executor;
use chrono::{DateTime, FixedOffset};

use self::attempts::{AttemptLeg, callback_params, response_provider};
use self::generic_attempts::ExecutorCallbacks;
use crate::proxy_router::{deployment_info::deployment_model_info, router::ProxyRouter};
use crate::router_source::RouterSource;

#[derive(Debug, thiserror::Error)]
pub enum RouterCachesError {
    #[error("the local routing store could not be built: {0}")]
    Store(#[from] StoreError),
    #[error("the cooldown policy could not be built: {0}")]
    Policy(#[from] CooldownDecisionError),
}

// Router.cache, the dual cache over the router's Redis or memory alone, with the counters and the cooldown service over it
#[derive(Clone)]
pub struct RouterCaches {
    pub local: Arc<RoutingValueStore>,
    pub counters: Arc<RouterCounters<RoutingStateStore>>,
    pub cooldowns: Arc<CooldownPolicyService<RoutingStateStore>>,
}

impl RouterCaches {
    pub fn new(
        config: &Config,
        remote: Option<Arc<RoutingStateStore>>,
        clock: Clock,
    ) -> Result<Self, RouterCachesError> {
        let sections = &config.sections;
        let local = Arc::new(local_store(&sections.local_ttl_cache, Arc::clone(&clock))?);
        let counters = Arc::new(RouterCounters::new(
            CounterSettings {
                sync_interval: None,
                default_sync_interval: sections.routing_state.default_sync_interval,
                should_batch_redis_writes: remote.is_some(),
            },
            Arc::clone(&local),
            remote.clone(),
        ));
        let policy = cooldown_policy(&sections.cooldown_decisions)?;
        let settings = cooldown_settings(&sections.cooldown_state, policy.cooldown_time.0);
        let stores = Arc::new(StoreCooldowns {
            store: remote.clone(),
        });
        let cache = CooldownCache::new(&settings, stores, clock);
        let cooldowns = Arc::new(CooldownPolicyService::new(
            policy,
            cache,
            Arc::clone(&counters),
            AllowedFailsStore {
                local: Arc::clone(&local),
                remote,
            },
            Vec::new(),
        ));
        Ok(Self {
            local,
            counters,
            cooldowns,
        })
    }
}

pub struct Callbacks<T: ?Sized> {
    pub inner: Arc<T>,
    pub source: Arc<dyn RouterSource>,
    pub cooldowns: Arc<CooldownPolicyService<RoutingStateStore>>,
    pub counters: Arc<RouterCounters<RoutingStateStore>>,
    pub clock: Arc<dyn WrapperClock>,
    pub leg: AttemptLeg,
}

impl ExecutorCallbacks {
    #[must_use]
    pub fn wrap(
        entries: &[(String, Executor)],
        source: &Arc<dyn RouterSource>,
        caches: &RouterCaches,
        clock: &Arc<dyn WrapperClock>,
        leg: fn(&str) -> AttemptLeg,
    ) -> Vec<(String, Executor)> {
        entries
            .iter()
            .map(|(name, inner)| {
                let outer: Executor = Arc::new(Self {
                    inner: Arc::clone(inner),
                    source: Arc::clone(source),
                    cooldowns: Arc::clone(&caches.cooldowns),
                    counters: Arc::clone(&caches.counters),
                    clock: Arc::clone(clock),
                    leg: leg(name),
                });
                (name.clone(), outer)
            })
            .collect()
    }
}

// The cache handles and routing facts for one provider attempt. No catalog guard crosses an await.
struct Attempt {
    source: Arc<dyn RouterSource>,
    cooldowns: Arc<CooldownPolicyService<RoutingStateStore>>,
    counters: Arc<RouterCounters<RoutingStateStore>>,
    clock: Arc<dyn WrapperClock>,
    leg: AttemptLeg,
    call_type: String,
    params: RequestMap,
    provider: Option<ResolvedProvider>,
    start: DateTime<FixedOffset>,
}

impl Attempt {
    fn begin<T>(callbacks: &Callbacks<T>, call_type: &str, request: &RequestMap) -> Self
    where
        T: ?Sized,
    {
        let params = callback_params(request);
        Self {
            source: Arc::clone(&callbacks.source),
            cooldowns: Arc::clone(&callbacks.cooldowns),
            counters: Arc::clone(&callbacks.counters),
            clock: Arc::clone(&callbacks.clock),
            leg: callbacks.leg,
            call_type: call_type.to_owned(),
            provider: response_provider(&callbacks.source, call_type, request),
            params,
            start: callbacks.clock.now(),
        }
    }

    async fn failure(&self, class: &ErrorClass, headers: Option<&ResponseHeaders>) {
        let end = self.clock.now();
        let Ok(router) = self.source.current() else {
            return;
        };
        let Some(mut failed) = FailedCall::from_attempt(&self.params, class, self.start, end)
        else {
            return;
        };
        if let Some(held) = headers {
            failed.header_retry_after = Some(retry_after_delay(
                held.get("retry-after"),
                end.timestamp_millis(),
            ));
        }
        self.cool(&router, &failed).await;
        if self.leg == AttemptLeg::Async {
            let observations = RouterObservations {
                counters: self.counters.as_ref(),
            };
            let event = failure_event(&self.call_type, request_facts(&self.params));
            if let Err(source) = on_async_failure(&observations, &event, end.to_utc()) {
                tracing::error!(%source, "failed to record the deployment request count");
            }
        }
    }

    async fn cool(&self, router: &ProxyRouter, failed: &FailedCall) {
        let attempt = CooldownAttempt {
            deployment_id: &failed.deployment_id,
            failure: &failed.failure,
            exception: &failed.exception,
            header_retry_after: failed.header_retry_after,
            requested_model_group: failed.requested_model_group.as_deref(),
        };
        // The retry must see the write, but the catalog lookup cannot cross the await.
        let pending = {
            let catalog = router.catalog_snapshot();
            let lookup = router.catalog_queries(&catalog).lookup;
            self.cooldowns
                .cool_deployment(&lookup, CooldownSource::Callback(&attempt))
        };
        if let Err(error) = Box::pin(pending).await {
            tracing::error!(%error, "failed to apply the deployment cooldown");
        }
    }

    fn success(&self, tokens: i64) {
        let now = self.clock.now().to_utc();
        let Ok(router) = self.source.current() else {
            return;
        };
        let request = request_facts(&self.params);
        let (Some(id), Some(group)) = (request.deployment_id, request.model_group) else {
            return;
        };
        if self.leg == AttemptLeg::Sync {
            self.sync_success(id);
            return;
        }
        let catalog = router.catalog_snapshot();
        let lookup = router.catalog_queries(&catalog).lookup;
        let deployment = match lookup.get_deployment(id) {
            Ok(Some(found)) => usage_limits(&router, found, group),
            Ok(None) => return,
            Err(error) => {
                tracing::debug!(%error, "could not read the successful deployment");
                return;
            }
        };
        let event = SuccessEvent {
            call_type: Some(&self.call_type),
            total_tokens: Some(tokens),
            request,
            deployment: Some(&deployment),
        };
        let metadata = ObservationMetadata {
            counted_tokens: counted_tokens(&self.params),
        };
        let observations = RouterObservations {
            counters: self.counters.as_ref(),
        };
        let _key = on_success(&observations, &event, &metadata, now);
    }

    fn sync_success(&self, id: &str) {
        let name = self.call_type.as_str();
        if matches!(name, "retrieve_batch" | "aretrieve_batch") {
            return;
        }
        if let Err(error) = self.counters.increment_successes_for_minute(id) {
            tracing::debug!(%error, "failed to count the successful deployment attempt");
        }
    }
}

fn usage_limits(router: &ProxyRouter, found: &DeploymentSpec, group: &str) -> DeploymentUsage {
    match deployment_model_info(router, found, group) {
        Ok(Some(info)) => deployment_usage(found, &info),
        Ok(None) => deployment_usage(found, &found.model_info),
        Err(error) => {
            // The minute success still counts when model info cannot supply the usage limits.
            tracing::debug!(%error, "could not read the successful deployment's model info");
            DeploymentUsage::default()
        }
    }
}
