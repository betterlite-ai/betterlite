use chrono::DateTime;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime};

use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_config::types::Config;
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::cooldown_policy::direct::SetCooldown;
use betterlite_router::deployment_clients::clients::{CachedClients, ClientClock};
use betterlite_router::fallback_attempts::hops::{FallbackAccessCheck, FallbackBudgetCheck};
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::router_compaction::armings::Armings;
use betterlite_router::router_core::pipeline::pre_routing::PreRoutingHook;
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_predicates::params::ParamSupport;
use betterlite_router::static_eligibility::optional::DeploymentPreCallCheck;
use betterlite_router::static_eligibility::tokens::{TokenCounter, TokenLimits};
use betterlite_router_ports::completion_ports::clients::ClientsConfig;
use betterlite_router_ports::completion_ports::compaction::CompactionAdapter;
use betterlite_router_ports::completion_ports::compaction::summary::RouterSummary;
use betterlite_router_ports::completion_ports::fallbacks::FallbacksConfig;
use betterlite_router_ports::completion_ports::routing::{RoutingConfig, ToolCallViews};
use betterlite_router_ports::completion_ports::scheduler::SchedulerConfig;
use betterlite_router_ports::proxy_router::pre_call_inputs::{
    RouterParams, RouterTokenCounter, RouterTokenLimits,
};
use betterlite_router_ports::router_source::RouterSource;
use betterlite_tokenizer::count::Counter;

use super::pre_routing::ProxyPreRouting;
use super::settings::chains_json;
use super::tool_calls::CallerToolCalls;
use super::{RouterPortError, RouterSeam};
use crate::app::callbacks::prometheus_hook::router_events::fallback_observers;
use crate::app::inference::router_calls::call_source;
use crate::proxy_router::handle::RouterHandle;
use crate::routing::fallback_attempts::{FallbackAccess, FallbackBudget};
use crate::routing::io_token_limits::Runtime as RoutingRuntime;
use crate::routing::retry_policy;
use crate::routing::router_core::RouterServices;
use crate::routing::router_core::model_rate_limit_check::ModelRateLimitPreCall;
use crate::routing::router_core::startup::startup_services;
use crate::routing::router_core::strategy_state::StrategyState;
use crate::routing::routing_timeouts::{self as timeouts, RoutingTimeoutError};
use crate::routing::strategy_dispatch::strategy_from_config;
use crate::state::ServerState;

pub(super) struct Inputs {
    clock: fn() -> u64,
    pub(super) services: Arc<dyn RouteServices>,
    // the same services, whose optional checks the routing port reconciles against the router's applied list
    pub(super) router_services: Arc<RouterServices>,
    pub(super) scheduler: Option<Arc<RequestScheduler>>,
    pub(super) limits: Arc<dyn TokenLimits + Send + Sync>,
    pub(super) params: Arc<dyn ParamSupport + Send + Sync>,
    pub(super) tokens: Arc<dyn TokenCounter + Send + Sync>,
    // the tokenizer the router counts with, which the attempt's cost step prices with too
    pub(super) counter: Arc<Counter>,
    pub(super) tool_calls: Arc<dyn ToolCallViews>,
    pub(super) timeouts: timeouts::TimeoutSettings,
    pub(super) armings: Arc<Armings>,
    // B021's hook on the proxy router, whose health probes read the selection adapter the assembly binds
    pub(super) pre_routing: Option<Arc<ProxyPreRouting>>,
    pub(super) turn_off_message_logging: bool,
    pub(super) enable_pre_call_checks: bool,
}

