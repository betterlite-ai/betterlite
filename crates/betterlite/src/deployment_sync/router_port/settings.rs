use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError};

use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_router::lar1_routing::thresholds::{ThresholdArgs, Thresholds};
use betterlite_router::model_catalog_lookup::alias;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;
use betterlite_router::routing_groups::group::{RoutingGroup, parse_routing_groups};
use betterlite_router::routing_groups::index::RoutingGroupIndex;
use betterlite_router::strategy_dispatch::accepted::accepted;
use betterlite_router::strategy_dispatch::args::{LatencyArgs, SelectorArgs, UsageArgs};
use betterlite_router::strategy_dispatch::groups::GroupStrategy;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use rust_decimal::Decimal;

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
                validate_strategy(INIT_STRATEGY, parsed, args)?;
                accepted(parsed).map_err(|error| target_error(INIT_STRATEGY, error.to_string()))
            }
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_) => Err(target_error(INIT_STRATEGY, format!("routing_strategy must be a string or null, got {strategy}"))),
        }
    }

    // the live selector was fixed at build time; RouterRuntimeSettings stores the arguments the proxy reports back
    fn apply_updated_strategy_args(&mut self) -> Result<(), RouterSettingsError> {
        Ok(())
    }

    fn apply_lar1(&mut self, args: Option<&JsonValue>) -> Result<(), RouterSettingsError> {
        validate_lar1(args)?;
        accepted(RoutingStrategy::Lar1).map_err(|error| target_error(APPLY_LAR1, error.to_string()))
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

#[rustfmt::skip]
fn validate_strategy(name: &str, strategy: RoutingStrategy, args: &JsonValue) -> Result<(), RouterSettingsError> {
    let supplied = match strategy {
        RoutingStrategy::UsageBasedRouting | RoutingStrategy::UsageBasedRoutingV2 => Some(SelectorArgs::Usage(usage_args(name, args)?)),
        RoutingStrategy::LatencyBasedRouting => Some(SelectorArgs::Latency(latency_args(name, args)?)),
        RoutingStrategy::SimpleShuffle | RoutingStrategy::Lar1 | RoutingStrategy::LeastBusy
        | RoutingStrategy::CostBasedRouting | RoutingStrategy::ProviderBudgetRouting => return Ok(()),
    };
    SelectorArgs::for_strategy(strategy, supplied).map_err(|error| target_error(name, error.to_string()))?;
    Ok(())
}

#[rustfmt::skip]
fn usage_args(name: &str, args: &JsonValue) -> Result<UsageArgs, RouterSettingsError> {
    if args.is_null() {
        return Ok(UsageArgs::default());
    }
    if !args.is_object() {
        return Err(target_error(name, format!("router_settings.routing_strategy_args must be an object, got {args}")));
    }
    let ttl = match args.get("ttl") { None | Some(JsonValue::Null) => 60, Some(value) => whole_integer(name, "ttl", value)? };
    Ok(UsageArgs { ttl_seconds: ttl })
}

#[rustfmt::skip]
fn latency_args(name: &str, args: &JsonValue) -> Result<LatencyArgs, RouterSettingsError> {
    let defaults = LatencyArgs::default();
    if args.is_null() {
        return Ok(defaults);
    }
    if !args.is_object() {
        return Err(target_error(name, format!("router_settings.routing_strategy_args must be an object, got {args}")));
    }
    let ttl = float_arg(name, "ttl", args.get("ttl"), defaults.ttl_seconds)?;
    let lowest = float_arg(name, "lowest_latency_buffer", args.get("lowest_latency_buffer"), defaults.lowest_latency_buffer)?;
    let max_size = match args.get("max_latency_list_size") { None | Some(JsonValue::Null) => defaults.max_latency_list_size, Some(value) => list_size(name, value)? };
    let ttft = match args.get("ttft_percentile") { None | Some(JsonValue::Null) => None, Some(value) => Some(float_value(name, "ttft_percentile", value)?) };
    Ok(LatencyArgs { ttl_seconds: ttl, lowest_latency_buffer: lowest, max_latency_list_size: max_size, ttft_percentile: ttft })
}

#[rustfmt::skip]
fn float_arg(name: &str, field: &str, value: Option<&JsonValue>, default: f64) -> Result<f64, RouterSettingsError> {
    match value {
        None | Some(JsonValue::Null) => Ok(default), Some(found) => float_value(name, field, found),
    }
}

#[rustfmt::skip]
fn float_value(name: &str, field: &str, value: &JsonValue) -> Result<f64, RouterSettingsError> {
    let JsonValue::Number(number) = value else { return Err(target_error(name, format!("router_settings.routing_strategy_args.{field} must be a number, got {value}"))); };
    number.as_f64().ok_or_else(|| target_error(name, format!("router_settings.routing_strategy_args.{field} must be a number, got {value}")))
}

#[rustfmt::skip]
fn whole_integer(name: &str, field: &str, value: &JsonValue) -> Result<i64, RouterSettingsError> {
    let JsonValue::Number(number) = value else { return Err(target_error(name, format!("router_settings.routing_strategy_args.{field} must be an integer, got {value}"))); };
    if let Some(integer) = number.as_i64() {
        return Ok(integer);
    }
    if let Some(unsigned) = number.as_u64() {
        let Ok(converted) = i64::try_from(unsigned) else { return Err(target_error(name, format!("router_settings.routing_strategy_args.{field} must be an integer, got {value}"))); };
        return Ok(converted);
    }
    let text = number.to_string();
    let Some((whole, fraction)) = text.split_once('.') else { return Err(target_error(name, format!("router_settings.routing_strategy_args.{field} must be an integer, got {value}"))); };
    if fraction.is_empty() || !fraction.bytes().all(|digit| digit == b'0') { return Err(target_error(name, format!("router_settings.routing_strategy_args.{field} must be an integer, got {value}"))); }
    let Ok(parsed) = whole.parse::<i64>() else { return Err(target_error(name, format!("router_settings.routing_strategy_args.{field} must be an integer, got {value}"))); };
    Ok(parsed)
}

#[rustfmt::skip]
fn list_size(name: &str, value: &JsonValue) -> Result<u32, RouterSettingsError> {
    let integer = whole_integer(name, "max_latency_list_size", value)?;
    let Ok(size) = u32::try_from(integer) else { return Err(target_error(name, format!("router_settings.routing_strategy_args.max_latency_list_size must be a non-negative 32-bit integer, got {value}"))); };
    Ok(size)
}

#[rustfmt::skip]
fn validate_lar1(args: Option<&JsonValue>) -> Result<(), RouterSettingsError> {
    let Some(value) = args else { return thresholds_ok(&ThresholdArgs::default()); };
    if value.is_null() {
        return thresholds_ok(&ThresholdArgs::default());
    }
    if !value.is_object() {
        return Err(target_error(APPLY_LAR1, format!("router_settings.routing_strategy_args must be an object, got {value}")));
    }
    let parsed = ThresholdArgs {
        low: threshold(value.get("confidence_threshold_low"), "low")?, medium: threshold(value.get("confidence_threshold_medium"), "medium")?,
        high: threshold(value.get("confidence_threshold_high"), "high")?,
    };
    thresholds_ok(&parsed)
}

#[rustfmt::skip]
fn thresholds_ok(args: &ThresholdArgs) -> Result<(), RouterSettingsError> {
    match Thresholds::from_args(Some(args)) {
        Ok(_thresholds) => Ok(()),
        Err(error) => Err(target_error(APPLY_LAR1, error.to_string())),
    }
}

#[rustfmt::skip]
fn threshold(value: Option<&JsonValue>, field: &str) -> Result<Option<Decimal>, RouterSettingsError> {
    let Some(JsonValue::Number(number)) = value else { return Ok(None); };
    if let Some(integer) = number.as_i64() {
        return Ok(Some(Decimal::from(integer)));
    }
    if let Some(unsigned) = number.as_u64() {
        return Ok(Some(Decimal::from(unsigned)));
    }
    let text = number.to_string();
    match Decimal::from_str_exact(&text) {
        Ok(decimal) => Ok(Some(decimal)),
        Err(_error) => Err(target_error(APPLY_LAR1, format!("router_settings.routing_strategy_args.confidence_threshold_{field} is not a representable number: {text}"))),
    }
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
