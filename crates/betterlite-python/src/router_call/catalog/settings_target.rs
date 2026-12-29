use super::arguments::{self, selector_args};
use super::edits::{Edit, Live};
use super::{NativeRouter, encode, invalid};
use betterlite_config::sections::settings::JsonValue;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::lar1_routing::strategy::Lar1Strategy;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::model_catalog_lookup::{alias::AliasMap, cache::CacheClear as _};
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;
use betterlite_router::router_runtime_settings::{SettingsView, applied::AppliedSettings};
use betterlite_router::routing_groups::group::parse_routing_groups;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::static_eligibility::optional::{EnabledChecks, OptionalPreCallCheck};
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::{args::SelectorArgs, groups::GroupStrategy};
use betterlite_router::strategy_dispatch::{strategy::RoutingStrategy, types::ArgsUpdate};
use pyo3::{PyResult, Python, types::PyAnyMethods as _};
use serde::Deserialize as _;
use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::{fmt::Display, mem::take};
fn default_allowed_fails() -> PyResult<u32> {
    Python::attach(|py| {
        let modules = py.import("sys")?.getattr("modules")?;
        let sdk = modules.call_method1("get", ("betterlite",))?;
        if sdk.is_none() {
            return Ok(3);
        }
        sdk.getattr("allowed_fails")?.extract()
    })
}
pub(super) fn startup(
    router: &NativeRouter,
    allowed: Option<u32>,
) -> PyResult<BTreeMap<String, JsonValue>> {
    let retries = &router.endpoints.fallbacks;
    let config = &router.endpoints.parts.completion.settings;
    let policy = serde_json::to_value(&retries.policies.global).map_err(invalid)?;
    let fallbacks = |value| -> PyResult<JsonValue> {
        let rows = serde_json::to_value(value).map_err(invalid)?;
        Ok(if rows.is_null() {
            JsonValue::Array(Vec::new())
        } else {
            rows
        })
    };
    let timeout = retries.timeouts.timeout.0;
    let count = retries.num_retries;
    let delay = router.caches.cooldowns.applied.cooldown_time().0;
    let fails = allowed.map_or_else(default_allowed_fails, Ok)?;
    let empty = serde_json::to_value(BTreeMap::<String, String>::new()).map_err(invalid)?;
    let strategy = RoutingStrategy::SimpleShuffle.wire_name();
    let context = fallbacks(&config.context_window_fallbacks)?;
    let disabled = JsonValue::Bool(false);
    Ok(BTreeMap::from([
        ("fallbacks".to_owned(), fallbacks(&config.fallbacks)?),
        ("context_window_fallbacks".to_owned(), context),
        ("retry_policy".to_owned(), policy),
        ("num_retries".to_owned(), JsonValue::from(count)),
        ("timeout".to_owned(), JsonValue::from(timeout)),
        ("cooldown_time".to_owned(), JsonValue::from(delay)),
        ("allowed_fails".to_owned(), JsonValue::from(fails)),
        ("retry_after".to_owned(), JsonValue::from(0_i64)),
        ("routing_strategy".to_owned(), JsonValue::from(strategy)),
        ("routing_strategy_args".to_owned(), empty.clone()),
        ("model_group_alias".to_owned(), empty.clone()),
        ("model_group_retry_policy".to_owned(), empty),
        ("enable_tag_filtering".to_owned(), disabled.clone()),
        ("enable_weighted_failover".to_owned(), disabled),
        ("tag_routing_prefix".to_owned(), JsonValue::from("")),
    ]))
}
pub(super) fn failure<E>(name: &str, error: E) -> RouterSettingsError
where
    E: Display,
{
    RouterSettingsError::Target {
        name: name.to_owned(),
        message: error.to_string(),
    }
}
type Update = Result<(), RouterSettingsError>;
pub(super) struct Target {
    pub(super) live: Arc<Live>,
    pub(super) strategy: RoutingStrategy,
    pub(super) dispatch: StrategyDispatch,
    pub(super) lar1: Lar1Strategy,
    pub(super) groups: RoutingGroupIndex,
    pub(super) aliases: AliasMap,
    pub(super) group_args: BTreeMap<String, SelectorArgs>,
    checks: EnabledChecks,
    pub(super) pending: BTreeMap<String, JsonValue>,
    rows: Vec<JsonValue>,
}
impl Target {
    pub(super) fn new(live: Live) -> PyResult<Self> {
        let strategy = RoutingStrategy::SimpleShuffle;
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
            rows: Vec::new(),
        })
    }
    pub(super) fn edit(&mut self, edit: Edit) -> PyResult<Option<DeploymentSpec>> {
        let result = self.live.apply(edit)?;
        if !self.rows.is_empty() {
            let groups = JsonValue::Array(self.rows.clone());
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
    pub(super) fn view(&self) -> PyResult<SettingsView> {
        let args = self.dispatch.state().selector.map(|current| current.args);
        let encoded = match args {
            Some(SelectorArgs::Latency(value)) => Some(encode(&arguments::LatencyView(value))),
            Some(SelectorArgs::Usage(_) | SelectorArgs::Fixed) | None => None,
        };
        encoded.transpose().map(|text| SettingsView {
            routing_groups: self.rows.clone(),
            latency_routing_args: text,
        })
    }
}
impl RouterSettingsTarget for Target {
    fn set_optional_pre_call_checks(&mut self, checks: &JsonValue) -> Update {
        let names = Option::<Vec<String>>::deserialize(checks)
            .map_err(|error| failure("optional_pre_call_checks", error))?;
        let requested = names.as_deref().map(OptionalPreCallCheck::listed);
        self.checks.replace(requested.as_deref());
        Ok(())
    }
    fn init_routing_strategy(&mut self, strategy: &JsonValue, args: &JsonValue) -> Update {
        let name = Option::<String>::deserialize(strategy)
            .map_err(|error| failure("routing_strategy", error))?;
        let parsed = RoutingStrategy::parse(name.as_deref().unwrap_or("simple-shuffle"))
            .map_err(|error| failure("routing_strategy", error))?;
        self.dispatch
            .init(parsed, selector_args(parsed, args)?)
            .map_err(|error| failure("routing_strategy", error))?;
        self.strategy = parsed;
        Ok(())
    }
    fn apply_updated_strategy_args(&mut self) -> Update {
        let args = self.pending.remove(arguments::ARGS).unwrap_or_default();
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
        let thresholds = args
            .filter(|value| !value.is_null())
            .map(arguments::Confidence::deserialize)
            .transpose()
            .map_err(|error| failure(arguments::ARGS, error))?;
        let strategy =
            Lar1Strategy::new(thresholds.as_ref()).map_err(|error| failure("lar1", error))?;
        self.dispatch
            .init(RoutingStrategy::Lar1, None)
            .map_err(|error| failure("lar1", error))?;
        self.strategy = RoutingStrategy::Lar1;
        self.lar1 = strategy;
        Ok(())
    }
    fn init_routing_groups(&mut self, input: Option<&JsonValue>) -> Update {
        let failed = |error| failure("routing_groups", error);
        let raw = Option::<Vec<_>>::deserialize(input.unwrap_or(&JsonValue::Null))
            .map_err(|error| failure("routing_groups", error))?;
        let snapshot = self.live.router.catalog_snapshot();
        let names = &snapshot.name_index.keys().cloned().collect();
        let parsed = parse_routing_groups(raw.as_deref(), names).map_err(failed)?;
        if let Some(value) = self.pending.get("model_group_alias") {
            self.aliases = arguments::aliases(value)?;
        }
        let resolved = arguments::resolved(&self.aliases);
        let mut rows = Vec::new();
        let mut args = BTreeMap::new();
        for (group, row) in parsed.groups.iter().zip(raw.unwrap_or_default()) {
            rows.push(arguments::dump(group, row, &mut args)?);
        }
        let mut groups = parsed.groups;
        // Only catalog and alias refreshes run outside the settings initialization pass.
        if self.pending.is_empty() {
            groups.retain(|group| {
                group.routing_strategy != GroupStrategy::Priority
                    || !(names.contains(&group.group_name)
                        || resolved.contains_key(&group.group_name))
            });
        }
        let built = RoutingGroupIndex::build(groups, names, &resolved).map_err(failed)?;
        for warning in parsed.warnings.iter().chain(&built.warnings) {
            tracing::warn!("{warning}");
        }
        let mut check = StrategyDispatch::new(self.strategy, None)
            .map_err(|error| failure(arguments::ARGS, error))?;
        built
            .index
            .dispatch_groups(&mut check, &|group| args.get(&group.group_name).copied())
            .map_err(failed)?;
        self.rows = rows;
        self.groups = built.index;
        self.group_args = args;
        self.live.router.access_groups.clear();
        self.live.router.group_info.clear();
        Ok(())
    }
    fn publish(&mut self, values: &BTreeMap<String, JsonValue>) -> Update {
        let changes = take(&mut self.pending);
        if changes.contains_key("model_group_alias")
            && let Some(raw) = values.get("model_group_alias")
        {
            self.aliases = arguments::aliases(raw)?;
            self.init_routing_groups(Some(&JsonValue::Array(self.rows.clone())))?;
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