impl Inputs {
    pub(super) fn load(
        state: &Arc<ServerState>,
        seam: &RouterSeam<'_>,
    ) -> Result<Self, RouterPortError> {
        let router_source: Arc<dyn RouterSource> = Arc::<RouterHandle>::clone(&seam.router);
        // the chat routes' one tokenizer, so the router, its cost step and the v3 limiter count alike
        let counter = Arc::clone(&seam.calls.counter);
        let timeouts = timeouts::resolve(&seam.config.sections.routing_timeouts)
            .map_err(|source| RouterPortError::Timeouts(Box::new(source)))?;
        let pre_routing = proxy_pre_routing(state, seam, &timeouts)?;
        let services = Arc::new(started_services(state, seam, pre_routing.as_ref())?);
        let route_services: Arc<dyn RouteServices> = Arc::<RouterServices>::clone(&services);
        let limits: Arc<dyn TokenLimits + Send + Sync> = Arc::new(RouterTokenLimits {
            source: Arc::clone(&router_source),
        });
        let params: Arc<dyn ParamSupport + Send + Sync> = Arc::new(RouterParams {
            source: Arc::clone(&router_source),
        });
        let tool_calls: Arc<dyn ToolCallViews> = Arc::new(CallerToolCalls {
            store: Arc::clone(&state.shared.tool_calls),
            master_key: state.config.general_settings.master_key.is_some(),
        });
        let armings = Armings::from_config(seam.config)
            .map_err(|source| RouterPortError::Armings(Box::new(source)))?;
        let sections = &seam.config.sections;
        Ok(Self {
            clock: state.executor.clock,
            armings: Arc::new(armings),
            pre_routing,
            turn_off_message_logging: sections.logging_privacy.turn_off_message_logging,
            enable_pre_call_checks: sections.static_eligibility.enable_pre_call_checks,
            services: route_services,
            scheduler: services.scheduler(),
            router_services: services,
            limits,
            params,
            tokens: Arc::new(RouterTokenCounter {
                counter: Arc::clone(&counter),
            }),
            counter,
            tool_calls,
            timeouts,
        })
    }

    // B336's adapter over the arming table, with the summary router the assembly binds once the router exists
    #[must_use]
    pub(super) fn compaction(
        &self,
        source: Arc<dyn RouterSource>,
        summary: Arc<RouterSummary>,
    ) -> CompactionAdapter {
        CompactionAdapter {
            source,
            tool_calls: Arc::clone(&self.tool_calls),
            tokens: Arc::clone(&self.tokens),
            armings: Arc::clone(&self.armings),
            turn_off_message_logging: self.turn_off_message_logging,
            enable_pre_call_checks: self.enable_pre_call_checks,
            summary,
        }
    }

    pub(super) fn routing_config(
        &self,
        config: &Config,
        runtime: &RoutingRuntime,
    ) -> Result<RoutingConfig, RouterPortError> {
        let plans = &config.sections.fallback_plans;
        let cooldown_policy = Arc::clone(&runtime.cooldowns);
        let cooldown: Arc<dyn SetCooldown> = cooldown_policy;
        // the pre-call checks in the order Router.__init__ registers them: the v2 strategy's rpm check, then the model rate limits
        let checks: Vec<Arc<dyn DeploymentPreCallCheck>> = vec![
            Arc::<StrategyState>::clone(&runtime.strategies),
            Arc::new(ModelRateLimitPreCall {
                services: Arc::clone(&self.router_services),
            }),
        ];
        let seconds = self.clock;
        Ok(RoutingConfig {
            clock: Box::new(move || {
                i64::try_from(seconds())
                    .ok()
                    .and_then(DateTime::from_timestamp_secs)
                    .unwrap_or(DateTime::UNIX_EPOCH)
            }),
            services: Arc::clone(&self.services),
            limits: Arc::clone(&self.limits),
            params: Arc::clone(&self.params),
            strategy: strategy_from_config(config.router_settings.routing_strategy),
            enable_pre_call_checks: config.sections.static_eligibility.enable_pre_call_checks,
            drop_params: config.sections.drop_params.policy.global_drop_params,
            checks,
            cooldown,
            cooldown_time: Seconds(config.sections.cooldown_decisions.cooldown_time),
            content_policy_fallbacks: chains_json(&plans.content_policy_fallbacks)?,
            fallback_groups: fallback_groups(&plans.fallbacks),
            tool_calls: Arc::clone(&self.tool_calls),
            tokens: Arc::clone(&self.tokens),
        })
    }

