use std::future::ready;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_config::types::Config;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_models::decisions::Json;
use betterlite_router::cooldown_policy::service::CooldownPolicyService;
use betterlite_router::cooldown_state::filter::HealthInputs;
use betterlite_router::cooldown_state::health::DeploymentHealthCache;
use betterlite_router::deployment_affinity::DeploymentAffinity;
use betterlite_router::model_rate_limits::service::ModelRateLimits;
use betterlite_router::prompt_affinity::service::{PromptAffinity, SuccessEvent};
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::router_core::attempt::AttemptResult;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::pipeline::{self, Resolved};
use betterlite_router::router_core::route::{
    ClientAccess, RouteContext, RoutePolicy, RouteRequest,
};
use betterlite_router::router_core::services::{
    CoolingDeploymentsFuture, DEFAULT_MIN_COOLDOWN, HealthInputsFuture, RouteServices,
};
use betterlite_router::router_observations::counter::CounterSink;
use betterlite_router::router_predicates::params::ParamSupport;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::static_eligibility::rpm::RpmUsage;
use betterlite_router::static_eligibility::tokens::TokenLimits;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::usage_routing::window::UsageWindows;
use betterlite_router_ports::router_caches::reads::CooldownReads;
use rand::Rng;

use self::health::HealthReads;
use self::rpm::RpmReads;
use crate::proxy_router::handle::RouterHandle;
use crate::routing::deployment_affinity;
use crate::routing::prompt_affinity::{PromptAffinityError, PromptAffinityInputs, build};
use crate::routing::request_scheduler;

mod health;
pub mod rpm;
pub mod startup;
mod tests;

// the callback name LiteLLM reports for the check, its class name
const CALLBACK_NAME: &str = "PromptCachingDeploymentCheck";

// the shared cooldown reads and the router handle whose deployments the synchronous reads cover
struct HandleCooldowns {
    reads: CooldownReads,
    router: Arc<RouterHandle>,
}

// The dynamic state a server route reads, and the callback its successes are logged to.
pub struct RouterServices {
    prompt_affinity: Option<PromptAffinity>,
    // shared with the ModelRateLimitLogger, so a logged success counts on the counters the model_rate_limits stage reads
    pub(crate) model_rate_limits: Option<Arc<ModelRateLimits>>,
    request_scheduler: Option<Arc<RequestScheduler>>,
    deployment_affinity: Option<DeploymentAffinity>,
    cooldowns: Option<HandleCooldowns>,
    health: Option<HealthReads>,
    rpm: RpmReads,
}

impl RouterServices {
    // Router.add_optional_pre_call_checks: the prompt caching check exists only when the config names it
    pub fn from_config<Memory>(
        config: &Config,
        inputs: PromptAffinityInputs<Memory>,
    ) -> Result<Self, PromptAffinityError>
    where
        Memory: MemoryCacheOps + 'static,
    {
        Ok(Self {
            prompt_affinity: build(&config.sections.prompt_affinity, inputs)?,
            model_rate_limits: None,
            request_scheduler: request_scheduler::build(config),
            deployment_affinity: deployment_affinity::from_config(config),
            cooldowns: None,
            health: None,
            rpm: RpmReads::new(config.sections.router_core.routing_strategy),
        })
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10548 hands the assembly the queue from_config built
    pub fn scheduler(&self) -> Option<Arc<RequestScheduler>> {
        self.request_scheduler.clone()
    }

    // Router.add_optional_pre_call_checks registers the model rate-limit check beside the prompt caching one
    #[must_use]
    pub fn with_model_rate_limits(mut self, check: Option<ModelRateLimits>) -> Self {
        self.model_rate_limits = check.map(Arc::new);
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
}

impl RouteServices for RouterServices {
    fn deployment_affinity(&self) -> Option<&DeploymentAffinity> {
        self.deployment_affinity.as_ref()
    }

    fn prompt_affinity(&self) -> Option<&PromptAffinity> {
        self.prompt_affinity.as_ref()
    }

    fn model_rate_limits(&self) -> Option<&ModelRateLimits> {
        self.model_rate_limits.as_deref()
    }

    fn request_scheduler(&self) -> Option<&RequestScheduler> {
        self.request_scheduler.as_deref()
    }

    fn rpm_counts(&self, model_id: &str, group: &str) -> RpmUsage {
        self.rpm.counts(model_id, group)
    }

    fn min_cooldown(&self, model_ids: &[String]) -> f64 {
        let Some(cooldowns) = &self.cooldowns else {
            return DEFAULT_MIN_COOLDOWN;
        };
        cooldowns.reads.min_cooldown(model_ids)
    }

    fn cooldown_list(&self) -> Vec<String> {
        let Some(cooldowns) = &self.cooldowns else {
            return Vec::new();
        };
        let Some(router) = cooldowns.router.get() else {
            return Vec::new();
        };
        cooldowns.reads.cooldown_list(&router)
    }

    fn cooling_deployments<'read>(
        &'read self,
        model_ids: &'read [String],
    ) -> CoolingDeploymentsFuture<'read> {
        let Some(cooldowns) = &self.cooldowns else {
            return Box::pin(ready(Vec::<String>::new()));
        };
        cooldowns.reads.cooling(model_ids)
    }

    fn health_inputs(&self) -> HealthInputsFuture<'_> {
        let Some(health) = &self.health else {
            return Box::pin(ready(HealthInputs::NONE));
        };
        health.inputs()
    }
}

// PromptCachingDeploymentCheck.async_log_success_event: the deployment that served this prompt is pinned
#[async_trait]
impl CallbackLogger for RouterServices {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let Some(affinity) = &self.prompt_affinity else {
            return Ok(());
        };
        let payload = &event.payload;
        let Some(Json::List(messages)) = &payload.messages else {
            return Ok(());
        };
        let Some(model_id) = payload.model_id.as_deref() else {
            return Ok(());
        };
        affinity
            .record_success(&SuccessEvent {
                call_type: payload.call_type.as_str(),
                model: payload.model.as_str(),
                messages: Some(messages.as_slice()),
                model_id: Some(model_id),
            })
            .await
            .map_err(|error| LoggerError::Delivery {
                callback: CALLBACK_NAME.to_owned(),
                message: error.to_string(),
            })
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
