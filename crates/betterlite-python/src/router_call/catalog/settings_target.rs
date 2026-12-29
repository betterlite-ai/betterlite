use super::{Arc, BTreeMap, DeploymentSpec, Display, Edit, JsonValue, Live, NativeRouter};
use super::{PyResult, Python, SelectorArgs, Serialize, Strategy, invalid};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::lar1_routing::{strategy::Lar1Strategy, thresholds::ThresholdArgs};
use betterlite_router::model_catalog_lookup::alias::{AliasMap, AliasTarget};
use betterlite_router::model_catalog_lookup::cache::CacheClear as _;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;
use betterlite_router::router_runtime_settings::{SettingsView, applied::AppliedSettings};
use betterlite_router::routing_groups::group::{RoutingGroup, parse_routing_groups};
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::static_eligibility::optional::{EnabledChecks, OptionalPreCallCheck};
use betterlite_router::strategy_dispatch::args::{LatencyArgs, UsageArgs};
use betterlite_router::strategy_dispatch::groups::GroupStrategy;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::types::ArgsUpdate;
use pyo3::types::PyAnyMethods as _;
use rust_decimal::Decimal;
use serde::Deserialize;
use std::{mem::take, sync::PoisonError};
type Values = BTreeMap<String, JsonValue>;
pub(super) fn startup(router: &NativeRouter, allowed: Option<u32>) -> PyResult<Values> {
    let retries = &router.endpoints.fallbacks;
    let config = &router.endpoints.parts.completion.settings;
    let fails = Python::attach(|py| -> PyResult<u32> {
        let modules = py.import("sys")?.getattr("modules")?;
        let sdk = modules.call_method1("get", ("betterlite",))?;
        match allowed {
            Some(value) => Ok(value),
            None if sdk.is_none() => Ok(3),
            None => sdk.getattr("allowed_fails")?.extract(),
        }
    })?;
    let empty = Json::List(Vec::new());
    let chains = |rows| if rows == &Json::Null { &empty } else { rows };
    serde_json::from_value(serde_json::json!({
        "routing_strategy":"simple-shuffle", "routing_strategy_args":{}, "retry_after":0_i64,
        "model_group_alias":{}, "model_group_retry_policy":{}, "tag_routing_prefix":"",
        "enable_weighted_failover":false, "enable_tag_filtering":false,
        "num_retries":retries.num_retries, "timeout":retries.timeouts.timeout.0,
        "allowed_fails":fails, "cooldown_time":router.caches.cooldowns.applied.cooldown_time().0,
        "retry_policy":retries.policies.global, "fallbacks": chains(&config.fallbacks),
        "context_window_fallbacks": chains(&config.context_window_fallbacks)
    }))
    .map_err(invalid)
}
fn failure(name: &str, error: &dyn Display) -> RouterSettingsError {
    RouterSettingsError::Target {
        name: name.to_owned(),
        message: error.to_string(),
    }
}
type Update<T = ()> = Result<T, RouterSettingsError>;
pub(super) struct Target {
    pub(super) live: Arc<Live>,
    pub(super) strategy: Strategy,
    pub(super) dispatch: StrategyDispatch,
    pub(super) lar1: Lar1Strategy,
    pub(super) groups: RoutingGroupIndex,
    pub(super) aliases: AliasMap,
    pub(super) group_args: GroupArgs,
    checks: EnabledChecks,
    pub(super) pending: Values,
    pub(super) view: SettingsView,
}
impl Target {
    pub(super) fn new(live: Live) -> PyResult<Self> {
        let strategy = Strategy::SimpleShuffle;
        let dispatch = StrategyDispatch::new(strategy, None).map_err(invalid)?;
        Ok(Self {
            strategy,
            dispatch,
            groups: live.router.routing_groups.clone(),
            aliases: live.router.aliases.clone(),
            live: Arc::new(live),
            lar1: Lar1Strategy::default(),
            checks: EnabledChecks::default(),
            pending: BTreeMap::new(),
            group_args: BTreeMap::new(),
            view: SettingsView::default(),
        })
    }
    pub(super) fn edit(&mut self, edit: Edit) -> PyResult<Option<DeploymentSpec>> {
        let result = self.live.apply(edit)?;
        if !self.view.routing_groups.is_empty() {
            let groups = JsonValue::Array(self.view.routing_groups.clone());
            self.init_routing_groups(Some(&groups)).map_err(invalid)?;
        }
        Ok(result)
    }
    pub(super) fn lookup<'db>(&'db self, db: &'db DeploymentCatalog) -> CatalogLookup<'db> {
        let mut lookup = self.live.router.catalog_queries(db).lookup;
        lookup.model_group_alias = &self.aliases;
        lookup.routing_groups = &self.groups;
        lookup
    }
}
impl RouterSettingsTarget for Target {
    fn set_optional_pre_call_checks(&mut self, checks: &JsonValue) -> Update {
        let names = Option::<Vec<String>>::deserialize(checks)
            .map_err(|error| failure("optional_pre_call_checks", &error))?;
        let requested = names.as_deref().map(OptionalPreCallCheck::listed);
        self.checks.replace(requested.as_deref());
        Ok(())
    }
    fn init_routing_strategy(&mut self, strategy: &JsonValue, args: &JsonValue) -> Update {
        let failed = |error| failure("routing_strategy", &error);
        let name = Option::<&str>::deserialize(strategy)
            .map_err(|error| failure("routing_strategy", &error))?;
        let parsed = Strategy::parse(name.unwrap_or("simple-shuffle")).map_err(failed)?;
        let params = selector_args(parsed, args)?;
        self.dispatch.init(parsed, params).map_err(failed)?;
        self.strategy = parsed;
        Ok(())
    }
    fn apply_updated_strategy_args(&mut self) -> Update {
        let args = self.pending.remove(ARGS).unwrap_or_default();
        let supplied = selector_args(self.strategy, &args)?;
        match self.dispatch.apply_updated_args(supplied) {
            ArgsUpdate::Lar1Delegated => self.apply_lar1(Some(&args)),
            ArgsUpdate::KeptPrevious { error } => {
                tracing::warn!("{error}");
                Ok(())
            }
            ArgsUpdate::Rebuilt { .. } | ArgsUpdate::NoSelector => Ok(()),
        }
    }
    fn apply_lar1(&mut self, args: Option<&JsonValue>) -> Update {
        let raw = args.filter(|value| !value.is_null());
        let decoded = raw.map(Confidence::deserialize).transpose();
        let thresholds = decoded.map_err(|error| failure(ARGS, &error))?;
        let lar1 = Lar1Strategy::new(thresholds.as_ref()).map_err(|err| failure("lar1", &err))?;
        let init = self.dispatch.init(Strategy::Lar1, None);
        init.map_err(|error| failure("lar1", &error))?;
        self.strategy = Strategy::Lar1;
        self.lar1 = lar1;
        Ok(())
    }
    fn init_routing_groups(&mut self, input: Option<&JsonValue>) -> Update {
        let failed = |error| failure("routing_groups", &error);
        let raw = Option::<Vec<_>>::deserialize(input.unwrap_or(&JsonValue::Null))
            .map_err(|error| failure("routing_groups", &error))?;
        let snapshot = self.live.router.catalog_snapshot();
        let names = &snapshot.name_index.keys().cloned().collect();
        let parsed = parse_routing_groups(raw.as_deref(), names).map_err(failed)?;
        if let Some(value) = self.pending.get("model_group_alias") {
            self.aliases = aliases(value)?;
        }
        let targets = resolved(&self.aliases);
        let mut rows = Vec::new();
        let mut args = GroupArgs::new();
        for (group, row) in parsed.groups.iter().zip(raw.unwrap_or_default()) {
            rows.push(dump(group, row, &mut args)?);
        }
        let mut groups = parsed.groups;
        // Only catalog and alias refreshes run outside the settings initialization pass.
        groups.retain(|group| {
            let key = &group.group_name;
            let priority = group.routing_strategy == GroupStrategy::Priority;
            let shadow = names.contains(key) || targets.contains_key(key);
            !(self.pending.is_empty() && priority && shadow)
        });
        let built = RoutingGroupIndex::build(groups, names, &targets).map_err(failed)?;
        for warning in parsed.warnings.iter().chain(&built.warnings) {
            tracing::warn!("{warning}");
        }
        let empty = StrategyDispatch::new(self.strategy, None);
        let mut check = empty.map_err(|error| failure(ARGS, &error))?;
        let index = built.index;
        let routes = index.dispatch_groups(&mut check, &|row| args.get(&row.group_name).copied());
        routes.map_err(failed)?;
        self.view.routing_groups = rows;
        self.groups = index;
        self.group_args = args;
        self.live.router.access_groups.clear();
        self.live.router.group_info.clear();
        Ok(())
    }
    fn publish(&mut self, values: &Values) -> Update {
        let changes = take(&mut self.pending);
        let key = "model_group_alias";
        if let Some(raw) = values.get(key).filter(|_| changes.contains_key(key)) {
            self.aliases = aliases(raw)?;
            let groups = JsonValue::Array(self.view.routing_groups.clone());
            self.init_routing_groups(Some(&groups))?;
        }
        let mut applied = AppliedSettings::from_values(values)?;
        if let Some(list) = &mut applied.optional_pre_call_checks {
            *list = self.checks.checks.iter().copied().collect();
        }
        let current = self.live.router.applied.write();
        *current.unwrap_or_else(PoisonError::into_inner) = Arc::new(applied);
        Ok(())
    }
}
const ARGS: &str = "routing_strategy_args";
#[derive(Deserialize, Serialize)]
#[serde(remote = "LatencyArgs", default = "LatencyArgs::default")]
struct Latency {
    #[serde(rename = "ttl")]
    ttl_seconds: f64,
    lowest_latency_buffer: f64,
    max_latency_list_size: u32,
    ttft_percentile: Option<f64>,
}
#[derive(Serialize)]
pub(super) struct LatencyView(#[serde(with = "Latency")] pub(super) LatencyArgs);
#[derive(Deserialize)]
#[serde(remote = "UsageArgs", default = "UsageArgs::default")]
struct Usage {
    #[serde(rename = "ttl")]
    ttl_seconds: i64,
}
fn selector_args(strategy: Strategy, args: &JsonValue) -> Update<Option<SelectorArgs>> {
    if args.is_null() {
        return Ok(None);
    }
    let decoded = match SelectorArgs::defaults_for(strategy) {
        SelectorArgs::Latency(_) => Latency::deserialize(args).map(SelectorArgs::Latency),
        SelectorArgs::Usage(_) => Usage::deserialize(args).map(SelectorArgs::Usage),
        SelectorArgs::Fixed => return Ok(None),
    };
    decoded.map(Some).map_err(|error| failure(ARGS, &error))
}
#[derive(Deserialize)]
#[serde(remote = "ThresholdArgs")]
struct Confidence {
    #[serde(rename = "confidence_threshold_low")]
    low: Option<Decimal>,
    #[serde(rename = "confidence_threshold_medium")]
    medium: Option<Decimal>,
    #[serde(rename = "confidence_threshold_high")]
    high: Option<Decimal>,
}
fn aliases(value: &JsonValue) -> Update<AliasMap> {
    let rows = Option::<JsonObject>::deserialize(value)
        .map_err(|error| failure("model_group_alias", &error))?;
    let mut result = AliasMap::new();
    for (name, entry) in rows.unwrap_or_default() {
        let target = match entry {
            Json::Text(model) => AliasTarget::Name(model),
            Json::Object(mut item) => AliasTarget::Item {
                model: item.shift_remove("model"),
                hidden: item.shift_remove("hidden"),
            },
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => {
                AliasTarget::Unsupported(entry)
            }
        };
        result.insert(name, target);
    }
    Ok(result)
}
pub(super) fn resolved(aliases: &AliasMap) -> BTreeMap<String, String> {
    let items = aliases.iter();
    let targets = items.filter_map(|(key, item)| Some((key.clone(), item.resolved()?.to_owned())));
    targets.collect()
}
type GroupArgs = BTreeMap<String, SelectorArgs>;
fn dump(group: &RoutingGroup, mut row: JsonObject, args: &mut GroupArgs) -> Update<JsonValue> {
    row.retain(|name, value| match name.as_str() {
        "group_name" | "models" | "routing_strategy" | ARGS => true,
        "model_priorities" => *value != Json::Null,
        _ => false,
    });
    let field = row.entry(ARGS.to_owned()).or_insert(Json::Null);
    if let GroupStrategy::Routing(strategy) = group.routing_strategy {
        let value = serde_json::to_value(field).map_err(|error| failure(ARGS, &error))?;
        if let Some(decoded) = selector_args(strategy, &value)? {
            args.insert(group.group_name.clone(), decoded);
        }
    }
    serde_json::to_value(row).map_err(|error| failure("routing_groups", &error))
}
