use std::sync::Arc;

use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_config::types::Config;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::cooldown_policy::service::CooldownPolicyService;
use betterlite_router::cooldown_state::health::DeploymentHealthCache;
use betterlite_router::least_busy::LeastBusy;
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::router_core::attempt::AttemptResult;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::pipeline::pre_routing::PreRoutingHook;
use betterlite_router::router_core::pipeline::{self, Resolved};
use betterlite_router::router_core::route::{
    ClientAccess, RouteContext, RoutePolicy, RouteRequest,
};
use betterlite_router::router_core::services::{RouteServices, StrategySwitch};
use betterlite_router::router_observations::counter::CounterSink;
use betterlite_router::router_predicates::params::ParamSupport;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::static_eligibility::tokens::TokenLimits;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::usage_routing::window::UsageWindows;
use betterlite_router_ports::router_caches::reads::CooldownReads;
use rand::Rng;

use self::budgets::RouterBudgets;
use self::health::HealthReads;
use self::optional_checks::OptionalChecks;
use self::rpm::RpmReads;
use self::strategy_state::StrategyState;
use crate::credentials::registry::CredentialRegistry;
use crate::proxy_router::handle::RouterHandle;
use crate::routing::deployment_affinity;
use crate::routing::model_rate_limits::ModelRateLimitInputs;
use crate::routing::prompt_affinity::{self, PromptAffinityError, PromptAffinityInputs};
use crate::routing::request_scheduler;
use crate::routing::tag_routing;
use crate::state::ServerState;
use betterlite_router::tag_routing::service::TagPolicy;

mod budgets;
mod health;
pub mod model_rate_limit_check;
pub mod optional_checks;
mod prompt_successes;
mod route_services;
pub mod rpm;
pub mod startup;
pub mod strategy_state;
mod tests;

// the shared cooldown reads and the router handle whose deployments the synchronous reads cover
struct HandleCooldowns {
    reads: CooldownReads,
    router: Arc<RouterHandle>,
}

// The dynamic state a server route reads, and the callback its successes are logged to.
pub struct RouterServices {
    tags: TagPolicy,
    weighted_failover: bool,
    // the routing port reconciles these against the router's applied list before each selection
    pub(crate) optional: OptionalChecks,
    request_scheduler: Option<Arc<RequestScheduler>>,
    cooldowns: Option<HandleCooldowns>,
    health: Option<HealthReads>,
    rpm: RpmReads,
    // the routing port reads the slot through it, and asks it whether a later list adds the limiter
    pub(crate) budgets: Option<RouterBudgets>,
    // litellm.credential_list, which the encrypted content affinity check resolves a litellm_credential_name against
    credentials: Option<Arc<CredentialRegistry>>,
    // the selectors' state routing_strategy_init and _init_routing_groups built once over the router cache
    strategies: Option<Arc<StrategyState>>,
    // A completion assembled before a switch to least-busy must read the same store as the new logger.
    in_flight: Option<Arc<LeastBusy>>,
    // Router.async_pre_routing_hook, which the async selection runs before it resolves the group
    pre_routing: Option<Arc<dyn PreRoutingHook>>,
    // the selection's kept dispatch, whose strategy switch builds a missing service into the strategy state
    switch: Option<StrategySwitch>,
}

