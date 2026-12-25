use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::cooldown_policy::direct::SetCooldown;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::Authority;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_categories::contracts::ContentPolicyResponse;
use betterlite_router::fallback_categories::gates::raises_content_policy_error;
use betterlite_router::fallback_plans::attempts::AttemptedTargets;
use betterlite_router::fallback_plans::groups::fallback_lookup_groups;
use betterlite_router::responses_affinity::history::AffinityRequest;
use betterlite_router::router_core::attempt::AttemptResult;
use betterlite_router::router_core::pipeline::{self, Resolved, StrategyRoute};
use betterlite_router::router_core::route::{
    PromptInputs, RouteContext, RouteKind, RoutePolicy, RouteRequest,
};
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
use betterlite_sdk::router_completion::ports::Routing;
use betterlite_sdk::router_completion::types::{Deployment, Picked, RouterError, Selection};
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};

use super::affinity_parts::AffinityParts;
use super::chains::{parse_chain, resolve};
use super::error_classes::selection_error;
use super::errors::sdk_deployment;
use super::fallback_support::NameTables;
use super::routing_helpers::{self, RoutingView};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::RouterSource;

mod eligibility;
mod pre_call;

// Everything B016's selection, B364's pre-call checks and B399's response gate need from the server.
pub struct RoutingConfig {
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

// The tool-call cache a caller may read; B10570 scopes the server's cache per caller.
pub trait ToolCallViews: Send + Sync {
    fn view(&self, caller: Option<&UserAPIKeyAuth>) -> Arc<DualLocalCache>;
}

pub struct RoutingAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<RoutingConfig>,
}

impl RoutingAdapter {
    fn policy(&self) -> RoutePolicy<'static> {
        RoutePolicy {
            enable_pre_call_checks: self.config.enable_pre_call_checks,
            drop_params: self.config.drop_params,
            prompt: PromptInputs::default(),
            kind: RouteKind::Selection,
        }
    }

    fn prepare_route(
        &self,
        router: &ProxyRouter,
        snapshot: &DeploymentCatalog,
        request: &RouteRequest<'_>,
    ) -> Result<(StrategyDispatch, Resolved), RouterError> {
        let limits: &(dyn TokenLimits + Sync) = self.config.limits.as_ref();
        let params: &(dyn ParamSupport + Sync) = self.config.params.as_ref();
        let context = RouteContext {
            request,
            services: self.config.services.as_ref(),
            limits,
            params,
            policy: self.policy(),
            clients: None,
            catalog: Some(snapshot),
        };
        let aliases: BTreeMap<String, String> = router.model_group_aliases().into_iter().collect();
        let model_alias = BTreeMap::new();
        let view = RoutingView { router, snapshot };
        let catalog = CatalogResolver {
            catalog: snapshot,
            model_group_alias: &aliases,
            model_alias_map: &model_alias,
            view: &view,
        };
        let mut dispatch = StrategyDispatch::new(self.config.strategy, None)
            .map_err(|error| RouterError::from(error.to_string()))?;
        let (groups, shadowing) =
            routing_helpers::routing_scope(router, snapshot, &mut dispatch, &aliases)?;
        let mut strategy_route = StrategyRoute {
            dispatch: &mut dispatch,
            override_strategy: StrategyOverride::Absent,
            scope: RoutingScope {
                groups: &groups,
                shadowing: &shadowing,
            },
        };
        let resolved = pipeline::prepare(&catalog, &context, &mut strategy_route)
            .map_err(|error| selection_error(error, Some(request.model)))?;
        Ok((dispatch, resolved))
    }

    async fn route_with(
        &self,
        request: &RouteRequest<'_>,
        snapshot: &DeploymentCatalog,
        mut dispatch: StrategyDispatch,
        resolved: Resolved,
    ) -> Result<AttemptResult, RouterError> {
        let limits: &(dyn TokenLimits + Sync) = self.config.limits.as_ref();
        let params: &(dyn ParamSupport + Sync) = self.config.params.as_ref();
        let context = RouteContext {
            request,
            services: self.config.services.as_ref(),
            limits,
            params,
            policy: self.policy(),
            clients: None,
            catalog: Some(snapshot),
        };
        let mut random = StdRng::try_from_rng(&mut SysRng).map_err(|error| {
            RouterError::from(format!(
                "the router could not seed its random source: {error}"
            ))
        })?;
        pipeline::route(&context, &mut dispatch, resolved, &mut random)
            .await
            .map_err(|error| selection_error(error, Some(request.model)))
    }

    // One pick of the selection's group, with the request parts lent to the encrypted content affinity check when given
    async fn pick(
        &self,
        selection: &Selection<'_>,
        affinity: Option<&Mutex<AffinityRequest>>,
    ) -> Result<Deployment, RouterError> {
        let router = self.source.current()?;
        if let Some(handle) = selection.5 {
            handle
                .arm(selection.0, selection.3, selection.1, selection.4)
                .await?;
        }
        let snapshot = router.catalog_snapshot();
        let facts = self.route_facts(&snapshot, selection).await;
        let skipped = routing_helpers::skipped_ids(selection.3);
        let scoped = routing_helpers::scoped_weights(&router, selection);
        let route_request = RouteRequest {
            model: selection.0,
            facts: &facts,
            authority: Authority::default(),
            environment: None,
            specific_deployment: selection.2.is_some(),
            affinity,
            excluded_deployment_ids: &[],
            retry_skipped_deployment_ids: &skipped,
            scoped_weights: scoped.as_ref(),
        };
        let (dispatch, resolved) = self.prepare_route(&router, &snapshot, &route_request)?;
        let attempt = self
            .route_with(&route_request, &snapshot, dispatch, resolved)
            .await?;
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

    // get_available_deployment never runs the callback filters, so the sync pick lends the encrypted content check nothing
    async fn select_sync(&self, selection: &Selection<'_>) -> Result<Deployment, RouterError> {
        self.pick(selection, None).await
    }

    // The encrypted content affinity check rewrites the request it routes, so the pick carries those edits back
    async fn select_editing(&self, selection: &Selection<'_>) -> Result<Picked, RouterError> {
        // the source reconciles the optional checks with the applied list first, so the lend reads the check a fresh update_settings set
        self.source.current()?;
        let parts = AffinityParts::lend(self.config.services.as_ref(), selection.3, selection.1);
        let deployment = self
            .pick(selection, parts.as_ref().map(|held| &held.lent))
            .await?;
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

    // _has_content_policy_fallback over the chain the request or the router sets, keyed as common_utils keys it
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
