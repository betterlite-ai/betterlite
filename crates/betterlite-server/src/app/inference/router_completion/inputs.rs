use std::sync::Arc;
use std::time::{Duration, SystemTime};

use betterlite_config::sections::fallback_plans::chains::FallbackChainEntry;
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::cooldown_policy::direct::SetCooldown;
use betterlite_router::deployment_clients::clients::{CachedClients, ClientClock};
use betterlite_router::fallback_attempts::hops::{FallbackAccessCheck, FallbackBudgetCheck};
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::router_compaction::armings::Armings;
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_predicates::params::ParamSupport;
use betterlite_router::routing_timeouts::plan::RouterTimeouts;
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
use betterlite_tokenizer::count::runtime::runtime_counter;

use super::RouterPortError;
use super::settings::chains_json;
use super::tool_calls::CallerToolCalls;
use crate::routing::fallback_attempts::{FallbackAccess, FallbackBudget};
use crate::routing::io_token_limits::Runtime as RoutingRuntime;
use crate::routing::retry_policy;
use crate::routing::router_core::RouterServices;
use crate::routing::router_core::model_rate_limit_check::ModelRateLimitPreCall;
use crate::routing::router_core::startup::startup_services;
use crate::routing::routing_timeouts as timeouts;
use crate::routing::strategy_dispatch::strategy_from_config;
use crate::state::ServerState;

pub(super) struct Inputs {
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
    pub(super) timeouts: RouterTimeouts,
    pub(super) armings: Arc<Armings>,
    pub(super) turn_off_message_logging: bool,
    pub(super) enable_pre_call_checks: bool,
}

fn resolve_timeouts(state: &ServerState) -> Result<RouterTimeouts, RouterPortError> {
    let resolved = timeouts::resolve(&state.config.sections.routing_timeouts)
        .map_err(|source| RouterPortError::Timeouts(Box::new(source)))?;
    Ok(resolved.router)
}

impl Inputs {
    pub(super) fn load(state: &Arc<ServerState>) -> Result<Self, RouterPortError> {
        let router_handle = Arc::clone(&state.shared.router);
        let router_source: Arc<dyn RouterSource> = router_handle;
        let client = Arc::new(state.shared.client.clone());
        let counter = Arc::new(
            runtime_counter(&state.config, &client, &state.shared.bundled_catalog)
                .map_err(|source| RouterPortError::Counter(Box::new(source)))?,
        );
        let services = Arc::new(started_services(state)?);
        let scheduler = services.scheduler();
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
        let timeouts = resolve_timeouts(state)?;
        let armings = Armings::from_config(&state.config)
            .map_err(|source| RouterPortError::Armings(Box::new(source)))?;
        let sections = &state.config.sections;
        Ok(Self {
            armings: Arc::new(armings),
            turn_off_message_logging: sections.logging_privacy.turn_off_message_logging,
            enable_pre_call_checks: sections.static_eligibility.enable_pre_call_checks,
            services: route_services,
            router_services: services,
            scheduler,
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
        state: &ServerState,
        runtime: &RoutingRuntime,
    ) -> Result<RoutingConfig, RouterPortError> {
        let plans = &state.config.sections.fallback_plans;
        let cooldown_policy = Arc::clone(&runtime.cooldowns);
        let cooldown: Arc<dyn SetCooldown> = cooldown_policy;
        // the pre-call checks in the order Router.__init__ registers them: the v2 strategy's rpm check, then the model rate limits
        let rate_limits: Arc<dyn DeploymentPreCallCheck> = Arc::new(ModelRateLimitPreCall {
            services: Arc::clone(&self.router_services),
        });
        let mut checks = runtime.strategies.pre_call_checks();
        checks.push(rate_limits);
        Ok(RoutingConfig {
            services: Arc::clone(&self.services),
            limits: Arc::clone(&self.limits),
            params: Arc::clone(&self.params),
            strategy: strategy_from_config(state.config.router_settings.routing_strategy),
            enable_pre_call_checks: state
                .config
                .sections
                .static_eligibility
                .enable_pre_call_checks,
            drop_params: state.config.sections.drop_params.policy.global_drop_params,
            checks,
            cooldown,
            cooldown_time: Seconds(state.config.sections.cooldown_decisions.cooldown_time),
            content_policy_fallbacks: chains_json(&plans.content_policy_fallbacks)?,
            fallback_groups: fallback_groups(&plans.fallbacks),
            tool_calls: Arc::clone(&self.tool_calls),
            tokens: Arc::clone(&self.tokens),
        })
    }

    #[must_use]
    pub(super) fn fallbacks_config(&self, state: &Arc<ServerState>) -> FallbacksConfig {
        let retries = retry_policy::resolve(&state.config.sections.retry_policy);
        let plans = &state.config.sections.fallback_plans;
        let access: Option<Arc<dyn FallbackAccessCheck>> = Some(Arc::new(FallbackAccess {
            state: Arc::downgrade(state),
        }));
        let budget: Option<Arc<dyn FallbackBudgetCheck>> = Some(Arc::new(FallbackBudget {
            state: Arc::downgrade(state),
        }));
        FallbacksConfig {
            policies: retries.policies,
            num_retries: retries.num_retries,
            backoff: retries.backoff,
            timeouts: self.timeouts,
            max_fallbacks: plans.max_fallbacks,
            access,
            budget,
            services: Arc::clone(&self.services),
        }
    }

    #[must_use]
    pub(super) fn clients_config(state: &ServerState) -> ClientsConfig {
        let settings = &state.config.sections.deployment_clients;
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
            timeouts: self.timeouts,
        }
    }
}

// Router.__init__ hands the cooldown service to the route's cooldown stage, and with no routing Runtime nothing cools
fn started_services(state: &ServerState) -> Result<RouterServices, RouterPortError> {
    let started = startup_services(state)
        .map_err(|source| RouterPortError::Services(Box::new(source)))?
        .with_routing_budgets(
            state.routing_budgets.get().cloned().flatten(),
            &state.config,
        );
    let Some(runtime) = &state.token_limits else {
        return Ok(started);
    };
    Ok(started
        .with_cooldowns(
            Arc::clone(&runtime.cooldowns),
            Arc::clone(&state.shared.router),
        )
        .with_health(Arc::clone(&runtime.health), &state.config)
        .with_strategy_state(Arc::clone(&runtime.strategies)))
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
