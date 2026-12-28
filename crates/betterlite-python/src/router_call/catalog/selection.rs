use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::router_weights::Weights;
use betterlite_config::types::RouterFallback;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::{Authority, CandidateView, CatalogMatch};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::targets::target_model_group;
use betterlite_router::lar1_routing::metadata::Lar1Metadata;
use betterlite_router::lar1_routing::strategy::{Lar1Strategy, pick};
use betterlite_router::model_catalog_lookup::listing::get_all_deployments;
use betterlite_router::retry_policy::fallback::first_default_fallback;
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
use serde::Deserialize;

use super::{NativeRouterCatalog, arguments, encode, invalid};

#[derive(Deserialize)]
pub(super) struct Request {
    model: String,
    messages: Option<Vec<Json>>,
    input: Option<Json>,
    specific_deployment: Option<bool>,
    request_kwargs: Option<Options>,
}

#[derive(Default, Deserialize)]
struct Options {
    metadata: Option<BTreeMap<String, Json>>,
    input: Option<Json>,
    instructions: Option<String>,
    tools: Option<Vec<Json>>,
    system: Option<Json>,
    response_format: Option<Json>,
    allowed_model_region: Option<String>,
    #[serde(rename = "_target_order")]
    order: Option<i64>,
    #[serde(rename = "_router_weights")]
    weights: Option<Weights>,
}

impl Request {
    pub(super) fn inputs(&mut self) -> (RequestFacts, Option<Weights>, Option<Json>) {
        let options = self.request_kwargs.take().unwrap_or_default();
        let facts = RequestFacts {
            messages: self.messages.take(),
            input: self.input.take().or(options.input),
            instructions: options.instructions,
            tools: options.tools.unwrap_or_default(),
            system: options.system,
            response_format: options.response_format.is_some(),
            allowed_model_region: options.allowed_model_region,
            target_order: options.order,
            input_token_count: None,
            compaction_pending: false,
        };
        let lar1 = options.metadata.and_then(|mut items| items.remove("lar1"));
        (facts, options.weights, lar1)
    }
}

struct View {
    router: Arc<ProxyRouter>,
    snapshot: Arc<DeploymentCatalog>,
    aliases: BTreeMap<String, String>,
    groups: RoutingGroupIndex,
    fallbacks: Vec<RouterFallback>,
}

// The SDK has no authenticated team, access filter or proxy reservations.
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
    request: Request,
    source: Arc<dyn RouterSource>,
    services: Arc<dyn RouteServices>,
    dispatch: StrategyDispatch,
    groups: RoutingGroups,
    lar1: Option<Lar1Strategy>,
    view: View,
}

impl Picker {
    pub(super) fn new(owner: &NativeRouterCatalog, request: Request) -> Result<Self, PyErr> {
        let target = &owner.target;
        let fallbacks = owner
            .settings
            .values
            .get("fallbacks")
            .cloned()
            .map(serde_json::from_value::<Option<Vec<RouterFallback>>>)
            .transpose()
            .map_err(invalid)?
            .flatten()
            .unwrap_or_default();
        let args = target
            .dispatch
            .state()
            .selector
            .map(|selector| selector.args);
        let mut dispatch = StrategyDispatch::new(target.strategy, args).map_err(invalid)?;
        let groups = target
            .groups
            .dispatch_groups(&mut dispatch, &|group| {
                target.group_args.get(&group.group_name).copied()
            })
            .map_err(invalid)?;
        Ok(Self {
            request,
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
                fallbacks,
            },
        })
    }

    pub(super) async fn select(mut self) -> Result<String, PyErr> {
        let (facts, weights, metadata) = self.request.inputs();
        let model = &self.request.model;
        let group = self.view.aliases.get(model).unwrap_or(model);
        let request = RouteRequest {
            model,
            facts: &facts,
            authority: Authority::default(),
            environment: None,
            specific_deployment: self.request.specific_deployment.unwrap_or_default(),
            affinity: None,
            excluded_deployment_ids: &[],
            retry_skipped_deployment_ids: &[],
            scoped_weights: weights.as_ref().and_then(|table| table.get(group)),
        };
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
        let route = self
            .view
            .resolve(&context, &mut self.dispatch, &self.groups, self.lar1)?;
        let deployment = route
            .run(&context, &mut self.dispatch, metadata.as_ref())
            .await?;
        encode(&deployment.to_json())
    }
}

enum Route {
    BuiltIn(Resolved),
    Lar1(Lar1Strategy, CatalogMatch),
}

impl View {
    fn resolve(
        &self,
        context: &RouteContext<'_>,
        dispatch: &mut StrategyDispatch,
        groups: &RoutingGroups,
        lar1: Option<Lar1Strategy>,
    ) -> Result<Route, PyErr> {
        let resolver = CatalogResolver {
            catalog: &self.snapshot,
            model_group_alias: &self.aliases,
            model_alias_map: &BTreeMap::new(),
            view: self,
        };
        if let Some(strategy) = lar1 {
            let pool = pipeline::resolve_catalog(&resolver, context.request).map_err(invalid)?;
            return Ok(Route::Lar1(strategy, pool));
        }
        let shadowing = self
            .aliases
            .keys()
            .chain(self.snapshot.name_index.keys())
            .cloned()
            .collect();
        let mut strategy = StrategyRoute {
            dispatch,
            override_strategy: StrategyOverride::Absent,
            scope: RoutingScope {
                groups,
                shadowing: &shadowing,
            },
        };
        pipeline::prepare(&resolver, context, &mut strategy)
            .map(Route::BuiltIn)
            .map_err(invalid)
    }
}

impl Route {
    async fn run(
        self,
        context: &RouteContext<'_>,
        dispatch: &mut StrategyDispatch,
        metadata: Option<&Json>,
    ) -> Result<DeploymentSpec, PyErr> {
        match self {
            Self::BuiltIn(resolved) => {
                let mut random = StdRng::try_from_rng(&mut SysRng).map_err(invalid)?;
                let attempt = pipeline::route(context, dispatch, resolved, &mut random)
                    .await
                    .map_err(invalid)?;
                Ok(attempt.deployment)
            }
            Self::Lar1(strategy, matched) => {
                let healthy = pipeline::healthy_deployments(context, matched)
                    .await
                    .map_err(invalid)?;
                let rows = healthy.healthy.deployments();
                let bytes = metadata
                    .map(serde_json::to_vec)
                    .transpose()
                    .map_err(invalid)?;
                let input = bytes
                    .as_deref()
                    .map_or_else(Lar1Metadata::default, Lar1Metadata::from_request_metadata);
                pick(rows, strategy.target(&input))
                    .and_then(|(index, _)| rows.get(index))
                    .cloned()
                    .ok_or_else(|| invalid("no available deployment"))
            }
        }
    }
}
