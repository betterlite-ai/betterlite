use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router::model_catalog_lookup::alias;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::router_runtime_settings::applied::{AppliedSettings, AppliedStrategy};
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;
use betterlite_router::routing_groups::group::{RoutingGroup, parse_routing_groups};
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::strategy_dispatch::accepted::accepted;
use betterlite_router::strategy_dispatch::groups::GroupStrategy;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router_ports::proxy_router::router::ProxyRouter;

use crate::deployment_sync::json::config_object;
use crate::deployment_sync::router_port::invalidate_router_caches;

const SET_OPTIONAL: &str = "set_optional_pre_call_checks";
const INIT_STRATEGY: &str = "init_routing_strategy";
const APPLY_LAR1: &str = "apply_lar1";
const INIT_GROUPS: &str = "init_routing_groups";

pub(super) struct LiveSettingsTarget<'router> {
    pub(super) router: &'router ProxyRouter,
}

#[rustfmt::skip]
impl RouterSettingsTarget for LiveSettingsTarget<'_> {
    fn set_optional_pre_call_checks(&mut self, checks: &JsonValue) -> Result<(), RouterSettingsError> {
        match checks {
            JsonValue::Null => Ok(()),
            JsonValue::Array(items) if items.iter().all(|item| matches!(item, JsonValue::String(_))) => Ok(()),
            JsonValue::Array(_) => Err(target_error(SET_OPTIONAL, String::from("optional_pre_call_checks must be a list of strings"))),
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) | JsonValue::Object(_) => Err(target_error(SET_OPTIONAL, format!("optional_pre_call_checks must be a list or null, got {checks}"))),
        }
    }

    fn init_routing_strategy(&mut self, strategy: &JsonValue, args: &JsonValue) -> Result<(), RouterSettingsError> {
        match strategy {
            JsonValue::Null => Ok(()),
            JsonValue::String(name) => {
                let parsed = RoutingStrategy::parse(name).map_err(|error| target_error(INIT_STRATEGY, error.to_string()))?;
                accepted(parsed).map_err(|error| target_error(INIT_STRATEGY, error.to_string()))?;
                validate_strategy(INIT_STRATEGY, parsed, args)
            }
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_) => Err(target_error(INIT_STRATEGY, format!("routing_strategy must be a string or null, got {strategy}"))),
        }
    }

    // publish reads the complete pair, including the strategy saved by a previous update
    fn apply_updated_strategy_args(&mut self) -> Result<(), RouterSettingsError> {
        Ok(())
    }

    fn apply_lar1(&mut self, args: Option<&JsonValue>) -> Result<(), RouterSettingsError> {
        accepted(RoutingStrategy::Lar1).map_err(|error| target_error(APPLY_LAR1, error.to_string()))?;
        validate_strategy(APPLY_LAR1, RoutingStrategy::Lar1, args.unwrap_or(&JsonValue::Null))
    }

    fn init_routing_groups(&mut self, input: Option<&JsonValue>) -> Result<(), RouterSettingsError> {
        apply_routing_groups(self.router, input)
    }

    // setattr already moved the router's attributes, so the cooldown, retry and fallback readers take the new values on their next call
    fn publish(&mut self, values: &BTreeMap<String, JsonValue>) -> Result<(), RouterSettingsError> {
        let applied = AppliedSettings::from_values(values)?;
        if let Some(configured) = &applied.model_group_alias {
            let aliases = alias::from_config(configured);
            let catalog = self.router.catalog_snapshot();
            let mut indexes = self.router.indexes.write().unwrap_or_else(PoisonError::into_inner);
            if indexes.aliases.as_slice() != aliases.as_slice() {
                let current = Arc::make_mut(&mut indexes);
                current.aliases = aliases;
                let known = catalog.name_index.keys().cloned().collect();
                let targets = current.alias_targets();
                current.routing_groups.replace_aliases(&known, targets);
                drop(indexes);
                invalidate_router_caches(self.router);
            }
        }
        *self.router.applied.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(applied);
        Ok(())
    }
}

pub(super) fn validate_strategy(
    name: &str,
    strategy: RoutingStrategy,
    args: &JsonValue,
) -> Result<(), RouterSettingsError> {
    AppliedStrategy::validate(strategy, args).map_err(|error| match error {
        RouterSettingsError::Target { message, .. } => target_error(name, message),
        other @ (RouterSettingsError::RetryPolicy { .. }
        | RouterSettingsError::NotAnInteger { .. }) => other,
    })
}

#[rustfmt::skip]
fn apply_routing_groups(router: &ProxyRouter, input: Option<&JsonValue>) -> Result<(), RouterSettingsError> {
    let raw = match input {
        None | Some(JsonValue::Null) => Vec::new(),
        Some(JsonValue::Array(items)) => convert_groups(items)?,
        Some(other @ (JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) | JsonValue::Object(_))) => return Err(target_error(INIT_GROUPS, format!("routing_groups must be a list of objects, got {other}"))),
    };
    let known: BTreeSet<String> = router.catalog_snapshot().name_index.keys().cloned().collect();
    let slice: &[JsonMap] = raw.as_slice();
    let parsed = parse_routing_groups(Some(slice), &known).map_err(|error| target_error(INIT_GROUPS, error.to_string()))?;
    for warning in &parsed.warnings {
        tracing::warn!("{warning}");
    }
    for group in &parsed.groups {
        validate_group_args(group)?;
    }
    let mut indexes = router.indexes.write().unwrap_or_else(PoisonError::into_inner);
    let built = RoutingGroupIndex::build(parsed.groups, &known, &indexes.alias_targets()).map_err(|error| target_error(INIT_GROUPS, error.to_string()))?;
    Arc::make_mut(&mut indexes).routing_groups = built.index;
    drop(indexes);
    for warning in &built.warnings {
        tracing::warn!("{warning}");
    }
    invalidate_router_caches(router);
    Ok(())
}

#[rustfmt::skip]
fn convert_groups(items: &[JsonValue]) -> Result<Vec<JsonMap>, RouterSettingsError> {
    let mut groups = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Some(object) = config_object(item) else { return Err(target_error(INIT_GROUPS, format!("routing_groups[{index}] must be an object"))); };
        groups.push(object);
    }
    Ok(groups)
}

#[rustfmt::skip]
fn validate_group_args(group: &RoutingGroup) -> Result<(), RouterSettingsError> {
    let GroupStrategy::Routing(strategy) = group.routing_strategy else { return Ok(()); };
    let fields = group.routing_strategy_args.clone().unwrap_or_default();
    let args_value = json_value(&Json::Object(fields));
    validate_strategy(INIT_GROUPS, strategy, &args_value)
}

#[rustfmt::skip]
fn json_value(value: &Json) -> JsonValue {
    match value {
        Json::Null => JsonValue::Null,
        Json::Bool(flag) => JsonValue::Bool(*flag),
        Json::Number(number) => JsonValue::Number(number.clone()),
        Json::Text(text) => JsonValue::String(text.clone()),
        Json::List(items) => JsonValue::Array(items.iter().map(json_value).collect()),
        Json::Object(fields) => JsonValue::Object(fields.iter().map(|(name, item)| (name.clone(), json_value(item))).collect()),
    }
}

#[rustfmt::skip]
fn target_error(name: &str, message: String) -> RouterSettingsError {
    RouterSettingsError::Target {
        name: name.to_owned(), message,
    }
}
