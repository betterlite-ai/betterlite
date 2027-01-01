use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;

use crate::cooldown_state::filter::HealthInputs;
use crate::cost_routing::service::CostRouter;
use crate::cost_routing::window::WindowCounters;
use crate::deployment_affinity::DeploymentAffinity;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::generalization_integration::model_generalizations::ModelGeneralizations;
use crate::latency_observations::LatencyObservations;
use crate::least_busy::LeastBusy;
use crate::model_rate_limits::service::ModelRateLimits;
use crate::prompt_affinity::service::PromptAffinity;
use crate::request_scheduler::service::RequestScheduler;
use crate::responses_affinity::config::AffinitySettings;
use crate::router_core::pipeline::pre_routing::PreRoutingHook;
use crate::router_runtime_settings::applied::AppliedStrategy;
use crate::routing_budgets::BudgetStage;
use crate::routing_groups::group::RoutingGroup;
use crate::routing_groups::index::GroupSelectors;
use crate::routing_plugins::RoutingPlugin;
use crate::routing_state_store::RoutingStateStore;
use crate::static_eligibility::rpm::{RpmCounts, RpmUsage};
use crate::strategy_dispatch::selector::SelectorState;
use crate::strategy_dispatch::service::StrategyDispatch;
use crate::strategy_dispatch::strategy::RoutingStrategy;
use crate::tag_routing::service::TagPolicy;
use crate::usage_routing::window::UsageWindows;
use crate::usage_v2_accounting::UsageV2Accounting;

// The one failure a route service reports: the caller cancelled while the deployments were filtered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the request was cancelled while the deployments were filtered")]
pub struct Cancelled;

// Router.default_cooldown_time, which get_min_cooldown reports when no deployment of the model is cooling down
pub const DEFAULT_MIN_COOLDOWN: f64 = 5.0;

pub type CoolingDeploymentsFuture<'read> =
    Pin<Box<dyn Future<Output = Vec<String>> + Send + 'read>>;

pub type HealthInputsFuture<'read> = Pin<Box<dyn Future<Output = HealthInputs> + Send + 'read>>;

// The seam a selection hands its dispatch's selectors to after a routing_strategy switch, so the state a new kind reads exists
pub trait SelectorChanges: Send + Sync {
    fn changed(&self, state: &SelectorState);
}

// update_settings' selectors as one router keeps them between calls, with the applied strategy and routing groups they reflect
pub struct KeptDispatch {
    pub strategy: RoutingStrategy,
    // None until a runtime update names a strategy, and a router rebuilt with none keeps what it had
    pub applied: Option<AppliedStrategy>,
    pub groups: GroupSelectors,
    pub dispatch: StrategyDispatch,
}

// The kept dispatch, absent before the first selection, and where its changes go
pub struct StrategySwitch {
    pub kept: Arc<Mutex<Option<KeptDispatch>>>,
    pub changes: Arc<dyn SelectorChanges>,
}

// The dynamic state a route reads: every method is an insertion point, and a router with none answers the default.
pub trait RouteServices: Send + Sync {
    #[must_use]
    fn tag_policy(&self) -> Option<&TagPolicy> {
        None
    }

    #[must_use]
    fn weighted_failover(&self) -> bool {
        false
    }

    // cooldown_cache.get_min_cooldown, which the no-deployment error reports
    #[must_use]
    fn min_cooldown(&self, _model_ids: &[String]) -> f64 {
        DEFAULT_MIN_COOLDOWN
    }

    // _get_cooldown_deployments, every deployment cooling down right now
    #[must_use]
    fn cooldown_list(&self) -> Vec<String> {
        vec![]
    }

