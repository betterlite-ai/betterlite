use std::future::ready;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_router::cooldown_state::filter::HealthInputs;
use betterlite_router::cost_routing::service::CostRouter;
use betterlite_router::cost_routing::window::WindowCounters;
use betterlite_router::deployment_affinity::DeploymentAffinity;
use betterlite_router::latency_observations::LatencyObservations;
use betterlite_router::least_busy::LeastBusy;
use betterlite_router::model_rate_limits::service::ModelRateLimits;
use betterlite_router::prompt_affinity::service::PromptAffinity;
use betterlite_router::request_scheduler::service::RequestScheduler;
use betterlite_router::responses_affinity::config::AffinitySettings;
use betterlite_router::router_core::pipeline::pre_routing::PreRoutingHook;
use betterlite_router::router_core::services::{
    CoolingDeploymentsFuture, DEFAULT_MIN_COOLDOWN, HealthInputsFuture, RouteServices,
    StrategySwitch,
};
use betterlite_router::routing_budgets::BudgetStage;
use betterlite_router::routing_state_store::RoutingStateStore;
use betterlite_router::static_eligibility::rpm::RpmUsage;
use betterlite_router::tag_routing::service::TagPolicy;
use betterlite_router::usage_routing::window::UsageWindows;
use betterlite_router::usage_v2_accounting::UsageV2Accounting;

use super::RouterServices;
use super::budgets::RouterBudgets;
use crate::state::request_setup;

impl RouteServices for RouterServices {
    fn tag_policy(&self) -> Option<&TagPolicy> {
        Some(&self.tags)
    }

    fn weighted_failover(&self) -> bool {
        self.weighted_failover
    }

    fn deployment_affinity(&self) -> Option<&DeploymentAffinity> {
        self.optional.deployment_affinity()
    }

    fn prompt_affinity(&self) -> Option<&PromptAffinity> {
        self.optional.prompt_affinity()
    }

    fn responses_affinity(&self) -> Option<&AffinitySettings> {
        self.optional.responses_affinity()
    }

    fn model_rate_limits(&self) -> Option<&ModelRateLimits> {
        self.optional.model_rate_limit_check()
    }

    fn routing_budgets(&self) -> Option<BudgetStage<'_>> {
        self.budgets.as_ref().and_then(RouterBudgets::stage)
    }

    fn request_scheduler(&self) -> Option<&RequestScheduler> {
        self.request_scheduler.as_deref()
    }

    fn pre_routing(&self) -> Option<&dyn PreRoutingHook> {
        self.pre_routing.as_deref()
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

    fn credential_list(&self) -> CredentialSnapshot {
        self.credentials
            .as_ref()
            .map_or_else(CredentialSnapshot::default, |registry| {
                request_setup::snapshot(&registry.credential_list())
            })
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

    // a router without the strategy's selector has no state to read, so its arm picks as a cold router does
    fn least_busy(&self) -> Option<Arc<LeastBusy>> {
        if !self.strategies.as_ref()?.least_busy.load(Ordering::Relaxed) {
            return None;
        }
        self.in_flight.as_ref().map(Arc::clone)
    }

    fn strategy_switch(&self) -> Option<&StrategySwitch> {
        self.switch.as_ref()
    }

    fn latency(&self) -> Option<&LatencyObservations> {
        self.strategies.as_ref()?.latency_service()
    }

    // LowestTPMLoggingHandler keeps its windows in Router.cache, the same windows the rpm check reads
    fn usage(&self) -> Option<&(dyn UsageWindows + Send + Sync)> {
        if !self.strategies.as_ref()?.usage.load(Ordering::Relaxed) {
            return None;
        }
        self.rpm.windows.as_deref()
    }

    fn usage_v2(&self) -> Option<&UsageV2Accounting<RoutingStateStore>> {
        let state = self.strategies.as_ref()?;
        state
            .usage_v2
            .as_deref()
            .or_else(|| state.switched_usage_v2.get())
    }

    fn cost(&self) -> Option<&CostRouter<WindowCounters<RoutingStateStore>>> {
        self.strategies.as_ref()?.cost.get().map(Arc::as_ref)
    }
}
