use super::settings_target::failure;
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::lar1_routing::thresholds::ThresholdArgs;
use betterlite_router::model_catalog_lookup::alias::{AliasMap, AliasTarget};
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::routing_groups::group::RoutingGroup;
use betterlite_router::strategy_dispatch::args::{LatencyArgs, SelectorArgs, UsageArgs};
use betterlite_router::strategy_dispatch::groups::GroupStrategy;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(super) const ARGS: &str = "routing_strategy_args";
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

pub(super) fn selector_args(
    strategy: RoutingStrategy,
    args: &JsonValue,
) -> Result<Option<SelectorArgs>, RouterSettingsError> {
    if args.is_null() {
        return Ok(None);
    }
    let decoded = match SelectorArgs::defaults_for(strategy) {
        SelectorArgs::Latency(_) => Latency::deserialize(args).map(SelectorArgs::Latency),
        SelectorArgs::Usage(_) => Usage::deserialize(args).map(SelectorArgs::Usage),
        SelectorArgs::Fixed => return Ok(None),
    };
    decoded.map(Some).map_err(|error| failure(ARGS, error))
}
#[derive(Deserialize)]
#[serde(remote = "ThresholdArgs")]
pub(super) struct Confidence {
    #[serde(rename = "confidence_threshold_low")]
    low: Option<Decimal>,
    #[serde(rename = "confidence_threshold_medium")]
    medium: Option<Decimal>,
    #[serde(rename = "confidence_threshold_high")]
    high: Option<Decimal>,
}
#[derive(Deserialize)]
#[serde(remote = "AliasTarget", untagged)]
enum Alias {
    Name(String),
    Item {
        model: Option<Json>,
        hidden: Option<Json>,
    },
    Unsupported(Json),
}
#[derive(Deserialize)]
struct Entry(#[serde(with = "Alias")] AliasTarget);

pub(super) fn aliases(value: &JsonValue) -> Result<AliasMap, RouterSettingsError> {
    let entries = Option::<IndexMap<String, Entry>>::deserialize(value)
        .map_err(|error| failure("model_group_alias", error))?;
    let items = entries.unwrap_or_default().into_iter();
    Ok(items.map(|(key, entry)| (key, entry.0)).collect())
}

pub(super) fn resolved(aliases: &AliasMap) -> BTreeMap<String, String> {
    let entries = aliases
        .iter()
        .filter_map(|(name, item)| Some((name.clone(), item.resolved()?.to_owned())));
    entries.collect()
}

pub(super) fn dump(
    group: &RoutingGroup,
    mut row: JsonObject,
    args: &mut BTreeMap<String, SelectorArgs>,
) -> Result<JsonValue, RouterSettingsError> {
    row.retain(|name, value| match name.as_str() {
        "group_name" | "models" | "routing_strategy" | ARGS => true,
        "model_priorities" => *value != Json::Null,
        _ => false,
    });
    let field = row.entry(ARGS.to_owned()).or_insert(Json::Null);
    if let GroupStrategy::Routing(strategy) = group.routing_strategy {
        let value = serde_json::to_value(field).map_err(|error| failure(ARGS, error))?;
        if let Some(decoded) = selector_args(strategy, &value)? {
            args.insert(group.group_name.clone(), decoded);
        }
    }
    serde_json::to_value(row).map_err(|error| failure("routing_groups", error))
}
