use std::collections::BTreeMap;

use betterlite_router::routing_groups::error::RoutingGroupError;
use betterlite_router::routing_groups::group::{MAX_MODEL_PRIORITY, RawGroup};
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

use super::SettingsMap;
use super::router_settings::json_map;

// one routing_groups entry for the typed dump, once RoutingGroup's _validate_model_priorities accepts its fields
#[derive(Debug, Deserialize, Serialize)]
#[serde(try_from = "RoutingGroupFields")]
pub struct RoutingGroupEntry(RoutingGroupFields);

// RoutingGroup's declared fields, so a missing or wrongly typed one is refused at its own name
#[derive(Debug, Deserialize, Serialize)]
pub struct RoutingGroupFields {
    group_name: String,
    models: Vec<String>,
    routing_strategy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    routing_strategy_args: Option<SettingsMap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_priorities: Option<BTreeMap<String, ModelPriority>>,
    // the flattened map makes serde refuse an entry sent as an array, and pydantic drops undeclared keys from the dump
    #[serde(flatten, skip_serializing)]
    _undeclared: BTreeMap<String, IgnoredAny>,
}

// pydantic's strict int with ge=1 and le=2**53-1, checked here so a bad value is refused at its model's key
#[derive(Debug, Deserialize, Serialize)]
#[serde(try_from = "u64")]
pub struct ModelPriority(u64);

impl TryFrom<u64> for ModelPriority {
    type Error = RoutingGroupError;

    fn try_from(priority: u64) -> Result<Self, Self::Error> {
        if (1..=MAX_MODEL_PRIORITY).contains(&priority) {
            return Ok(Self(priority));
        }
        Err(RoutingGroupError::Field {
            field: "model_priorities",
            expected: "integers from 1 to 9007199254740991",
        })
    }
}

impl TryFrom<RoutingGroupFields> for RoutingGroupEntry {
    type Error = RoutingGroupError;

    fn try_from(fields: RoutingGroupFields) -> Result<Self, Self::Error> {
        let priorities = fields.model_priorities.as_ref().map(|sent| {
            sent.iter()
                .map(|(model, priority)| (model.clone(), priority.0))
                .collect()
        });
        RawGroup {
            group_name: fields.group_name.clone(),
            models: fields.models.clone(),
            routing_strategy: fields.routing_strategy.clone(),
            routing_strategy_args: fields.routing_strategy_args.as_ref().map(json_map),
            model_priorities: priorities,
        }
        .schema_checked()?;
        Ok(Self(fields))
    }
}