impl RouterServices {
    // Router.__init__: add_optional_pre_call_checks over the config's list, with every optional check's service ready for a later list
    pub fn from_config<Memory>(
        config: &Config,
        inputs: PromptAffinityInputs<Memory>,
    ) -> Result<Self, PromptAffinityError>
    where
        Memory: MemoryCacheOps + 'static,
    {
        let dependencies = prompt_affinity::dependencies(&config.sections.prompt_affinity, inputs)?;
        Ok(Self {
            tags: tag_routing::resolve(&config.sections.tag_routing),
            weighted_failover: config.sections.weighted_failover.enabled,
            optional: OptionalChecks::from_config(config, dependencies),
            request_scheduler: request_scheduler::build(config),
            cooldowns: None,
            health: None,
            rpm: RpmReads::new(config.sections.router_core.routing_strategy),
            budgets: None,
            credentials: None,
            strategies: None,
            in_flight: None,
            pre_routing: None,
            switch: None,
        })
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10548 hands the assembly the queue from_config built
    pub fn scheduler(&self) -> Option<Arc<RequestScheduler>> {
        self.request_scheduler.clone()
    }

    // Router.add_optional_pre_call_checks builds the model rate-limit check beside the prompt caching one
    #[must_use]
    pub fn with_model_rate_limits(mut self, inputs: Option<ModelRateLimitInputs>) -> Self {
        self.optional = self.optional.with_model_rate_limits(inputs);
        self
    }

    // Router.__init__ appends RouterBudgetLimiting over the runtime startup installed, and every call reads the slot a later list may fill
    #[must_use]
    pub fn with_routing_budgets(mut self, state: &Arc<ServerState>) -> Self {
        let after_listed = self.optional.affinity_after_listed;
        self.budgets = Some(RouterBudgets::new(state, after_listed));
        self
    }

    // _pre_call_checks reads the router's local request counter, which every successful call bumps
    #[must_use]
    pub fn with_rpm_counters(mut self, counters: Arc<dyn CounterSink>) -> Self {
        self.rpm = self.rpm.with_counters(counters);
        self
    }

    // _pre_call_checks reads the group's `{model}:rpm:{HH-MM}` usage window from the router cache
    #[must_use]
    pub fn with_usage_windows(mut self, windows: Arc<dyn UsageWindows + Send + Sync>) -> Self {
        self.rpm = self.rpm.with_windows(windows);
        self
    }

    // Router.__init__ builds the cooldown service over the routing store, and the route's cooldown stage reads it through this handle
    #[must_use]
    pub fn with_cooldowns(
        mut self,
        cooldowns: Arc<CooldownPolicyService<RoutingStateStore>>,
        router: Arc<RouterHandle>,
    ) -> Self {
        self.cooldowns = Some(HandleCooldowns {
            reads: CooldownReads { service: cooldowns },
            router,
        });
        self
    }

    // Router.__init__ builds one DeploymentHealthCache over the router cache, and the route's health filter reads it under three router settings
    #[must_use]
    pub fn with_health(mut self, cache: Arc<DeploymentHealthCache>, config: &Config) -> Self {
        let sections = &config.sections;
        self.health = Some(HealthReads {
            cache,
            enabled: sections.cooldown_state.enable_health_check_routing,
            has_allowed_fails_policy: sections.cooldown_decisions.allowed_fails_policy.is_some(),
            scoped_groups: sections.health_probe_policy.model_groups.clone(),
        });
        self
    }

    // Router.__init__ builds each strategy's selector over Router.cache once, and every route reads that same state
    #[must_use]
    pub fn with_strategy_state(
        mut self,
        state: Arc<StrategyState>,
        in_flight: Option<Arc<LeastBusy>>,
    ) -> Self {
        self.in_flight = in_flight;
        self.switch = Some(StrategySwitch {
            kept: Arc::clone(&state.kept),
            changes: Arc::<StrategyState>::clone(&state),
        });
        self.strategies = Some(state);
        self
    }

    // the gateway's live credential list, which credential writes and the database reload keep current
    #[must_use]
    pub fn with_credentials(mut self, registry: Arc<CredentialRegistry>) -> Self {
        self.credentials = Some(registry);
        self
    }

    // the pre-routing strategies the config registers, which every async selection hands the request to first
    #[must_use]
    pub fn with_pre_routing(mut self, hook: Arc<dyn PreRoutingHook>) -> Self {
        self.pre_routing = Some(hook);
        self
    }
}

// Everything one server route reads besides the catalog's answer: the request, the typed services and the settings.
#[derive(Clone, Copy)]
pub struct RouteInputs<'route> {
    pub request: &'route RouteRequest<'route>,
    pub limits: &'route (dyn TokenLimits + Sync),
    pub params: &'route (dyn ParamSupport + Sync),
    pub policy: RoutePolicy<'route>,
    pub clients: Option<ClientAccess<'route>>,
    pub catalog: Option<&'route DeploymentCatalog>,
}

// Router.async_get_available_deployment over one server route: every stage reads the config's checks through the services.
pub async fn route<R>(
    services: &dyn RouteServices,
    inputs: RouteInputs<'_>,
    dispatch: &mut StrategyDispatch,
    resolved: Resolved,
    random: &mut R,
) -> Result<AttemptResult, RoutingError>
where
    R: Rng + Send,
{
    let context = RouteContext {
        request: inputs.request,
        services,
        limits: inputs.limits,
        params: inputs.params,
        policy: inputs.policy,
        clients: inputs.clients,
        catalog: inputs.catalog,
    };
    let attempt = pipeline::route(&context, dispatch, resolved, random).await?;
    // async_pre_call_deployment_hook runs once the route selected, on the metadata the call carries
    if let Some(affinity) = services.deployment_affinity() {
        deployment_affinity::record_selection(
            affinity,
            &attempt.deployment,
            inputs.policy.prompt.request_kwargs,
        )
        .await;
    }
    Ok(attempt)
}
