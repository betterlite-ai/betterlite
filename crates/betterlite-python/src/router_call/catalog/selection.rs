use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::types::RouterFallback;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::{Authority, CandidateView};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::targets::target_model_group;
use betterlite_router::lar1_routing::strategy::{Lar1Strategy, pick};
use betterlite_router::model_catalog_lookup::listing::get_all_deployments;
use betterlite_router::retry_policy::fallback::first_default_fallback;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::pipeline::{self, Resolved, StrategyRoute};
use betterlite_router::router_core::route::{RouteContext, RoutePolicy, RouteRequest};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::routing_groups::priority::prioritized;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::strategy_dispatch::groups::{RoutingGroups, RoutingScope};
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::strategy_dispatch::types::StrategyOverride;
use betterlite_router_ports::proxy_router::pre_call_inputs::{RouterParams, RouterTokenLimits};
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_router_ports::router_source::RouterSource;
use pyo3::PyErr;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};

use super::request::{Options, Request};
use super::{NativeRouterCatalog, arguments, encode, invalid};

struct View {
    router: Arc<ProxyRouter>,
    snapshot: Arc<DeploymentCatalog>,
    aliases: BTreeMap<String, String>,
    groups: RoutingGroupIndex,
    fallbacks: Vec<RouterFallback>,
    model: String,
}

impl CandidateView for View {
    fn routing_group(&self, model: &str, team: Option<&str>) -> Option<Vec<DeploymentSpec>> {
        let group = self.groups.callable_group(model)?;
        let mut rows = Vec::new();
        for member in &group.models {
            for deployment in get_all_deployments(&self.snapshot, member, None, team) {
                rows.push(prioritized(group, &deployment));
            }
        }
        Some(rows)
    }

    fn filter_access_groups(
        &self,
        _model: &str,
        rows: Vec<DeploymentSpec>,
        _team: Option<&str>,
    ) -> Vec<DeploymentSpec> {
        rows
    }

    fn filter_reserved(
        &self,
        rows: Vec<DeploymentSpec>,
        _team: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        Ok(rows)
    }

    fn default_fallback(&self) -> Option<String> {
        first_default_fallback(&self.fallbacks).map(|target| target_model_group(target).to_owned())
    }

    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.router.inferred)(model)
    }
}

pub(super) struct Picker {
    options: Options,
    facts: RequestFacts,
    specific: bool,
    source: Arc<dyn RouterSource>,
    services: Arc<dyn RouteServices>,
    dispatch: StrategyDispatch,
    groups: RoutingGroups,
    pub(super) lar1: Option<Lar1Strategy>,
    view: View,
}

impl Picker {
    pub(super) fn new(owner: &NativeRouterCatalog, request: Request) -> Result<Self, PyErr> {
        let target = &owner.target;
        let settings = &owner.settings.values;
        let mut options = request.request_kwargs.unwrap_or_default();
        let raw = settings.get("fallbacks").cloned().unwrap_or_default();
        let fallbacks = serde_json::from_value::<Option<Vec<_>>>(raw)
            .map_err(invalid)?
            .unwrap_or_default();
        let selector = target.dispatch.state().selector;
        let active = selector.map(|current| current.args);
        let mut dispatch = StrategyDispatch::new(target.strategy, active).map_err(invalid)?;
        let args = &target.group_args;
        let groups = target
            .groups
            .dispatch_groups(&mut dispatch, &|group| args.get(&group.group_name).copied())
            .map_err(invalid)?;
        Ok(Self {
            facts: options.inputs(request.messages, request.input),
            options,
            specific: request.specific_deployment.unwrap_or_default(),
            dispatch,
            groups,
            lar1: (target.strategy == RoutingStrategy::Lar1).then(|| target.lar1.clone()),
            services: Arc::clone(&owner.services),
            source: Arc::clone(&owner.source),
            view: View {
                router: Arc::clone(&target.router),
                snapshot: target.router.catalog_snapshot(),
                aliases: arguments::resolved(&target.aliases),
                groups: target.groups.clone(),
                model: request.model,
                fallbacks,
            },
        })
    }

    pub(super) async fn select(mut self) -> Result<String, PyErr> {
        let request = self.view.request(&self.options, &self.facts, self.specific);
        let context = RouteContext {
            request: &request,
            services: self.services.as_ref(),
            limits: &RouterTokenLimits {
                source: Arc::clone(&self.source),
            },
            params: &RouterParams {
                source: self.source,
            },
            policy: RoutePolicy::default(),
            clients: None,
            catalog: Some(&self.view.snapshot),
        };
        let resolved = self
            .view
            .prepare(&context, &mut self.dispatch, &self.groups, &self.options)
            .map_err(invalid)?;
        let deployment = if let Some(lar1) = self.lar1 {
            let rows = pipeline::healthy::pool(&context, resolved)
                .await
                .map_err(invalid)?;
            let target = lar1.target(&self.options.metadata()?);
            pick(&rows, target)
                .and_then(|(index, _)| rows.get(index))
                .cloned()
                .ok_or_else(|| invalid("no available deployment"))?
        } else {
            let mut random = StdRng::try_from_rng(&mut SysRng).map_err(invalid)?;
            pipeline::route(&context, &mut self.dispatch, resolved, &mut random)
                .await
                .map_err(invalid)?
                .deployment
        };
        encode(&deployment.to_json())
    }
}

impl View {
    fn request<'a>(
        &'a self,
        options: &'a Options,
        facts: &'a RequestFacts,
        specific: bool,
    ) -> RouteRequest<'a> {
        let model = &self.model;
        let group = self.aliases.get(model).unwrap_or(model);
        let environment = self.router.lookup.resolution().environment;
        RouteRequest {
            model,
            facts,
            authority: Authority {
                team_id: options.team(),
                proxy_admin: false,
            },
            environment: environment.get("LITELLM_ENVIRONMENT").map(String::as_str),
            specific_deployment: specific,
            affinity: None,
            excluded_deployment_ids: &options.excluded,
            retry_skipped_deployment_ids: &options.skipped,
            scoped_weights: options.weights.as_ref().and_then(|table| table.get(group)),
        }
    }

    fn prepare(
        &self,
        context: &RouteContext<'_>,
        dispatch: &mut StrategyDispatch,
        groups: &RoutingGroups,
        options: &Options,
    ) -> Result<Resolved, RoutingError> {
        let resolver = CatalogResolver {
            catalog: &self.snapshot,
            model_group_alias: &self.aliases,
            model_alias_map: &BTreeMap::new(),
            view: self,
        };
        let names = self.snapshot.name_index.keys();
        let shadowing = self.aliases.keys().chain(names).cloned().collect();
        let strategy = options
            .routing_strategy
            .as_deref()
            .map_or(StrategyOverride::Absent, StrategyOverride::Text);
        let mut routing = StrategyRoute {
            dispatch,
            override_strategy: strategy,
            scope: RoutingScope {
                groups,
                shadowing: &shadowing,
            },
        };
        pipeline::prepare(&resolver, context, &mut routing)
    }
}
