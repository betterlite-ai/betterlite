use std::collections::BTreeMap;
use std::fmt::Display;
use std::iter;
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::lar1_routing::strategy::Lar1Strategy;
use betterlite_router::model_catalog_lookup::alias::AliasMap;
use betterlite_router::model_catalog_lookup::cache::CacheClear as _;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;
use betterlite_router::router_runtime_settings::{RouterRuntimeSettings, SettingsView};
use betterlite_router::routing_groups::group::parse_routing_groups;
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::static_eligibility::optional::{EnabledChecks, OptionalPreCallCheck};
use betterlite_router::strategy_dispatch::args::SelectorArgs;
use betterlite_router::strategy_dispatch::service::StrategyDispatch;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router::strategy_dispatch::types::ArgsUpdate;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use pyo3::PyErr;
use serde_json::to_value;

use super::super::native::NativeRouter;
use super::arguments::{self, selector_args};
use super::edits::{self, Edit};
use super::{encode, invalid};

pub(super) fn initial(router: &NativeRouter, allowed: u32) -> Result<RouterRuntimeSettings, PyErr> {
    let services = &router.endpoints;
    let calls = &services.parts.completion.settings;
    let retries = &services.fallbacks;
    let empty = JsonValue::Object(iter::empty().collect());
    let mut settings = RouterRuntimeSettings::default();
    let cooldown = router.caches.cooldowns.applied.cooldown_time();
    let policy = to_value(&retries.policies.global).map_err(invalid)?;
    let context = to_value(&calls.context_window_fallbacks).map_err(invalid)?;
    let entries = [
        ("routing_strategy", JsonValue::from("simple-shuffle")),
        ("routing_strategy_args", empty.clone()),
        ("allowed_fails", JsonValue::from(allowed)),
        ("cooldown_time", JsonValue::from(cooldown.0)),
        ("num_retries", JsonValue::from(retries.num_retries)),
        ("timeout", JsonValue::from(retries.timeouts.timeout.0)),
        ("retry_after", JsonValue::from(0_i64)),
        ("fallbacks", to_value(&calls.fallbacks).map_err(invalid)?),
        ("context_window_fallbacks", context),
        ("retry_policy", policy),
        ("model_group_retry_policy", empty.clone()),
        ("model_group_alias", empty),
        ("enable_weighted_failover", JsonValue::Bool(false)),
        ("enable_tag_filtering", JsonValue::Bool(false)),
        ("tag_routing_prefix", JsonValue::from("")),
    ];
    for (field, value) in entries {
        settings.values.insert(field.to_owned(), value);
    }
    Ok(settings)
}

pub(super) fn failure<E: Display>(name: &str, error: E) -> RouterSettingsError {
    RouterSettingsError::Target {
        name: name.to_owned(),
        message: error.to_string(),
    }
}

pub(super) struct Target {
    pub(super) router: Arc<ProxyRouter>,
    pub(super) strategy: RoutingStrategy,
    pub(super) dispatch: StrategyDispatch,
    pub(super) lar1: Lar1Strategy,
    pub(super) groups: RoutingGroupIndex,
    pub(super) aliases: AliasMap,
    pub(super) group_args: BTreeMap<String, SelectorArgs>,
    checks: EnabledChecks,
    pending_args: JsonValue,
    pending_aliases: Option<JsonValue>,
    rows: Vec<JsonValue>,
}

impl Target {
    pub(super) fn new(router: Arc<ProxyRouter>) -> Result<Self, PyErr> {
        let strategy = RoutingStrategy::SimpleShuffle;
        let dispatch = StrategyDispatch::new(strategy, None).map_err(invalid)?;
        Ok(Self {
            strategy,
            dispatch,
            groups: router.routing_groups.clone(),
            aliases: router.aliases.clone(),
            router,
            lar1: Lar1Strategy::default(),
            checks: EnabledChecks::default(),
            pending_args: JsonValue::Null,
            pending_aliases: None,
            group_args: BTreeMap::new(),
            rows: Vec::new(),
        })
    }

    pub(super) fn edit(&mut self, edit: Edit) -> Result<Option<DeploymentSpec>, PyErr> {
        let result = edits::apply(&self.router, edit)?;
        if !self.rows.is_empty() {
            let groups = JsonValue::Array(self.rows.clone());
            self.init_routing_groups(Some(&groups)).map_err(invalid)?;
        }
        Ok(result)
    }

