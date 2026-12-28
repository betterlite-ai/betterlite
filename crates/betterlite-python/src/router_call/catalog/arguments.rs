use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::lar1_routing::thresholds::ThresholdArgs;
use betterlite_router::model_catalog_lookup::alias::{AliasMap, AliasTarget};
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::routing_groups::group::{PRIORITY_STRATEGY, RoutingGroup};
use betterlite_router::strategy_dispatch::args::{LatencyArgs, SelectorArgs, UsageArgs};
use betterlite_router::strategy_dispatch::groups::GroupStrategy;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::settings_target::failure;

const ARGS: &str = "routing_strategy_args";

#[derive(Deserialize, Serialize)]
pub(super) struct Latency {
    ttl: Option<f64>,
    lowest_latency_buffer: Option<f64>,
    max_latency_list_size: Option<u32>,
    ttft_percentile: Option<f64>,
}

impl From<LatencyArgs> for Latency {
    fn from(args: LatencyArgs) -> Self {
        Self {
            ttl: Some(args.ttl_seconds),
            lowest_latency_buffer: Some(args.lowest_latency_buffer),
            max_latency_list_size: Some(args.max_latency_list_size),
            ttft_percentile: args.ttft_percentile,
        }
    }
}

#[derive(Deserialize)]
struct Usage {
    ttl: Option<i64>,
}

pub(super) fn selector_args(
    strategy: RoutingStrategy,
    args: &JsonValue,
) -> Result<Option<SelectorArgs>, RouterSettingsError> {
    match strategy {
        RoutingStrategy::LatencyBasedRouting => {
            let mut active = LatencyArgs::default();
            let supplied: Option<Latency> =
                serde_json::from_value(args.clone()).map_err(|error| failure(ARGS, error))?;
            if let Some(fields) = supplied {
                active.ttl_seconds = fields.ttl.unwrap_or(active.ttl_seconds);
                active.lowest_latency_buffer = fields
                    .lowest_latency_buffer
                    .unwrap_or(active.lowest_latency_buffer);
                active.max_latency_list_size = fields
                    .max_latency_list_size
                    .unwrap_or(active.max_latency_list_size);
                active.ttft_percentile = fields.ttft_percentile;
            }
            Ok(Some(SelectorArgs::Latency(active)))
        }
        RoutingStrategy::UsageBasedRouting | RoutingStrategy::UsageBasedRoutingV2 => {
            let mut active = UsageArgs::default();
            let supplied: Option<Usage> =
                serde_json::from_value(args.clone()).map_err(|error| failure(ARGS, error))?;
            if let Some(ttl) = supplied.and_then(|fields| fields.ttl) {
                active.ttl_seconds = ttl;
            }
            Ok(Some(SelectorArgs::Usage(active)))
        }
        RoutingStrategy::SimpleShuffle
        | RoutingStrategy::Lar1
        | RoutingStrategy::CostBasedRouting
        | RoutingStrategy::LeastBusy
        | RoutingStrategy::ProviderBudgetRouting => Ok(None),
    }
}

#[derive(Deserialize, Default)]
struct Confidence {
    confidence_threshold_low: Option<Decimal>,
    confidence_threshold_medium: Option<Decimal>,
    confidence_threshold_high: Option<Decimal>,
}

pub(super) fn thresholds(args: Option<&JsonValue>) -> Result<ThresholdArgs, RouterSettingsError> {
    let fields = args
        .map(|value| serde_json::from_value::<Option<Confidence>>(value.clone()))
        .transpose()
        .map_err(|error| failure(ARGS, error))?
        .flatten()
        .unwrap_or_default();
    Ok(ThresholdArgs {
        low: fields.confidence_threshold_low,
        medium: fields.confidence_threshold_medium,
        high: fields.confidence_threshold_high,
    })
}

pub(super) fn aliases(value: &JsonValue) -> Result<AliasMap, RouterSettingsError> {
    let entries: Option<JsonObject> = serde_json::from_value(value.clone())
        .map_err(|error| failure("model_group_alias", error))?;
    let mut result = AliasMap::new();
    for (name, target) in entries.unwrap_or_default() {
        let item = match target {
            Json::Text(text) => AliasTarget::Name(text),
            Json::Object(fields) => AliasTarget::Item {
                model: fields.get("model").cloned(),
                hidden: fields.get("hidden").cloned(),
            },
            other @ (Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_)) => {
                AliasTarget::Unsupported(other)
            }
        };
        result.insert(name, item);
    }
    Ok(result)
}

pub(super) fn resolved(aliases: &AliasMap) -> BTreeMap<String, String> {
    aliases
        .iter()
        .filter_map(|(name, item)| {
            item.resolved()
                .map(|model| (name.clone(), model.to_owned()))
        })
        .collect()
}

#[derive(Serialize)]
struct GroupRow<'a> {
    group_name: &'a str,
    models: &'a [String],
    routing_strategy: &'static str,
    routing_strategy_args: &'a Option<JsonObject>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_priorities: Option<&'a BTreeMap<String, u64>>,
}

pub(super) fn dump(
    group: &RoutingGroup,
    args: &mut BTreeMap<String, SelectorArgs>,
) -> Result<JsonValue, RouterSettingsError> {
    let strategy = match group.routing_strategy {
        GroupStrategy::Priority => PRIORITY_STRATEGY,
        GroupStrategy::Routing(strategy) => {
            let value = serde_json::to_value(&group.routing_strategy_args)
                .map_err(|error| failure(ARGS, error))?;
            if let Some(arguments) = selector_args(strategy, &value)? {
                args.insert(group.group_name.clone(), arguments);
            }
            strategy.wire_name()
        }
    };
    serde_json::to_value(GroupRow {
        group_name: &group.group_name,
        models: &group.models,
        routing_strategy: strategy,
        routing_strategy_args: &group.routing_strategy_args,
        model_priorities: group.model_priorities.as_ref(),
    })
    .map_err(|error| failure("routing_groups", error))
}
