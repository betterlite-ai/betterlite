pub mod attempts;
pub mod generic_attempts;
pub mod reads;
pub mod scheduler;

mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_stream_primitives::decode::JsonShape;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_router::cooldown_decisions::config::{
    CooldownDecisionError, cooldown_policy, cooldown_settings,
};
use betterlite_router::cooldown_policy::counter::AllowedFailsStore;
use betterlite_router::cooldown_policy::service::CooldownPolicyService;
use betterlite_router::cooldown_state::cooldown::CooldownCache;
use betterlite_router::cooldown_state::store::StoreCooldowns;
use betterlite_router::router_predicates::params::{ParamSupport as _, ResolvedProvider};
use betterlite_router::routing_state::Settings as CounterSettings;
use betterlite_router::routing_state::counter::RouterCounters;
use betterlite_router::routing_state::metadata::COUNTED_TOKENS_KEY;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::routing_value_store::{Clock, RoutingValueStore, StoreError, local_store};
use betterlite_sdk::call_setup::{RequestMap, correlation::CallOutcome};
use betterlite_sdk::call_wrapper::error::CallError;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_call_types::ports::Executor;
use betterlite_sdk::router_passthrough::ALLM_PASSTHROUGH_ROUTE;
use chrono::{DateTime, FixedOffset};

use self::attempts::{AttemptLeg, DeploymentCallbacks, total_tokens};
use self::generic_attempts::ExecutorCallbacks;
use crate::proxy_router::pre_call_inputs::RouterParams;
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
                let wrapped = Self::new(Arc::clone(inner), source, caches, clock, leg(name));
                let outer: Executor = Arc::new(wrapped);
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

impl<T: ?Sized> Callbacks<T> {
    #[must_use]
    pub fn new(
        inner: Arc<T>,
        source: &Arc<dyn RouterSource>,
        caches: &RouterCaches,
        clock: &Arc<dyn WrapperClock>,
        leg: AttemptLeg,
    ) -> Self {
        Self {
            inner,
            source: Arc::clone(source),
            cooldowns: Arc::clone(&caches.cooldowns),
            counters: Arc::clone(&caches.counters),
            clock: Arc::clone(clock),
            leg,
        }
    }

    fn begin(&self, call_type: &str, request: &RequestMap) -> Attempt {
        let params = callback_params(request);
        Attempt {
            source: Arc::clone(&self.source),
            cooldowns: Arc::clone(&self.cooldowns),
            counters: Arc::clone(&self.counters),
            clock: Arc::clone(&self.clock),
            leg: self.leg,
            call_type: call_type.to_owned(),
            provider: response_provider(&self.source, call_type, request),
            params,
            start: self.clock.now(),
        }
    }

    fn stamped(&self, name: &str, request: &RequestMap) -> Attempt {
        let mut call = self.begin(name, request);
        // Keep both channels for token credits and cost polls, but route by the group's internal stamp.
        let Some(Json::Object(internal)) = call.params.get("litellm_metadata") else {
            return call;
        };
        if internal.contains_key("model_group") {
            let stamp = internal.clone();
            let entry = call.params.entry("metadata".to_owned());
            let bucket = entry.or_insert_with(|| Json::Object(RequestMap::new()));
            if let Json::Object(fields) = bucket {
                fields.extend(stamp);
            }
        }
        call
    }

    #[must_use]
    pub fn observe_passthrough(&self, params: &RequestMap, result: SuccessResult) -> SuccessResult {
        if matches!(result, SuccessResult::Other(Json::Null)) {
            return result;
        }
        let attempt = self.stamped(ALLM_PASSTHROUGH_ROUTE, params);
        attempt.success(total_tokens(result.response()));
        result
    }
}

const METADATA_FIELDS: &[&str] = &[
    "model_group",
    "deployment",
    "internal_call_origin",
    COUNTED_TOKENS_KEY,
];

fn callback_params(request: &RequestMap) -> RequestMap {
    let mut params = RequestMap::new();
    for key in ["model_info", "metadata", "litellm_metadata"] {
        let Some(Json::Object(fields)) = request.get(key) else {
            continue;
        };
        let names: &[&str] = if key == "model_info" {
            &["id"]
        } else {
            METADATA_FIELDS
        };
        let mut facts = RequestMap::new();
        for &name in names {
            let Some(value) = fields.get(name) else {
                continue;
            };
            let bounded = matches!(value, Json::Text(text) if text.len() <= ApiLimits::default().max_json_bytes)
                || matches!(value, Json::Number(count) if count.as_i64().is_some());
            let kept = if bounded { value.clone() } else { Json::Null };
            facts.insert(name.to_owned(), kept);
        }
        params.insert(key.to_owned(), Json::Object(facts));
    }
    for key in ["timeout", "client_side_timeout"] {
        if let Some(value @ (Json::Bool(_) | Json::Number(_))) = request.get(key) {
            params.insert(key.to_owned(), value.clone());
        }
    }
    params
}

fn response_provider(
    source: &Arc<dyn RouterSource>,
    name: &str,
    request: &RequestMap,
) -> Option<ResolvedProvider> {
    if !matches!(name, "responses" | "aresponses") {
        return None;
    }
    let model = request.get("model")?.optional_str()?;
    let provider = request
        .get("custom_llm_provider")
        .and_then(JsonShape::optional_str);
    RouterParams {
        source: Arc::clone(source),
    }
    .resolve_provider(model, provider)
}

type TargetResponse = Result<CallOutcome, CallError>;

#[async_trait]
impl CallTarget for DeploymentCallbacks {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn call(&self, request: RequestMap, logging: Option<&LoggingHandle>) -> TargetResponse {
        let attempt = self.begin(self.name(), &request);
        observe(attempt, self.inner.call(request, logging)).await
    }

    async fn retry(&self, request: RequestMap, logging: Option<&LoggingHandle>) -> TargetResponse {
        let attempt = self.begin(self.name(), &request);
        observe(attempt, self.inner.retry(request, logging)).await
    }
}

async fn observe<F>(call: Attempt, pending: F) -> TargetResponse
where
    F: Future<Output = TargetResponse> + Send,
{
    let result = pending.await;
    match &result {
        Ok(CallOutcome::Response(body) | CallOutcome::ResponsesStream(body)) => {
            call.success(total_tokens(body));
        }
        Ok(CallOutcome::ChatStream(stream)) => {
            call.success(total_tokens(&stream.model_response));
        }
        Err(error) => {
            call.failure(&error.class, error.response_headers.as_deref())
                .await;
        }
    }
    result
}
