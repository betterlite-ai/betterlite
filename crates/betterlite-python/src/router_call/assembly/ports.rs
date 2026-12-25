mod completion;
mod config;
mod generic;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::fallback_plans;
use betterlite_config::types::Config;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::BundledCatalog;
use betterlite_router::cooldown_policy::direct::SetCooldown;
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::retry_policy::policy::RetryPolicy;
use betterlite_router::router_compaction::armings::Armings;
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_observations::counter::CounterSink;
use betterlite_router::router_predicates::params::ParamSupport;
use betterlite_router::routing_timeouts::plan::RouterTimeouts;
use betterlite_router::static_eligibility::tokens::{TokenCounter, TokenLimits};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router_ports::call_ports::MessagesDispatcher;
use betterlite_router_ports::completion_ports::compaction::summary::RouterSummary;
use betterlite_router_ports::completion_ports::fallbacks::FallbacksConfig;
use betterlite_router_ports::completion_ports::routing::ToolCallViews;
use betterlite_router_ports::proxy_router::pre_call_inputs::{
    RouterParams, RouterTokenCounter, RouterTokenLimits,
};
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_router_ports::router_caches::reads::{CacheServices, CooldownReads};
use betterlite_router_ports::router_source::RouterSource;
use betterlite_sdk::call_wrapper::ports::WrapperClock;
use betterlite_sdk::call_wrapper::target::CallTarget;
use betterlite_sdk::router_completion::{RouterCompletion, RouterSettings};
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_tokenizer::count::runtime::runtime_counter;
use tokio::runtime::Handle;

use self::config::{fallbacks_config, plans_of, resolve_timeouts};
use super::super::settings::RouterConfig;
use super::{AssemblyInput, BuildError};
use crate::cache::convert::wall_clock;

pub(super) struct Wiring {
    pub(super) router: Arc<ProxyRouter>,
    pub(super) source: Arc<dyn RouterSource>,
    pub(super) config: Config,
    pub(super) settings: Arc<RouterSettings>,
    pub(super) client: ProxiedClient,
    pub(super) environment: BTreeMap<String, String>,
    pub(super) clock: Arc<dyn WrapperClock>,
    pub(super) runtime: Handle,
    pub(super) scheduler: Arc<RequestScheduler>,
    pub(super) plans: fallback_plans::Settings,
    pub(super) strategy: RoutingStrategy,
    pub(super) backing: Backing,
    pub(super) state: RouterState,
}

pub(super) struct Backing {
    services: Arc<dyn RouteServices>,
    timeouts: RouterTimeouts,
    fallbacks: Arc<FallbacksConfig>,
    counters: Arc<dyn CounterSink>,
    cooldown: Arc<dyn SetCooldown>,
}

pub(super) struct RouterState {
    params: Arc<dyn ParamSupport + Send + Sync>,
    limits: Arc<dyn TokenLimits + Send + Sync>,
    tokens: Arc<dyn TokenCounter + Send + Sync>,
    armings: Arc<Armings>,
    tool_calls: Arc<dyn ToolCallViews>,
    pub(super) summary: Arc<RouterSummary>,
}

pub(super) struct OneToolCache {
    cache: Arc<DualLocalCache>,
}

impl ToolCallViews for OneToolCache {
    #[cfg_attr(test, mutants::skip)]
    fn view(&self, _caller: Option<&UserAPIKeyAuth>) -> Arc<DualLocalCache> {
        Arc::clone(&self.cache)
    }
}

impl Wiring {
    #[cfg_attr(test, mutants::skip)]
    pub(super) fn build_completion(
        &self,
        target: Arc<dyn CallTarget>,
    ) -> Result<Arc<RouterCompletion>, BuildError> {
        completion::build(self, target)
    }

    #[cfg_attr(test, mutants::skip)]
    pub(super) fn build_generic(
        &self,
        completion: &RouterCompletion,
        dispatcher: Arc<dyn MessagesDispatcher>,
    ) -> Result<Arc<RouterGeneric>, BuildError> {
        generic::build(self, completion, dispatcher)
    }

    #[cfg_attr(test, mutants::skip)]
    pub(super) fn new(input: AssemblyInput) -> Result<Self, BuildError> {
        let AssemblyInput {
            config: parsed,
            client,
            caches,
            scheduler,
            clock,
            runtime,
        } = input;
        let RouterConfig {
            config,
            parts,
            settings,
            routing_strategy,
            retry_policy,
            environment,
        } = parsed;
        let router = Arc::new(
            ProxyRouter::build(parts).map_err(|source| BuildError::Router(Box::new(source)))?,
        );
        let source: Arc<dyn RouterSource> = Arc::new(Arc::clone(&router));
        let plans = plans_of(&config, &settings)?;
        let backing = backing_of(&config, retry_policy, &caches, &source, &scheduler)?;
        let state = router_state(&config, &client, &source)?;
        Ok(Self {
            router,
            source,
            config,
            settings: Arc::new(settings),
            client,
            environment,
            clock,
            runtime,
            scheduler,
            plans,
            strategy: routing_strategy,
            backing,
            state,
        })
    }
}

#[cfg_attr(test, mutants::skip)]
fn backing_of(
    config: &Config,
    retry_policy: Option<RetryPolicy>,
    caches: &RouterCaches,
    source: &Arc<dyn RouterSource>,
    scheduler: &Arc<RequestScheduler>,
) -> Result<Backing, BuildError> {
    let services: Arc<dyn RouteServices> = Arc::new(CacheServices {
        cooldowns: CooldownReads {
            service: Arc::clone(&caches.cooldowns),
        },
        source: Arc::clone(source),
        scheduler: Arc::clone(scheduler),
    });
    let timeouts = resolve_timeouts(&config.sections.routing_timeouts)?;
    let fallbacks = Arc::new(fallbacks_config(config, retry_policy, &services, timeouts));
    let counters: Arc<dyn CounterSink> = Arc::clone(&caches.counters);
    let cooldown: Arc<dyn SetCooldown> = Arc::clone(&caches.cooldowns);
    Ok(Backing {
        services,
        timeouts,
        fallbacks,
        counters,
        cooldown,
    })
}

#[cfg_attr(test, mutants::skip)]
fn router_state(
    config: &Config,
    client: &ProxiedClient,
    source: &Arc<dyn RouterSource>,
) -> Result<RouterState, BuildError> {
    let params: Arc<dyn ParamSupport + Send + Sync> = Arc::new(RouterParams {
        source: Arc::clone(source),
    });
    let limits: Arc<dyn TokenLimits + Send + Sync> = Arc::new(RouterTokenLimits {
        source: Arc::clone(source),
    });
    let client_handle = Arc::new(client.clone());
    let mut bundled = BundledCatalog::default();
    let catalog = bundled.get();
    let counted = runtime_counter(config, &client_handle, &catalog)
        .map_err(|source| BuildError::Counter(Box::new(source)))?;
    let tokens: Arc<dyn TokenCounter + Send + Sync> = Arc::new(RouterTokenCounter {
        counter: Arc::new(counted),
    });
    let armings =
        Armings::from_config(config).map_err(|source| BuildError::Armings(Box::new(source)))?;
    let cache = DualLocalCache::with_clock(Arc::new(wall_clock))
        .map_err(|source| BuildError::Redaction(Box::new(source)))?;
    let tool_calls: Arc<dyn ToolCallViews> = Arc::new(OneToolCache {
        cache: Arc::new(cache),
    });
    Ok(RouterState {
        params,
        limits,
        tokens,
        armings: Arc::new(armings),
        tool_calls,
        summary: Arc::new(RouterSummary::default()),
    })
}
