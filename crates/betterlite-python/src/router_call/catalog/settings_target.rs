use super::{Arc, BTreeMap, DeploymentSpec, Display, Edit, JsonValue, Live, NativeRouter};
use super::{PyResult, SelectorArgs, Serialize, Strategy, checked};
use betterlite_config::sections::deployment_catalog::GroupAlias;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::lar1_routing::{strategy::Lar1Strategy, thresholds::ThresholdArgs};
use betterlite_router::model_catalog_lookup::alias;
use betterlite_router::model_catalog_lookup::{cache::CacheClear as _, lookup::CatalogLookup};
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;
use betterlite_router::router_runtime_settings::{SettingsView, applied::AppliedSettings};
use betterlite_router::routing_groups::group::{RoutingGroup, parse_routing_groups};
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::static_eligibility::optional::{EnabledChecks, OptionalPreCallCheck};
use betterlite_router::strategy_dispatch::args::{LatencyArgs, UsageArgs};
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::{groups::GroupStrategy, types::ArgsUpdate};
use betterlite_router_ports::proxy_router::indexes::RouterIndexes;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::Deserialize;
use std::{iter, sync::PoisonError};
type Values = BTreeMap<String, JsonValue>;
pub(super) fn startup(router: &NativeRouter, allowed: Option<u32>) -> PyResult<Values> {
    let retries = &router.endpoints.fallbacks;
    let config = &router.endpoints.parts.completion.settings;
    let cooldown = router.caches.cooldowns.applied.cooldown_time();
    let context = fallback_list(&config.context_window_fallbacks)?;
    let policy = checked(serde_json::to_value(&retries.policies.global))?;
    let mut values = routing_defaults();
    let mut put = |name: &str, value| values.insert(name.to_owned(), value);
    put("num_retries", JsonValue::from(retries.num_retries));
    put("retry_policy", policy);
    put("allowed_fails", JsonValue::from(allowed));
    put("timeout", JsonValue::from(retries.timeouts.timeout.0));
    put("cooldown_time", JsonValue::from(cooldown.0));
    put("fallbacks", fallback_list(&config.fallbacks)?);
    put("context_window_fallbacks", context);
    Ok(values)
}
fn failure(name: &str, error: &dyn Display) -> RouterSettingsError {
    RouterSettingsError::Target {
        name: name.to_owned(),
        message: error.to_string(),
    }
}
type Update<T = ()> = Result<T, RouterSettingsError>;
#[derive(Clone)]
pub(super) struct Sources {
    pub(super) live: Arc<Live>,
    pub(super) indexes: Arc<RouterIndexes>,
}
impl Sources {
    pub(super) fn lookup<'db>(&'db self, db: &'db DeploymentCatalog) -> CatalogLookup<'db> {
        CatalogLookup {
            catalog: db,
            inferred_provider: &*self.live.router.inferred,
            routing_groups: &self.indexes.routing_groups,
            model_group_alias: &self.indexes.aliases,
        }
    }
    fn refresh_shadowing(&mut self) {
        let catalog = self.live.router.catalog_snapshot();
        let names = catalog.name_index.keys().cloned().collect();
        let targets = self.indexes.alias_targets();
        let current = Arc::make_mut(&mut self.indexes);
        current.routing_groups.replace_aliases(&names, targets);
        self.install();
    }
    fn install(&self) {
        let router = &self.live.router;
        let indexes = router.indexes.write();
        *indexes.unwrap_or_else(PoisonError::into_inner) = Arc::clone(&self.indexes);
        router.access_groups.clear();
        router.group_info.clear();
    }
}
pub(super) struct Target {
    pub(super) data: Sources,
    pub(super) strategy: Strategy,
    pub(super) dispatch: StrategyDispatch,
    pub(super) lar1: Lar1Strategy,
    pub(super) group_args: GroupArgs,
    checks: EnabledChecks,
    pub(super) pending_args: Option<JsonValue>,
    pub(super) view: SettingsView,
}
impl Target {
    pub(super) fn new(live: Live) -> PyResult<Self> {
        let strategy = Strategy::SimpleShuffle;
        Ok(Self {
            strategy,
            dispatch: checked(StrategyDispatch::new(strategy, None))?,
            data: Sources {
                indexes: live.router.indexes_snapshot(),
                live: Arc::new(live),
            },
            lar1: Lar1Strategy::default(),
            checks: EnabledChecks::default(),
            pending_args: None,
            group_args: BTreeMap::new(),
            view: SettingsView::default(),
        })
    }
    pub(super) fn edit(&mut self, edit: Edit) -> PyResult<Option<DeploymentSpec>> {
        let result = self.data.live.apply(edit)?;
        if !self.view.routing_groups.is_empty() {
            self.data.refresh_shadowing();
        }
        Ok(result)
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
        let args = self.pending_args.take().unwrap_or_default();
        let supplied = selector_args(self.strategy, &args)?;
        match self.dispatch.apply_updated_args(supplied) {
            ArgsUpdate::Lar1Delegated => self.apply_lar1((!args.is_null()).then_some(&args)),
            ArgsUpdate::KeptPrevious { error } => {
                tracing::warn!("{error}");
                Ok(())
            }
            ArgsUpdate::Rebuilt { .. } | ArgsUpdate::NoSelector => Ok(()),
        }
    }
    fn apply_lar1(&mut self, args: Option<&JsonValue>) -> Update {
        let decoded = args.map(Confidence::deserialize).transpose();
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
        let snapshot = self.data.live.router.catalog_snapshot();
        let names = &snapshot.name_index.keys().cloned().collect();
        let parsed = parse_routing_groups(raw.as_deref(), names).map_err(failed)?;
        let targets = self.data.indexes.alias_targets();
        let (mut rows, mut args) = (Vec::new(), GroupArgs::new());
        for (group, row) in parsed.groups.iter().zip(raw.unwrap_or_default()) {
            rows.push(dump(group, row, &mut args)?);
        }
        let built = RoutingGroupIndex::build(parsed.groups, names, &targets).map_err(failed)?;
        for warning in parsed.warnings.iter().chain(&built.warnings) {
            tracing::warn!("{warning}");
        }
        let empty = StrategyDispatch::new(self.strategy, None);
        let mut check = empty.map_err(|error| failure(ARGS, &error))?;
        let index = built.index;
        let routes = index.dispatch_groups(&mut check, &|row| args.get(&row.group_name).copied());
        routes.map_err(failed)?;
        self.view.routing_groups = rows;
        self.group_args = args;
        Arc::make_mut(&mut self.data.indexes).routing_groups = index;
        self.data.install();
        Ok(())
    }
    fn publish(&mut self, values: &Values) -> Update {
        // Alias targets and tag prefixes are literal even when they start with "os.environ/".
        let mut settings = values.clone();
        let raw = settings.remove("model_group_alias");
        let prefix = settings.remove("tag_routing_prefix").unwrap_or_default();
        let mut applied = AppliedSettings::from_values(&settings)?;
        let parsed = Option::<String>::deserialize(prefix)
            .map_err(|error| failure("tag_routing_prefix", &error))?;
        applied.tag_routing_prefix = Some(parsed.unwrap_or_default());
        if let Some(value) = raw {
            let targets = aliases(&value)?;
            let updated = alias::from_config(&targets);
            if self.data.indexes.aliases.as_slice() != updated.as_slice() {
                Arc::make_mut(&mut self.data.indexes).aliases = updated;
                self.data.refresh_shadowing();
            }
            applied.model_group_alias = Some(targets);
        }
        if let Some(list) = &mut applied.optional_pre_call_checks {
            *list = self.checks.checks.iter().copied().collect();
        }
        let current = self.data.live.router.applied.write();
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
#[derive(Deserialize)]
#[serde(untagged)]
enum RuntimeAlias {
    Name(String),
    Item { model: String, hidden: bool },
}
fn aliases(value: &JsonValue) -> Update<IndexMap<String, GroupAlias>> {
    let raw = Option::<IndexMap<String, RuntimeAlias>>::deserialize(value)
        .map_err(|error| failure("model_group_alias", &error))?;
    let targets = raw.unwrap_or_default().into_iter().map(|(name, target)| {
        let (model, hidden) = match target {
            RuntimeAlias::Name(model) => (model, false),
            RuntimeAlias::Item { model, hidden } => (model, hidden),
        };
        (name, GroupAlias { model, hidden })
    });
    Ok(targets.collect())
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
fn routing_defaults() -> Values {
    let empty = JsonValue::Object(iter::empty().collect());
    let strategy = Strategy::SimpleShuffle.wire_name();
    let defaults = [
        ("routing_strategy", JsonValue::from(strategy)),
        (ARGS, empty.clone()),
        ("model_group_alias", empty.clone()),
        ("model_group_retry_policy", empty),
        ("retry_after", JsonValue::from(0_i64)),
        ("tag_routing_prefix", JsonValue::from("")),
        ("enable_weighted_failover", JsonValue::Bool(false)),
        ("enable_tag_filtering", JsonValue::Bool(false)),
    ];
    Values::from(defaults.map(|(key, value)| (key.to_owned(), value)))
}
fn fallback_list(rows: &Json) -> PyResult<JsonValue> {
    if rows == &Json::Null {
        return Ok(JsonValue::Array(Vec::new()));
    }
    checked(serde_json::to_value(rows))
}
