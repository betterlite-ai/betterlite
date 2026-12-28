use std::collections::BTreeMap;
use std::sync::Arc;

use super::edits::Live;
use super::request::{Options, Request, count, routing_error};
use super::{NativeRouterCatalog, arguments, encode, invalid};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::RouterFallback;
use betterlite_prompts::arguments::json::Json as Field;
use betterlite_router::access_windows::reservation::reserved_deployments;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::error::CatalogLookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::{Authority, CandidateView};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::targets::target_model_group;
use betterlite_router::lar1_routing::strategy::{Lar1Strategy, pick, sync_deployment};
use betterlite_router::model_catalog_lookup::listing::get_all_deployments;
use betterlite_router::retry_policy::fallback::first_default_fallback;
use betterlite_router::router_core::candidates::deployment_ids;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::no_deployment::NoDeployment;
use betterlite_router::router_core::pipeline::{self, StrategyRoute};
use betterlite_router::router_core::route::{RouteContext, RoutePolicy, RouteRequest};
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::routing_groups::priority::prioritized;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::strategy_dispatch::groups::{RoutingGroups, RoutingScope};
use betterlite_router::strategy_dispatch::override_resolution::resolve;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy as Strategy;
use betterlite_router::strategy_dispatch::types::{RoutingRequest, StrategyOverride};
use pyo3::PyErr;
use pyo3::exceptions::PyNotImplementedError;

struct View {
    live: Arc<Live>,
    snapshot: Arc<DeploymentCatalog>,
    aliases: BTreeMap<String, String>,
    groups: RoutingGroupIndex,
    fallbacks: Vec<RouterFallback>,
    model: String,
    lar1: Lar1Strategy,
    options: Options,
    facts: RequestFacts,
    specific: bool,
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
        team: Option<&str>,
    ) -> Result<Vec<DeploymentSpec>, CatalogLookupError> {
        let now = self.live.clock.now().to_utc();
        reserved_deployments(&self.model, &rows, team, now, &self.live.timezones)
    }
    fn default_fallback(&self) -> Option<String> {
        first_default_fallback(&self.fallbacks).map(|target| target_model_group(target).to_owned())
    }
    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.live.router.inferred)(model)
    }
}

pub(super) struct Picker {
    dispatch: StrategyDispatch,
    groups: RoutingGroups,
    view: View,
}

impl Picker {
    pub(super) fn new(owner: &NativeRouterCatalog, request: Request) -> Result<Self, PyErr> {
        let target = &owner.target;
        let settings = &owner.settings.values;
        let mut options = request.request_kwargs.unwrap_or_default();
        let enabled = "enable_tag_filtering";
        if let Some(JsonValue::Bool(true)) = settings.get(enabled) {
            options.prompt.insert(enabled.to_owned(), Field::Bool(true));
        }
        if let Some(JsonValue::String(prefix)) = settings.get("tag_routing_prefix") {
            options.prefix(prefix);
        }
        let raw = settings.get("fallbacks").cloned().unwrap_or_default();
        let fallbacks: Option<Vec<_>> = serde_json::from_value(raw).map_err(invalid)?;
        let active = target.dispatch.state().selector.map(|current| current.args);
        let mut dispatch = StrategyDispatch::new(target.strategy, active).map_err(invalid)?;
        let args = &target.group_args;
        let groups = target
            .groups
            .dispatch_groups(&mut dispatch, &|group| args.get(&group.group_name).copied())
            .map_err(invalid)?;
        Ok(Self {
            dispatch,
            groups,
            view: View {
                lar1: target.lar1.clone(),
                facts: options.inputs(request.messages, request.input),
                options,
                specific: request.specific_deployment.unwrap_or_default(),
                live: Arc::clone(&target.live),
                snapshot: target.live.router.catalog_snapshot(),
                aliases: arguments::resolved(&target.aliases),
                groups: target.groups.clone(),
                model: request.model,
                fallbacks: fallbacks.unwrap_or_default(),
            },
        })
    }