    // _async_get_cooldown_deployments: the cooling deployments among the candidates, awaited before the filter
    #[must_use]
    fn cooling_deployments<'read>(
        &'read self,
        _model_ids: &'read [String],
    ) -> CoolingDeploymentsFuture<'read> {
        Box::pin(ready(Vec::<String>::new()))
    }

    // _async_filter_health_check_unhealthy_deployments: whether health routing is on, its group allowlist, and the deployments the snapshot marks unhealthy
    #[must_use]
    fn health_inputs(&self) -> HealthInputsFuture<'_> {
        Box::pin(ready(HealthInputs::NONE))
    }

    // async_callback_filter_deployments: each callback replaces the pool, and its failure stops the route
    fn filter_deployments(
        &self,
        deployments: Vec<DeploymentSpec>,
    ) -> Result<Vec<DeploymentSpec>, Cancelled> {
        Ok(deployments)
    }

    // Router.add_optional_pre_call_checks and _ensure_deployment_affinity_callback leave the affinity check out unless the config turns it on
    #[must_use]
    fn deployment_affinity(&self) -> Option<&DeploymentAffinity> {
        None
    }

    // _add_encrypted_content_affinity_check builds EncryptedContentAffinityCheck only when optional_pre_call_checks enables it
    #[must_use]
    fn responses_affinity(&self) -> Option<&AffinitySettings> {
        None
    }

    // litellm.credential_list, which the encrypted content affinity check resolves a litellm_credential_name against
    #[must_use]
    fn credential_list(&self) -> CredentialSnapshot {
        CredentialSnapshot::default()
    }

    // Router.add_optional_pre_call_checks leaves PromptCachingDeploymentCheck out unless the config names it
    #[must_use]
    fn prompt_affinity(&self) -> Option<&PromptAffinity> {
        None
    }

    // RouterBudgetLimiting.async_filter_deployments, absent unless the router installed a budget runtime, with its place in litellm.callbacks
    #[must_use]
    fn routing_budgets(&self) -> Option<BudgetStage<'_>> {
        None
    }

    // The fallback_generalizations rules a stage fills into each deployment, absent on a router without them
    #[must_use]
    fn model_generalizations(&self) -> Option<&ModelGeneralizations> {
        None
    }

    // Router.add_optional_pre_call_checks leaves ModelRateLimitingCheck out unless the config names enforce_model_rate_limits
    #[must_use]
    fn model_rate_limits(&self) -> Option<&ModelRateLimits> {
        None
    }

    // get_routing_group: the routing group a model name calls, absent when the name is no callable group
    #[must_use]
    fn routing_group(&self, _model: &str) -> Option<&RoutingGroup> {
        None
    }

    // _pre_call_checks' RPM CHECK reads: the local counter and the group's usage window for a deployment id, or that the routing strategy skips the check
    #[must_use]
    fn rpm_counts(&self, _model_id: &str, _group: &str) -> RpmUsage {
        RpmUsage::Counted(RpmCounts {
            local: 0,
            window: 0,
        })
    }

    // Router.cache's in-flight counters, which the least-busy strategy reads and every attempt updates
    #[must_use]
    fn least_busy(&self) -> Option<Arc<LeastBusy>> {
        None
    }

    // update_settings re-inits the selectors this keeps, absent on a router that builds its dispatch per call
    #[must_use]
    fn strategy_switch(&self) -> Option<&StrategySwitch> {
        None
    }

    // LowestLatencyLoggingHandler over Router.cache: the "{model_group}_map" samples the latency strategy ranks by
    #[must_use]
    fn latency(&self) -> Option<&LatencyObservations> {
        None
    }

    // LowestTPMLoggingHandler over Router.cache: the "{model_group}:tpm|rpm:{HH-MM}" windows the usage strategy reads
    #[must_use]
    fn usage(&self) -> Option<&(dyn UsageWindows + Send + Sync)> {
        None
    }

    // LowestTPMLoggingHandler_v2 over Router.cache: the per-deployment minute counters the v2 strategy reads
    #[must_use]
    fn usage_v2(&self) -> Option<&UsageV2Accounting<RoutingStateStore>> {
        None
    }

    // LowestCostLoggingHandler over Router.cache: the cost map's minute windows and the order it first saw each deployment
    #[must_use]
    fn cost(&self) -> Option<&CostRouter<WindowCounters<RoutingStateStore>>> {
        None
    }

    // Router.routing_plugins, which _filter_by_routing_plugin_candidates skips the pool for when empty
    #[must_use]
    fn routing_plugins(&self) -> Vec<Arc<dyn RoutingPlugin>> {
        vec![]
    }

    // Router.scheduler, absent on a router that never queues a priority request
    #[must_use]
    fn request_scheduler(&self) -> Option<&RequestScheduler> {
        None
    }

    // Router.async_pre_routing_hook's strategies, absent on a router that registers none
    #[must_use]
    fn pre_routing(&self) -> Option<&dyn PreRoutingHook> {
        None
    }
}
