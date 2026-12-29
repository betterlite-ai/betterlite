use super::request::{Options, Selection, choose, count, limit, routing_error, select_healthy};
use super::settings_target::Sources;
use super::{Arc, BTreeMap, DeploymentSpec, JsonValue, NativeRouterCatalog};
use super::{PyResult, Reply, Strategy, checked, encode};
use Strategy::{ProviderBudgetRouting, UsageBasedRouting};
use betterlite_config::types::RouterFallback;
use betterlite_router::access_windows::reservation::reserved_deployments;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_catalog::error::CatalogLookupError as LookupError;
use betterlite_router::deployment_catalog::types::CandidateView;
use betterlite_router::deployment_catalog::{lookup::CatalogResolver, scope::litellm_model};
use betterlite_router::fallback_attempts::targets::target_model_group;
use betterlite_router::lar1_routing::strategy::{Lar1Strategy, pick, sync_deployment};
use betterlite_router::model_catalog_lookup::{alias::AliasTarget, listing::get_all_deployments};
use betterlite_router::model_group_usage::access_filter as access;
use betterlite_router::retry_policy::fallback::first_default_fallback;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::pipeline::{self, Resolved, StrategyRoute, healthy};
use betterlite_router::router_core::route::{RouteContext as Context, RoutePolicy, RouteRequest};
use betterlite_router::router_core::services::RouteServices;
use betterlite_router::router_core::services::{Cancelled, CoolingDeploymentsFuture as Cooling};
use betterlite_router::routing_groups::priority::prioritized;
use betterlite_router::static_eligibility::request::RequestFacts;
use betterlite_router::strategy::StrategyContext;
use betterlite_router::strategy_dispatch::groups::{RoutingGroups, RoutingScope};
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::types::{Resolution, StrategyOverride};
use betterlite_router::tag_routing::deployment::TagDeployment;
use betterlite_router::tag_routing::service::{TagPolicy, TagRequest, TagRouter};
use betterlite_router::tag_routing::{error::TagRoutingError, request::RequestKwargs};
use pyo3::exceptions::PyNotImplementedError;
use serde::Deserialize as _;
use std::mem::replace;
use tokio::sync::OnceCell;
type Rows = Vec<DeploymentSpec>;
type Pool = Result<Rows, LookupError>;
pub(super) struct View {
    pub(super) data: Sources,
    pub(super) snapshot: Arc<DeploymentCatalog>,
    aliases: BTreeMap<String, String>,
    disabled: bool,
    fallbacks: Vec<RouterFallback>,
    model: String,
    lar1: Lar1Strategy,
    options: Options,
    facts: RequestFacts,
    specific: bool,
    strategy: Strategy,
    tags: TagRouter,
    named: OnceCell<String>,
    global: BTreeMap<String, String>,
    mismatch: OnceCell<TagRoutingError>,
}
impl CandidateView for View {
    fn routing_group(&self, model: &str, team_id: Option<&str>) -> Option<Rows> {
        let group = self.data.indexes.routing_groups.callable_group(model)?;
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
        if !deployments.is_empty() {
            drop(self.named.set(model.to_owned()));
        }
        let [auth, sdk] = ["metadata", "litellm_metadata"].map(|key| self.options.grants(key));
        let grants = access::AccessFilterRequest {
            model,
            team_id,
            deployments: &deployments,
            metadata: auth.as_ref(),
            litellm_metadata: sdk.as_ref(),
        };
        let groups = &self.data.live.router.access_groups;
        let lookup = self.data.lookup(&self.snapshot);
        access::filter_by_access_groups(&grants, groups, &lookup).unwrap_or_default()
    }
    fn filter_reserved(&self, deployments: Rows, team_id: Option<&str>) -> Pool {
        let now = self.data.live.clock.now().to_utc();
        let zones = &self.data.live.timezones;
        reserved_deployments(self.source(), &deployments, team_id, now, zones)
    }
    fn default_fallback(&self) -> Option<String> {
        let target = first_default_fallback(&self.fallbacks)?;
        Some(target_model_group(target).to_owned())
    }
    fn inferred_provider(&self, model: &str) -> Option<String> {
        (self.data.live.router.inferred)(model)
    }
}
impl RouteServices for View {
    fn cooling_deployments<'read>(&'read self, ids: &'read [String]) -> Cooling<'read> {
        self.data.live.services.cooling_deployments(ids)
    }
    fn filter_deployments(&self, deployments: Rows) -> Result<Rows, Cancelled> {
        let model = self.common();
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
        let fallbacks = checked(Option::<Vec<_>>::deserialize(raw))?;
        let active = target.dispatch.state().selector.map(|current| current.args);
        let mut dispatch = checked(StrategyDispatch::new(target.strategy, active))?;
        let data = &target.data;
        let (index, args) = (&data.indexes.routing_groups, &target.group_args);
        let built = index.dispatch_groups(&mut dispatch, &|row| args.get(&row.group_name).copied());
        Ok(Self {
            dispatch,
            groups: checked(built)?,
            view: View {
                strategy: target.strategy,
                disabled: request.disable_token_counter,
                data: data.clone(),
                tags: TagRouter { policy },
                named: OnceCell::new(),
                global: request.model_alias_map,
                mismatch: OnceCell::new(),
                lar1: target.lar1.clone(),
                facts: options.inputs(request.messages, request.input),
                options,
                specific: request.specific_deployment.unwrap_or_default(),
                snapshot: data.live.router.catalog_snapshot(),
                aliases: data.indexes.alias_targets(),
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
        let mut routing = StrategyRoute {
            dispatch: &mut self.dispatch,
            override_strategy,
            scope: RoutingScope { groups, shadowing },
        };
        let delegated = matches!(view.strategy, UsageBasedRouting | ProviderBudgetRouting);
        let sync = synchronous || delegated;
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
            model_alias_map: &view.global,
            view,
        };
        let request = view.request(sync);
        let context = view.context(&request, sync);
        let resolved = pipeline::prepare(&lookup, &context, &mut routing)
            .map_err(|error| routing_error(view.source(), &error))?;
        if sync {
            choice = Some(choose(&mut routing, view.group(true))?);
        }
        Ok(self.run(resolved, choice, sync))
    }
    async fn run(mut self, resolved: Resolved, choice: Option<Resolution>, sync: bool) -> Reply {
        let view = &mut self.view;
        if sync {
            view.facts.tools.clear();
        }
        let request = view.request(sync);
        let rows = match healthy::pool(&view.context(&request, sync), resolved).await {
            Ok(rows) => rows,
            Err(RoutingError::NoDeployment(error)) => return limit(view, &error.model, false),
            Err(error) => {
                let tags = view.mismatch.get().cloned().map(RoutingError::TagRouting);
                return Err(routing_error(view.common(), &tags.unwrap_or(error)));
            }
        };
        let Some(resolution) = choice.as_ref() else {
            return view.classify(&rows);
        };
        let named = !view.specific && !view.snapshot.model_names.contains(&view.model);
        let pinned = !sync && view.options.pinned == Some(true);
        if let [row] = rows.as_slice()
            && (pinned || (named && row.id() == Some(view.model.as_str())))
        {
            return encode(&row.to_json());
        }
        let mode = resolution.strategy;
        if !(view.disabled || sync && mode == Strategy::CostBasedRouting) {
            view.facts.input_token_count = count(&view.data.live, &view.facts, mode).await?;
        }
        let dispatch_request = view.request(sync);
        let selector = StrategyContext {
            deployments: &rows,
            model_group: if sync { view.group(true) } else { &view.model },
            route: &view.context(&dispatch_request, sync),
            dispatch: &mut self.dispatch,
            resolution,
        };
        select_healthy(view, selector, sync).await
    }
}
impl View {
    pub(super) fn common(&self) -> &str {
        match self.named.get() {
            Some(name) => self.global.get(name).unwrap_or(name),
            None => self.source(),
        }
    }
    fn source(&self) -> &str {
        let (name, db) = (&self.model, &self.snapshot);
        let id = db.id_index.get(name);
        let common = self.named.get().or_else(|| self.aliases.get(name));
        match (self.specific, id.and_then(|index| db.models.get(*index))) {
            (true, _) => name,
            (false, Some(row)) if !db.model_names.contains(name) => litellm_model(row),
            (false, _) => common.unwrap_or(name),
        }
    }
    fn group(&self, sync: bool) -> &str {
        let name = if sync { self.common() } else { &self.model };
        let alias = self.data.indexes.aliases.get(name);
        alias.and_then(AliasTarget::resolved).unwrap_or(name)
    }
    fn context<'ctx>(&'ctx self, request: &'ctx RouteRequest<'ctx>, sync: bool) -> Context<'ctx> {
        let live = &self.data.live;
        Context {
            request,
            services: if sync { &*live.services } else { self },
            limits: &live.limits,
            params: &live.params,
            policy: RoutePolicy::default(),
            clients: None,
            catalog: Some(&self.snapshot),
        }
    }
    fn classify(&self, rows: &[DeploymentSpec]) -> Reply {
        let target = self.lar1.target(&self.options.metadata()?);
        let choice = pick(rows, target).and_then(|(index, _)| rows.get(index));
        let row = checked(choice.ok_or("no available deployment"))?;
        encode(&row.to_json())
    }
    fn request(&self, sync: bool) -> RouteRequest<'_> {
        let options = &self.options;
        let group = self.group(sync);
        RouteRequest {
            model: &self.model,
            facts: &self.facts,
            authority: options.authority(),
            environment: self.data.live.config.environment.as_deref(),
            specific_deployment: self.specific,
            affinity: None,
            excluded_deployment_ids: options.excluded.as_deref().unwrap_or_default(),
            retry_skipped_deployment_ids: options.skipped.as_deref().unwrap_or_default(),
            scoped_weights: options.weights.as_ref().and_then(|table| table.get(group)),
        }
    }
}