    #[must_use]
    pub(super) fn fallbacks_config(
        &self,
        state: &Arc<ServerState>,
        config: &Config,
    ) -> FallbacksConfig {
        let retries = retry_policy::resolve(&config.sections.retry_policy);
        let plans = &config.sections.fallback_plans;
        let access: Option<Arc<dyn FallbackAccessCheck>> = Some(Arc::new(FallbackAccess {
            state: Arc::downgrade(state),
        }));
        let budget: Option<Arc<dyn FallbackBudgetCheck>> = Some(Arc::new(FallbackBudget {
            state: Arc::downgrade(state),
        }));
        FallbacksConfig {
            calls: call_source(&state.executor),
            policies: retries.policies,
            num_retries: retries.num_retries,
            backoff: retries.backoff,
            timeouts: self.timeouts.router,
            max_fallbacks: plans.max_fallbacks,
            access,
            budget,
            services: Arc::clone(&self.services),
            observers: fallback_observers(state),
        }
    }

    #[must_use]
    pub(super) fn clients_config(config: &Config) -> ClientsConfig {
        let settings = &config.sections.deployment_clients;
        let clock: ClientClock = Arc::new(SystemTime::now);
        ClientsConfig {
            clients: Arc::new(CachedClients::new(
                Duration::from_secs(settings.client_ttl_seconds),
                clock,
            )),
            default_max_parallel_requests: settings.default_max_parallel_requests,
        }
    }

    #[must_use]
    pub(super) fn scheduler_config(&self) -> SchedulerConfig {
        SchedulerConfig {
            scheduler: self.scheduler.as_ref().map(Arc::clone),
            timeouts: self.timeouts.router,
        }
    }
}

// Router.__init__ hands the cooldown service to the route's cooldown stage, and with no routing Runtime nothing cools
fn started_services(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    pre_routing: Option<&Arc<ProxyPreRouting>>,
) -> Result<RouterServices, RouterPortError> {
    let mut started = startup_services(state, seam.config, seam.runtime, &seam.cache)
        .map_err(|source| RouterPortError::Services(Box::new(source)))?;
    if seam.budgets {
        started = started.with_routing_budgets(state);
    }
    if let Some(hook) = pre_routing {
        let shared: Arc<dyn PreRoutingHook> = Arc::<ProxyPreRouting>::clone(hook);
        started = started.with_pre_routing(shared);
    }
    let Some(runtime) = seam.runtime else {
        return Ok(started);
    };
    Ok(started
        .with_cooldowns(Arc::clone(&runtime.cooldowns), Arc::clone(&seam.router))
        .with_health(Arc::clone(&runtime.health), seam.config))
}

// the strategy registration is the proxy's, so only the proxy router's selection runs its hook
fn proxy_pre_routing(
    state: &Arc<ServerState>,
    seam: &RouterSeam<'_>,
    timeouts: &timeouts::TimeoutSettings,
) -> Result<Option<Arc<ProxyPreRouting>>, RouterPortError> {
    if !Arc::ptr_eq(&seam.router, &state.shared.router) {
        return Ok(None);
    }
    let timeout = timeouts
        .global
        .seconds
        .duration("litellm_settings.request_timeout")
        .map_err(|source| RouterPortError::Timeouts(Box::new(RoutingTimeoutError::from(source))))?;
    Ok(Some(Arc::new(ProxyPreRouting {
        state: Arc::downgrade(state),
        router: Arc::clone(&seam.router),
        eligibility: Mutex::new(Weak::new()),
        timeout,
    })))
}

fn fallback_groups(entries: &[FallbackChainEntry]) -> Vec<String> {
    let mut groups = Vec::new();
    for entry in entries {
        if let FallbackChainEntry::Group(chain) = entry {
            groups.extend(chain.keys().cloned());
        }
    }
    groups
}
