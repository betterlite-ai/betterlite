use super::edits::Live;
use super::request::{Options, Selection, choose, count, limit, routing_error, select_healthy};
use super::{NativeRouterCatalog, arguments, encode, invalid};
use Strategy::{ProviderBudgetRouting, UsageBasedRouting};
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
use betterlite_router::model_catalog_lookup::{alias::AliasMap, listing::get_all_deployments};
use betterlite_router::model_group_usage::access_filter as access;
use betterlite_router::retry_policy::fallback::first_default_fallback;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::pipeline::{self, Resolved, StrategyRoute, healthy};
use betterlite_router::router_core::route::{RouteContext as Context, RoutePolicy, RouteRequest};
use betterlite_router::router_core::services::{
    Cancelled, CoolingDeploymentsFuture as Cooling, RouteServices,
};
use betterlite_router::routing_groups::{index::RoutingGroupIndex, priority::prioritized};
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::strategy::StrategyContext;
use betterlite_router::strategy_dispatch::groups::{RoutingGroups, RoutingScope};
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy as Strategy;
use betterlite_router::strategy_dispatch::types::{Resolution, StrategyOverride};
use betterlite_router::tag_routing::deployment::TagDeployment;
use betterlite_router::tag_routing::service::{TagPolicy, TagRequest, TagRouter};
use betterlite_router::tag_routing::{error::TagRoutingError, request::RequestKwargs};
use pyo3::{PyResult, exceptions::PyNotImplementedError};
use serde::Deserialize as _;
use std::{collections::BTreeMap, mem::replace, sync::Arc};
use tokio::sync::OnceCell;
type Reply = PyResult<String>;
type Rows = Vec<DeploymentSpec>;
type Pool = Result<Rows, LookupError>;
struct View {
    live: Arc<Live>,
    snapshot: Arc<DeploymentCatalog>,
    aliases: BTreeMap<String, String>,
    alias_map: AliasMap,
    disabled: bool,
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
        let mut rows = Vec::new();
        for name in &group.models {
            for mut row in get_all_deployments(&self.snapshot, name, None, team_id) {
                let internal = replace(&mut row.model_name, name.clone());
                let mut ordered = prioritized(group, &row);
                ordered.model_name = internal;
                rows.push(ordered);
            }
        }
        Some(rows)
    }
    fn filter_access_groups(&self, model: &str, deployments: Rows, team_id: Option<&str>) -> Rows {
        let primary = self.options.grants("metadata");
        let secondary = self.options.grants("litellm_metadata");
        let grants = access::AccessFilterRequest {
            model,
            team_id,
            deployments: &deployments,
            metadata: primary.as_ref(),
            litellm_metadata: secondary.as_ref(),
        };
        let router = &self.live.router;
        let mut lookup = router.catalog_queries(&self.snapshot).lookup;
        lookup.routing_groups = &self.groups;
        lookup.model_group_alias = &self.alias_map;
        access::filter_by_access_groups(&grants, &router.access_groups, &lookup).unwrap_or_default()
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
    fn cooling_deployments<'read>(&'read self, ids: &'read [String]) -> Cooling<'read> {
        self.live.services.cooling_deployments(ids)
    }
    fn filter_deployments(&self, deployments: Rows) -> Result<Rows, Cancelled> {
        let resolved = self
            .fallback
            .get()
            .map_or_else(|| self.group(false), String::as_str);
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
        let raw = settings.get("fallbacks").unwrap_or(&JsonValue::Null);
        let fallbacks = Option::<Vec<_>>::deserialize(raw).map_err(invalid)?;
        let active = target.dispatch.state().selector.map(|current| current.args);
        let mut dispatch = StrategyDispatch::new(target.strategy, active).map_err(invalid)?;
        let args = &target.group_args;
        let index = &target.groups;
        let built = index.dispatch_groups(&mut dispatch, &|row| args.get(&row.group_name).copied());
        Ok(Self {
            dispatch,
            groups: built.map_err(invalid)?,
            view: View {
                strategy: target.strategy,
                disabled: request.disable_token_counter,
                alias_map: target.aliases.clone(),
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
        let override_strategy = text.map_or(StrategyOverride::Absent, StrategyOverride::Text);
        let groups = &self.groups;
        let scope = RoutingScope { groups, shadowing };
        let mut routing = StrategyRoute {
            dispatch: &mut self.dispatch,
            override_strategy,
            scope,
        };
        let legacy = matches!(view.strategy, UsageBasedRouting | ProviderBudgetRouting);
        let sync = synchronous || legacy;
        if sync && view.strategy == Strategy::Lar1 {
            return sync_deployment()
                .map(|never| match never {})
                .map_err(|error| PyNotImplementedError::new_err(error.to_string()));
        }
        let mut choice = (!sync && view.strategy != Strategy::Lar1)
            .then(|| choose(&mut routing, view.group(false)))
            .transpose()?;
        let lookup = CatalogResolver {
            catalog: &view.snapshot,
            model_group_alias: &view.aliases,
            model_alias_map: &BTreeMap::new(),
            view,
        };
        let request = view.request(sync);
        let context = view.context(&request, sync);
        let resolved = pipeline::prepare(&lookup, &context, &mut routing)
            .map_err(|error| routing_error(&view.model, &error))?;
        if sync {
            choice = Some(choose(&mut routing, view.group(true))?);
        }
        Ok(self.run(resolved, choice, sync))
    }
    async fn run(mut self, resolved: Resolved, choice: Option<Resolution>, sync: bool) -> Reply {
        let view = &mut self.view;
        let mode = choice.as_ref().map_or(view.strategy, |plan| plan.strategy);
        if !view.disabled {
            view.facts.input_token_count = count(&view.live, &view.facts, mode).await;
        }
        if sync {
            view.facts.tools.clear();
        }
        let input = view.facts.input.take();
        view.facts.input = input.or_else(|| view.options.input.take());
        let request = view.request(sync);
        let context = view.context(&request, sync);
        let pool = healthy::pool(&context, resolved).await;
        let rows = pool.map_err(|error| {
            if let Some(mismatch) = view.mismatch.get() {
                return invalid(mismatch);
            }
            if let RoutingError::NoDeployment(reason) = &error {
                return limit(&view.live, &view.snapshot, &reason.model);
            }
            routing_error(&view.model, &error)
        })?;
        let Some(resolution) = choice.as_ref() else {
            return view.classify(&rows);
        };
        let selector = StrategyContext {
            deployments: &rows,
            model_group: if sync { view.group(true) } else { &view.model },
            route: &context,
            dispatch: &mut self.dispatch,
            resolution,
        };
        let pinned = view.options.pinned;
        select_healthy(&view.live, &view.snapshot, selector, sync, pinned).await
    }
}
impl View {
    fn group(&self, sync: bool) -> &str {
        let fallback = self.fallback.get().filter(|_| sync);
        let name = fallback.unwrap_or(&self.model);
        self.aliases.get(name).unwrap_or(name)
    }
    fn context<'ctx>(&'ctx self, request: &'ctx RouteRequest<'ctx>, sync: bool) -> Context<'ctx> {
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
    fn classify(&self, rows: &[DeploymentSpec]) -> Reply {
        let target = self.lar1.target(&self.options.metadata()?);
        let choice = pick(rows, target).and_then(|(index, _)| rows.get(index));
        let row = choice.ok_or_else(|| invalid("no available deployment"))?;
        encode(&row.to_json())
    }
    fn request(&self, sync: bool) -> RouteRequest<'_> {
        let options = &self.options;
        let group = self.group(sync);
        RouteRequest {
            model: &self.model,
            facts: &self.facts,
            authority: Authority {
                team_id: options.team(),
                proxy_admin: false,
            },
            environment: self.live.config.environment.as_deref(),
            specific_deployment: self.specific,
            affinity: None,
            excluded_deployment_ids: options.excluded.as_deref().unwrap_or_default(),
            retry_skipped_deployment_ids: options.skipped.as_deref().unwrap_or_default(),
            scoped_weights: options.weights.as_ref().and_then(|table| table.get(group)),
        }
    }
}
