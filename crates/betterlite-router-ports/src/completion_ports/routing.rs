use self::eligibility::passthrough_router;
use self::route_inputs::{RouteInputs, RouteShape, prepared_route, route_context};
use super::affinity_parts::AffinityParts;
use super::chains::{parse_chain, resolve};
use super::error_classes::selection_error;
use super::errors::sdk_deployment;
use super::fallback_support::NameTables;
use super::routing_helpers::{self, RoutingView, routing_scope};
use crate::proxy_router::indexes::RouterIndexes;
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::{NoRouter, RouterSource};
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::cooldown_policy::direct::SetCooldown;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_categories::contracts::ContentPolicyResponse;
use betterlite_router::fallback_categories::gates::raises_content_policy_error;
use betterlite_router::fallback_plans::attempts::AttemptedTargets;
use betterlite_router::fallback_plans::groups::fallback_lookup_groups;
use betterlite_router::responses_affinity::history::AffinityRequest;
use betterlite_router::router_core::attempt::AttemptResult;
use betterlite_router::router_core::pipeline::{self, Resolved, StrategyRoute};
use betterlite_router::router_core::route::RouteKind;
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_predicates::params::ParamSupport;
use betterlite_router::static_eligibility::optional::DeploymentPreCallCheck;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::static_eligibility::tokens::{TokenCounter, TokenLimits};
use betterlite_router::strategy_dispatch::groups::RoutingScope;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::strategy_dispatch::types::StrategyOverride;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use betterlite_sdk::router_completion::ports::Routing;
use betterlite_sdk::router_completion::types::{Deployment, Picked, RouterError, Selection};
use chrono::{DateTime, Utc};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
pub(crate) mod eligibility;
mod pre_call;
pub(crate) mod route_inputs;
const SYNC_PLUGIN_REFUSAL: &str = "Router(plugins=[...]) is configured, but this call resolved to the synchronous deployment-selection path, which never runs the routing-plugin pipeline. This happens for sync Router methods (e.g. Router.completion()) and for async calls with a routing_strategy that has no async-native selector (e.g. legacy 'usage-based-routing', v1). Silently skipping configured plugins would let a policy plugin (e.g. a deny-all rule) be bypassed. Use an async Router method with a supported routing_strategy (simple-shuffle, usage-based-routing-v2, cost-based-routing, latency-based-routing, least-busy), or remove `plugins` from the Router config.";
pub(crate) fn router_from_generic(error: GenericError) -> RouterError {
    match error {
        GenericError::UnknownCallType(call_type) => RouterError::from(format!(
            "no executor is registered for the call type {call_type}"
        )),
        GenericError::Failed(failure) => generic_failure_router(&failure),
    }
}
pub(crate) fn generic_failure_router(failure: &GenericFailure) -> RouterError {
    let mut router = match &failure.cause {
        FailureCause::Class(class)
        | FailureCause::Messages { class, .. }
        | FailureCause::Hop { class, .. } => RouterError::from(class.clone()),
        FailureCause::Context { class, error } => {
            let mut raised = RouterError::from(class.clone());
            raised.context = Some(Box::new(error.clone()));
            raised
        }
        FailureCause::Passthrough(error) => passthrough_router(error),
        FailureCause::Argument { key, expected } => {
            RouterError::from(format!("the {key} argument is not {expected}"))
        }
    };
    router.failed_deployment_id = failure
        .retry_skip_deployment_id
        .clone()
        .or_else(|| failure.failed_deployment_id.clone());
    router.response_headers = failure.response_headers.clone().or(router.response_headers);
    router
}
impl From<NoRouter> for GenericError {
    fn from(error: NoRouter) -> Self {
        Self::from(RouterError::from(error).class)
    }
}
pub struct RoutingConfig {
    pub clock: Box<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    pub services: Arc<dyn RouteServices>,
    pub limits: Arc<dyn TokenLimits + Send + Sync>,
    pub params: Arc<dyn ParamSupport + Send + Sync>,
    pub strategy: RoutingStrategy,
    pub enable_pre_call_checks: bool,
    pub drop_params: bool,
    pub checks: Vec<Arc<dyn DeploymentPreCallCheck>>,
    pub cooldown: Arc<dyn SetCooldown>,
    pub cooldown_time: Seconds,
    pub content_policy_fallbacks: Json,
    pub fallback_groups: Vec<String>,
    pub tool_calls: Arc<dyn ToolCallViews>,
    pub tokens: Arc<dyn TokenCounter + Send + Sync>,
}
pub trait ToolCallViews: Send + Sync {
    fn view(&self, caller: Option<&UserAPIKeyAuth>) -> Arc<DualLocalCache>;
}
pub struct RoutingAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<RoutingConfig>,
}
impl RoutingAdapter {
    fn prepare_route(
        &self,
        router: &ProxyRouter,
        inputs: &mut RouteInputs<'_>,
        indexes: &RouterIndexes,
        kwargs: &RequestMap,
    ) -> Result<(StrategyDispatch, Resolved), RouterError> {
        let request = inputs.request();
        let context = route_context(self, &request, inputs);
        let snapshot = inputs.snapshot.as_ref();
        let aliases = indexes.alias_targets();
        let view = RoutingView {
            grants: inputs.grants.as_ref(),
            now: (self.config.clock)(),
            access_model: Cell::new(inputs.model.to_owned()),
            tag_group: (!matches!(inputs.shape.kind, RouteKind::Blocking))
                .then(|| Cell::new(inputs.model.to_owned())),
            router,
            snapshot,
            indexes,
        };
        let catalog = CatalogResolver {
            catalog: snapshot,
            model_group_alias: &aliases,
            model_alias_map: &BTreeMap::new(),
            view: &view,
        };
        let mut dispatch = StrategyDispatch::new(self.config.strategy, None)
            .map_err(|error| RouterError::from(error.to_string()))?;
        let (groups, shadowing) = routing_scope(indexes, snapshot, &mut dispatch, &aliases)?;
        let mut strategy_route = StrategyRoute {
            dispatch: &mut dispatch,
            override_strategy: StrategyOverride::Absent,
            scope: RoutingScope {
                groups: &groups,
                shadowing: &shadowing,
            },
        };
        let resolved = pipeline::prepare(&catalog, &context, &mut strategy_route)
            .map_err(|error| selection_error(error, Some(inputs.model)))?;
        inputs.tags = route_inputs::resolved_tags(self, view, kwargs)?;
        Ok((dispatch, resolved))
    }
    async fn route_with(
        &self,
        inputs: &RouteInputs<'_>,
        mut dispatch: StrategyDispatch,
        resolved: Resolved,
    ) -> Result<AttemptResult, RouterError> {
        let request = inputs.request();
        let context = route_context(self, &request, inputs);
        let mut random = StdRng::try_from_rng(&mut SysRng).map_err(|error| {
            RouterError::from(format!(
                "the router could not seed its random source: {error}"
            ))
        })?;
        pipeline::route(&context, &mut dispatch, resolved, &mut random)
            .await
            .map_err(|error| selection_error(error, Some(inputs.model)))
    }
    async fn pick(
        &self,
        router: &ProxyRouter,
        selection: &Selection<'_>,
        affinity: Option<&Mutex<AffinityRequest>>,
        kind: RouteKind,
    ) -> Result<Deployment, RouterError> {
        let synchronous =
            kind == RouteKind::Blocking || self.config.strategy == RoutingStrategy::Lar1;
        if synchronous && !router.routing_plugins.is_empty() {
            return Err(RouterError::from(String::from(SYNC_PLUGIN_REFUSAL)));
        }
        if let Some(handle) = selection.5 {
            handle
                .arm(selection.0, selection.3, selection.1, selection.4)
                .await?;
        }
        let shape = RouteShape {
            specific_deployment: selection.2.is_some(),
            affinity,
            kind,
            synchronous,
        };
        let (inputs, dispatch, resolved) = prepared_route(self, router, selection, shape).await?;
        let attempt = self.route_with(&inputs, dispatch, resolved).await?;
        Ok(sdk_deployment(&attempt.deployment))
    }
    async fn route_facts(
        &self,
        snapshot: &DeploymentCatalog,
        selection: &Selection<'_>,
    ) -> RequestFacts {
        let mut facts = routing_helpers::facts_for(selection, selection.3);
        if self.config.enable_pre_call_checks && !facts.compaction_pending {
            facts.input_token_count =
                routing_helpers::pre_call_tokens(&self.config, snapshot, selection, &facts).await;
        }
        facts
    }
}
#[async_trait]
impl Routing for RoutingAdapter {
    async fn select(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        Ok(self.select_editing(selection).await?.deployment)
    }
    async fn select_sync(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        let router = self.source.current()?;
        self.pick(&router, selection, None, RouteKind::Blocking)
            .await
    }
    async fn select_editing(&self, selection: &Selection<'_>) -> Result<Picked, RouterError> {
        let router = self.source.current()?;
        let (kind, parts) = match self.config.strategy {
            RoutingStrategy::UsageBasedRouting | RoutingStrategy::ProviderBudgetRouting => {
                (RouteKind::Blocking, None)
            }
            // Async lar1 filters tags but still has no native plugin selector.
            RoutingStrategy::Lar1 => (RouteKind::Selection, None),
            RoutingStrategy::SimpleShuffle
            | RoutingStrategy::UsageBasedRoutingV2
            | RoutingStrategy::CostBasedRouting
            | RoutingStrategy::LatencyBasedRouting
            | RoutingStrategy::LeastBusy => {
                let services = self.config.services.as_ref();
                let lent = AffinityParts::lend(services, selection.3, selection.1);
                (RouteKind::Selection, lent)
            }
        };
        let affinity = parts.as_ref().map(|held| &held.lent);
        let deployment = self.pick(&router, selection, affinity, kind).await?;
        Ok(Picked {
            deployment,
            edits: parts.map_or_else(|| Ok(RequestMap::new()), AffinityParts::edits)?,
        })
    }
    fn model_names_contains(&self, model: &str) -> bool {
        self.source
            .current()
            .is_ok_and(|router| router.catalog_snapshot().model_names.contains(model))
    }
    fn has_model_id(&self, model: &str) -> bool {
        self.source
            .current()
            .is_ok_and(|router| router.catalog_snapshot().id_index.contains_key(model))
    }
    async fn check(
        &self,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Result<(), RouterError> {
        pre_call::run_check(self, deployment, request).await
    }
    async fn check_sync(
        &self,
        deployment: &Deployment,
        request: &RequestMap,
    ) -> Result<(), RouterError> {
        pre_call::run_sync_check(self, deployment, request)
    }
    fn blocks(&self, model: &str, response: &Json, request: &RequestMap) -> bool {
        let Ok(router) = self.source.current() else {
            return false;
        };
        let configured = &self.config.content_policy_fallbacks;
        let selected = request
            .get("content_policy_fallbacks")
            .unwrap_or(configured);
        let Ok(entries) = parse_chain("content_policy_fallbacks", selected) else {
            return false;
        };
        let snapshot = router.catalog_snapshot();
        let tables = NameTables::new(&snapshot);
        let metadata = request_metadata(request);
        let lookup = fallback_lookup_groups(&metadata, Some(model));
        let attempted = routing_helpers::stamped_attempts(request, model);
        let none = AttemptedTargets::default();
        let state = resolve(entries.as_deref(), &lookup, &tables.names(), &none);
        let chain = state.attempted_by(attempted.as_ref());
        let (has_choices, first_finish_reason) = routing_helpers::first_choice(response);
        let groups: Vec<&str> = self
            .config
            .fallback_groups
            .iter()
            .map(String::as_str)
            .collect();
        let shown = ContentPolicyResponse {
            has_choices,
            first_finish_reason,
        };
        raises_content_policy_error(&shown, &chain.chain(), &groups)
    }
}
