use super::edits::Live;
use super::request::{Options, Selection, choose, count, routing_error};
use super::{NativeRouterCatalog, arguments, encode, invalid};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::RouterFallback;
use betterlite_router::access_windows::reservation::reserved_deployments;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::error::CatalogLookupError as LookupError;
use betterlite_router::deployment_catalog::lookup::CatalogResolver;
use betterlite_router::deployment_catalog::types::{Authority, CandidateView};
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::fallback_attempts::targets::target_model_group;
use betterlite_router::lar1_routing::strategy::{Lar1Strategy, pick, sync_deployment};
use betterlite_router::model_catalog_lookup::listing::get_all_deployments;
use betterlite_router::retry_policy::fallback::first_default_fallback;
use betterlite_router::router_core::candidates::deployment_ids;
use betterlite_router::router_core::pipeline::{self, Resolved, StrategyRoute, healthy};
use betterlite_router::router_core::route::{
    RouteContext as Context, RoutePolicy, RouteRequest as Query,
};
use betterlite_router::router_core::services::{
    Cancelled, CoolingDeploymentsFuture as Cooling, RouteServices,
};
use betterlite_router::router_core::{error::RoutingError, no_deployment::NoDeployment};
use betterlite_router::routing_groups::{index::RoutingGroupIndex, priority::prioritized};
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::strategy_dispatch::groups::{RoutingGroups, RoutingScope};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy as Strategy;
use betterlite_router::strategy_dispatch::{service::StrategyDispatch, types::StrategyOverride};
use betterlite_router::tag_routing::deployment::TagDeployment;
use betterlite_router::tag_routing::service::{TagPolicy, TagRequest, TagRouter};
use betterlite_router::tag_routing::{error::TagRoutingError, request::RequestKwargs};
use pyo3::{PyResult, exceptions::PyNotImplementedError};
use std::{collections::BTreeMap, sync::Arc};
use tokio::sync::OnceCell;
type Reply = PyResult<String>;
type Rows = Vec<DeploymentSpec>;
type Pool = Result<Rows, LookupError>;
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
    strategy: Strategy,
    tags: TagRouter,
    fallback: OnceCell<String>,
    mismatch: OnceCell<TagRoutingError>,
}
impl CandidateView for View {
    fn routing_group(&self, model: &str, team_id: Option<&str>) -> Option<Rows> {
        let group = self.groups.callable_group(model)?;
        let members = group.models.iter();
        let db = &self.snapshot;
        let rows = members.flat_map(|name| get_all_deployments(db, name, None, team_id));
        Some(rows.map(|row| prioritized(group, &row)).collect())
    }
    fn filter_access_groups(&self, _: &str, deployments: Rows, _: Option<&str>) -> Rows {
        deployments
    }
    fn filter_reserved(&self, deployments: Rows, team_id: Option<&str>) -> Pool {
        let now = self.live.clock.now().to_utc();
        let zones = &self.live.timezones;
        reserved_deployments(&self.model, &deployments, team_id, now, zones)
    }
    fn default_fallback(&self) -> Option<String> {
        let target = first_default_fallback(&self.fallbacks)?;
        let name = target_model_group(target).to_owned();
        drop(self.fallback.set(name.clone()));
        Some(name)
    }
    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.live.router.inferred)(model)
    }
}
impl RouteServices for View {
    fn min_cooldown(&self, ids: &[String]) -> f64 {
        self.live.services.min_cooldown(ids)
    }
    fn cooldown_list(&self) -> Vec<String> {
        self.live.services.cooldown_list()
    }
    fn cooling_deployments<'read>(&'read self, ids: &'read [String]) -> Cooling<'read> {
        self.live.services.cooling_deployments(ids)
    }
    fn filter_deployments(&self, deployments: Rows) -> Result<Rows, Cancelled> {
        let resolved = self.group(true);
        let model = if self.specific { &self.model } else { resolved };
        let kwargs = RequestKwargs::from_object(&self.options.prompt, model);
        let configured = get_all_deployments(&self.snapshot, model, None, None);
        let group: Vec<_> = configured.iter().map(TagDeployment::from_spec).collect();
        let healthy: Vec<_> = deployments.iter().map(TagDeployment::from_spec).collect();
        let request = TagRequest {
            model,
            group: Some(&group),
            healthy: &healthy,
            kwargs: Some(&kwargs),
        };
        let filtered = self.tags.route(&request).map_err(|error| {
            drop(self.mismatch.set(error));
            Cancelled
        })?;
        let chosen = filtered.selected.into_iter();
        let selected = chosen.filter_map(|index| deployments.get(index).cloned());
        Ok(selected.collect())
    }
}
pub(super) struct Picker {
    dispatch: StrategyDispatch,
    groups: RoutingGroups,
    view: View,
}
impl Picker {
    pub(super) fn new(owner: &NativeRouterCatalog, request: Selection) -> PyResult<Self> {
        let target = &owner.target;
        let settings = &owner.settings.values;
        let mut options = request.request_kwargs.unwrap_or_default();
        let prefix = settings.get("tag_routing_prefix");
        let text = prefix.and_then(JsonValue::as_str).unwrap_or_default();
        let flag = settings.get("enable_tag_filtering");
        let policy = TagPolicy {
            enable_tag_filtering: flag.and_then(JsonValue::as_bool),
            routing_prefix: text.to_owned(),
            match_any: true,
        };
        let raw = settings.get("fallbacks").cloned().unwrap_or_default();
        let fallbacks: Option<Vec<_>> = serde_json::from_value(raw).map_err(invalid)?;
        let active = target.dispatch.state().selector.map(|current| current.args);
        let mut dispatch = StrategyDispatch::new(target.strategy, active).map_err(invalid)?;
        let args = &target.group_args;
        let index = &target.groups;
        let built =
            index.dispatch_groups(&mut dispatch, &|group| args.get(&group.group_name).copied());
        Ok(Self {
            dispatch,
            groups: built.map_err(invalid)?,
            view: View {
                strategy: target.strategy,
                tags: TagRouter { policy },
                fallback: OnceCell::new(),
                mismatch: OnceCell::new(),
                lar1: target.lar1.clone(),
                facts: options.inputs(request.messages, request.input),
                options,
                specific: request.specific_deployment.unwrap_or_default(),
                live: Arc::clone(&target.live),
                snapshot: target.live.router.catalog_snapshot(),
                aliases: arguments::resolved(&target.aliases),
                groups: index.clone(),
                model: request.model,
                fallbacks: fallbacks.unwrap_or_default(),
            },
        })
    }
    pub(super) fn select(mut self, synchronous: bool) -> PyResult<impl Future<Output = Reply>> {
        let view = &self.view;
        let names = view.snapshot.name_index.keys();
        let shadowing = &view.aliases.keys().chain(names).cloned().collect();
        let text = view.options.routing_strategy.as_deref();
        let strategy = text.map_or(StrategyOverride::Absent, StrategyOverride::Text);
        let groups = &self.groups;
        let scope = RoutingScope { groups, shadowing };
        let routing = StrategyRoute {
            dispatch: &mut self.dispatch,
            override_strategy: strategy,
            scope,
        };
        let legacy = matches!(
            view.strategy,
            Strategy::UsageBasedRouting | Strategy::ProviderBudgetRouting
        );
        let sync = synchronous || legacy;
        if sync && view.strategy == Strategy::Lar1 {
            return sync_deployment()
                .map(|never| match never {})
                .map_err(|error| PyNotImplementedError::new_err(error.to_string()));
        }
        let (resolved, mode) = view.prepare(routing, sync)?;
        Ok(self.run(resolved, mode, sync))
    }
    async fn run(mut self, resolved: Resolved, mode: Strategy, sync: bool) -> Reply {
        let view = &mut self.view;
        view.facts.input_token_count = count(&view.live, &view.facts, mode).await;
        let input = view.facts.input.take();
        view.facts.input = input.or_else(|| view.options.input.take());
        let request = view.request(sync);
        let context = view.context(&request, sync);
        let failed = |error| match view.mismatch.get() {
            Some(mismatch) => invalid(mismatch),
            None => routing_error(&view.model, &error),
        };
        if mode == Strategy::Lar1 || (sync && mode == Strategy::CostBasedRouting) {
            // Sync cost routing can return a named deployment but has no selector for a pool.
            let rows = healthy::pool(&context, resolved).await.map_err(failed)?;
            return view.classify(&rows, sync);
        }
        let mut random = (view.live.random)()?;
        let dispatch = &mut self.dispatch;
        let answer = pipeline::route(&context, dispatch, resolved, &mut random)
            .await
            .map_err(failed)?;
        encode(&answer.deployment.to_json())
    }
}
impl View {
    fn group(&self, sync: bool) -> &str {
        if let (true, Some(group)) = (sync, self.fallback.get()) {
            return group;
        }
        self.aliases.get(&self.model).unwrap_or(&self.model)
    }
    fn prepare(&self, mut route: StrategyRoute<'_>, sync: bool) -> PyResult<(Resolved, Strategy)> {
        let mut mapped = BTreeMap::new();
        let early = if sync {
            None
        } else {
            let group = self.group(false);
            // Async dispatch keeps the requested selector even when the catalog substitutes a fallback pool.
            if let Some(target) = first_default_fallback(&self.fallbacks) {
                mapped.insert(target_model_group(target).to_owned(), group.to_owned());
            }
            Some(choose(&mut route, self.strategy, group)?)
        };
        let lookup = CatalogResolver {
            catalog: &self.snapshot,
            model_group_alias: &self.aliases,
            model_alias_map: &mapped,
            view: self,
        };
        let request = self.request(sync);
        let context = self.context(&request, sync);
        let resolved = pipeline::prepare(&lookup, &context, &mut route)
            .map_err(|error| routing_error(&self.model, &error))?;
        let mode = match early {
            Some(strategy) => strategy,
            None => choose(&mut route, self.strategy, self.group(true))?,
        };
        Ok((resolved, mode))
    }
    fn context<'call>(&'call self, request: &'call Query<'call>, sync: bool) -> Context<'call> {
        let services: &dyn RouteServices = if sync { &*self.live.services } else { self };
        Context {
            request,
            services,
            limits: &self.live.limits,
            params: &self.live.params,
            policy: RoutePolicy::default(),
            clients: None,
            catalog: Some(&self.snapshot),
        }
    }
    fn classify(&self, rows: &[DeploymentSpec], synchronous: bool) -> Reply {
        if synchronous {
            if !self.specific
                && !self.snapshot.model_names.contains(&self.model)
                && let [row] = rows
                && row.id() == Some(self.model.as_str())
            {
                return encode(&row.to_json());
            }
            let ids = deployment_ids(rows);
            let services = &self.live.services;
            let delay = services.min_cooldown(&ids);
            let cooling = services.cooldown_list();
            let error = NoDeployment::new(self.model.clone(), delay, false, cooling, ids);
            return Err(routing_error(&self.model, &RoutingError::from(error)));
        }
        let target = self.lar1.target(&self.options.metadata()?);
        let choice = pick(rows, target).and_then(|(index, _)| rows.get(index));
        let row = choice.ok_or_else(|| invalid("no available deployment"))?;
        encode(&row.to_json())
    }
    fn request(&self, sync: bool) -> Query<'_> {
        let options = &self.options;
        let group = self.group(sync);
        Query {
            model: &self.model,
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