    pub(super) fn prepare(&mut self, changes: &[(String, JsonValue)]) {
        self.pending_aliases = None;
        self.pending_args = JsonValue::Null;
        for (name, value) in changes {
            match name.as_str() {
                "routing_strategy_args" => self.pending_args = value.clone(),
                "model_group_alias" => self.pending_aliases = Some(value.clone()),
                _ => {}
            }
        }
    }

    pub(super) fn lookup<'a>(&'a self, catalog: &'a DeploymentCatalog) -> CatalogLookup<'a> {
        let mut lookup = self.router.catalog_queries(catalog).lookup;
        lookup.model_group_alias = &self.aliases;
        lookup.routing_groups = &self.groups;
        lookup
    }

    pub(super) fn view(&self) -> Result<SettingsView, PyErr> {
        let selector = self.dispatch.state().selector;
        let latency_routing_args = match selector.map(|current| current.args) {
            Some(SelectorArgs::Latency(args)) => Some(encode(&arguments::Latency::from(args))?),
            Some(SelectorArgs::Usage(_) | SelectorArgs::Fixed) | None => None,
        };
        Ok(SettingsView {
            routing_groups: self.rows.clone(),
            latency_routing_args,
        })
    }
}

impl RouterSettingsTarget for Target {
    fn set_optional_pre_call_checks(
        &mut self,
        checks: &JsonValue,
    ) -> Result<(), RouterSettingsError> {
        let names: Option<Vec<String>> = serde_json::from_value(checks.clone())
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
        let name = serde_json::from_value::<Option<String>>(strategy.clone())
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
        let supplied = selector_args(self.strategy, &self.pending_args)?;
        match self.dispatch.apply_updated_args(supplied) {
            ArgsUpdate::Lar1Delegated => {
                let args = self.pending_args.take();
                self.apply_lar1(Some(&args))
            }
            ArgsUpdate::KeptPrevious { error } => {
                tracing::warn!("{error}");
                Ok(())
            }
            ArgsUpdate::Rebuilt { .. } | ArgsUpdate::NoSelector => Ok(()),
        }
    }

    fn apply_lar1(&mut self, args: Option<&JsonValue>) -> Result<(), RouterSettingsError> {
        let thresholds = arguments::thresholds(args)?;
        let strategy =
            Lar1Strategy::new(Some(&thresholds)).map_err(|error| failure("lar1", error))?;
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
        let raw = input
            .cloned()
            .map(serde_json::from_value::<Vec<_>>)
            .transpose()
            .map_err(|error| failure("routing_groups", error))?;
        let snapshot = self.router.catalog_snapshot();
        let names = &snapshot.model_names;
        let parsed = parse_routing_groups(raw.as_deref(), names)
            .map_err(|error| failure("routing_groups", error))?;
        let pending = self.pending_aliases.as_ref();
        let aliases = pending.map(arguments::aliases).transpose()?;
        let resolved = arguments::resolved(aliases.as_ref().unwrap_or(&self.aliases));
        let mut rows = Vec::new();
        let mut args = BTreeMap::new();
        for group in &parsed.groups {
            rows.push(arguments::dump(group, &mut args)?);
        }
        let built = RoutingGroupIndex::build(parsed.groups, names, &resolved)
            .map_err(|error| failure("routing_groups", error))?;
        for warning in parsed.warnings.iter().chain(&built.warnings) {
            tracing::warn!("{warning}");
        }
        let mut dispatch = StrategyDispatch::new(RoutingStrategy::SimpleShuffle, None)
            .map_err(|error| failure("routing_groups", error))?;
        built
            .index
            .dispatch_groups(&mut dispatch, &|group| args.get(&group.group_name).copied())
            .map_err(|error| failure("routing_groups", error))?;
        self.rows = rows;
        self.groups = built.index;
        self.group_args = args;
        self.router.access_groups.clear();
        self.router.group_info.clear();
        Ok(())
    }

    fn publish(&mut self, values: &BTreeMap<String, JsonValue>) -> Result<(), RouterSettingsError> {
        if self.pending_aliases.take().is_some()
            && let Some(raw) = values.get("model_group_alias")
        {
            self.aliases = arguments::aliases(raw)?;
            self.init_routing_groups(Some(&JsonValue::Array(self.rows.clone())))?;
        }
        let mut applied = AppliedSettings::from_values(values)?;
        if let Some(list) = &mut applied.optional_pre_call_checks {
            *list = self.checks.checks.iter().copied().collect();
        }
        let current = self.router.applied.write();
        *current.unwrap_or_else(PoisonError::into_inner) = Arc::new(applied);
        Ok(())
    }
}
