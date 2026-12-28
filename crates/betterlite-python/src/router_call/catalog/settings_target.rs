use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::lar1_routing::strategy::Lar1Strategy;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::model_catalog_lookup::cache::CacheClear as _;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::router_runtime_settings::SettingsView;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;
use betterlite_router::routing_groups::group::parse_routing_groups;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::static_eligibility::optional::{EnabledChecks, OptionalPreCallCheck};
use betterlite_router::strategy_dispatch::args::SelectorArgs;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::strategy_dispatch::types::ArgsUpdate;
use pyo3::PyErr;
use serde::Deserialize as _;

use super::arguments::{self, selector_args};
use super::edits::{Edit, Live};
use super::{encode, invalid};

pub(super) fn failure<E: Display>(name: &str, error: E) -> RouterSettingsError {
    RouterSettingsError::Target {
        name: name.to_owned(),
        message: error.to_string(),
    }
}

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
    pub(super) fn new(live: Live) -> Result<Self, PyErr> {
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

    pub(super) fn edit(&mut self, edit: Edit) -> Result<Option<DeploymentSpec>, PyErr> {
        let result = self.live.apply(edit)?;
        if !self.rows.is_empty() {
            let groups = JsonValue::Array(self.rows.clone());
            self.init_routing_groups(Some(&groups)).map_err(invalid)?;
        }
        Ok(result)
    }

    pub(super) fn lookup<'a>(&'a self, catalog: &'a DeploymentCatalog) -> CatalogLookup<'a> {
        let mut lookup = self.live.router.catalog_queries(catalog).lookup;
        lookup.model_group_alias = &self.aliases;
        lookup.routing_groups = &self.groups;
        lookup
    }

    pub(super) fn view(&self) -> Result<SettingsView, PyErr> {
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
    fn set_optional_pre_call_checks(
        &mut self,
        checks: &JsonValue,
    ) -> Result<(), RouterSettingsError> {
        let names = Option::<Vec<String>>::deserialize(checks)
            .map_err(|error| failure("optional_pre_call_checks", error))?;
        let requested = names.as_deref().map(OptionalPreCallCheck::listed);
        self.checks.replace(requested.as_deref());
        Ok(())
    }

    fn init_routing_strategy(
        &mut self,
        strategy: &JsonValue,
        args: &JsonValue,
    ) -> Result<(), RouterSettingsError> {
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

    fn apply_updated_strategy_args(&mut self) -> Result<(), RouterSettingsError> {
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

    fn apply_lar1(&mut self, args: Option<&JsonValue>) -> Result<(), RouterSettingsError> {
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

    fn init_routing_groups(
        &mut self,
        input: Option<&JsonValue>,
    ) -> Result<(), RouterSettingsError> {
        let raw = Option::<Vec<_>>::deserialize(input.unwrap_or(&JsonValue::Null))
            .map_err(|error| failure("routing_groups", error))?;
        let snapshot = self.live.router.catalog_snapshot();
        let names = &snapshot.model_names;
        let parsed = parse_routing_groups(raw.as_deref(), names)
            .map_err(|error| failure("routing_groups", error))?;
        let resolved = arguments::resolved(&self.aliases);
        let mut rows = Vec::new();
        let mut args = BTreeMap::new();
        for (group, row) in parsed.groups.iter().zip(raw.unwrap_or_default()) {
            rows.push(arguments::dump(group, row, &mut args)?);
        }
        let built = RoutingGroupIndex::build(parsed.groups, names, &resolved)
            .map_err(|error| failure("routing_groups", error))?;
        for warning in parsed.warnings.iter().chain(&built.warnings) {
            tracing::warn!("{warning}");
        }
        let mut check = StrategyDispatch::new(self.strategy, None)
            .map_err(|error| failure(arguments::ARGS, error))?;
        built
            .index
            .dispatch_groups(&mut check, &|group| args.get(&group.group_name).copied())
            .map_err(|error| failure("routing_groups", error))?;
        self.rows = rows;
        self.groups = built.index;
        self.group_args = args;
        self.live.router.access_groups.clear();
        self.live.router.group_info.clear();
        Ok(())
    }

    fn publish(&mut self, values: &BTreeMap<String, JsonValue>) -> Result<(), RouterSettingsError> {
        if self.pending.remove("model_group_alias").is_some()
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