    pub(super) async fn select(mut self, synchronous: bool) -> Result<String, PyErr> {
        let view = &mut self.view;
        let model = &view.model;
        let names = view.snapshot.name_index.keys();
        let shadowing = view.aliases.keys().chain(names).cloned().collect();
        let requested = view.options.routing_strategy.as_deref();
        let strategy = requested.map_or(StrategyOverride::Absent, StrategyOverride::Text);
        let scope = RoutingScope {
            groups: &self.groups,
            shadowing: &shadowing,
        };
        let mut query = RoutingRequest {
            resolved_model: view.aliases.get(model).unwrap_or(model),
            strategy,
            bindings: None,
        };
        let selected = resolve(&mut self.dispatch, &mut query, &scope).strategy;
        if synchronous && selected == Strategy::Lar1 {
            return sync_deployment()
                .map(|never| match never {})
                .map_err(|error| PyNotImplementedError::new_err(error.to_string()));
        }
        if matches!(
            selected,
            Strategy::UsageBasedRouting
                | Strategy::UsageBasedRoutingV2
                | Strategy::CostBasedRouting
        ) {
            view.facts.input_token_count = count(&view.live.session, &view.facts).await?;
        }
        let routing = StrategyRoute {
            dispatch: &mut self.dispatch,
            override_strategy: strategy,
            scope,
        };
        view.run(routing, selected, synchronous).await
    }
}

impl View {
    async fn run(
        &self,
        mut routing: StrategyRoute<'_>,
        selected: Strategy,
        synchronous: bool,
    ) -> Result<String, PyErr> {
        let mut policy = RoutePolicy::default();
        policy.prompt.request_kwargs = (!synchronous).then_some(&self.options.prompt);
        let context = RouteContext {
            request: &self.request(),
            services: self.live.services.as_ref(),
            limits: &self.live.limits,
            params: &self.live.params,
            policy,
            clients: None,
            catalog: Some(&self.snapshot),
        };
        let failed = |error| routing_error(&self.model, &error);
        let resolved = {
            let resolver = CatalogResolver {
                catalog: &self.snapshot,
                model_group_alias: &self.aliases,
                model_alias_map: &BTreeMap::new(),
                view: self,
            };
            pipeline::prepare(&resolver, &context, &mut routing).map_err(failed)?
        };
        if selected == Strategy::Lar1 || (synchronous && selected == Strategy::CostBasedRouting) {
            let rows = pipeline::healthy::pool(&context, resolved)
                .await
                .map_err(failed)?;
            return self.classify(&rows, synchronous);
        }
        let mut random = (self.live.random)()?;
        let answer = pipeline::route(&context, routing.dispatch, resolved, &mut random)
            .await
            .map_err(failed)?;
        encode(&answer.deployment.to_json())
    }

    fn classify(&self, rows: &[DeploymentSpec], synchronous: bool) -> Result<String, PyErr> {
        if synchronous {
            let ids = deployment_ids(rows);
            let services = &self.live.services;
            let delay = services.min_cooldown(&ids);
            let cooling = services.cooldown_list();
            let error = NoDeployment::new(self.model.clone(), delay, false, cooling, ids);
            return Err(routing_error(&self.model, &RoutingError::from(error)));
        }
        let target = self.lar1.target(&self.options.metadata()?);
        let row = pick(rows, target)
            .and_then(|(index, _)| rows.get(index))
            .ok_or_else(|| invalid("no available deployment"))?;
        encode(&row.to_json())
    }

    fn request(&self) -> RouteRequest<'_> {
        let options = &self.options;
        let model = &self.model;
        let group = self.aliases.get(model).unwrap_or(model);
        RouteRequest {
            model,
            facts: &self.facts,
            authority: Authority {
                team_id: options.team(),
                proxy_admin: false,
            },
            environment: self.live.config.environment.as_deref(),
            specific_deployment: self.specific,
            affinity: None,
            excluded_deployment_ids: &options.excluded,
            retry_skipped_deployment_ids: &options.skipped,
            scoped_weights: options.weights.as_ref().and_then(|table| table.get(group)),
        }
    }
}
