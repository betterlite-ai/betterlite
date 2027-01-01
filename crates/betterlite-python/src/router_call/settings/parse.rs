use std::collections::BTreeMap;

use betterlite_config::cost_adjustments::CostAdjustmentMap;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::fallback_attempts::targets::validate_fallbacks;
use betterlite_router::strategy_dispatch::error::StrategyDispatchError;
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy;
use betterlite_sdk::router_completion::RouterSettings;
use indexmap::IndexMap;
use serde_json::Number;

use super::super::convert::{
    BooleanValue, ConvertError, ListValue, ObjectValue, TextValue, field, object_text,
};
use super::TIMEOUT;
use super::entries::sanitized_entry;
use crate::cost::settings::SettingsWire;

const DEFAULT_ROUTING_STRATEGY: &str = "simple-shuffle";
const CACHING_GROUPS: &str = "caching_groups";

const KNOWN_SETTINGS: [&str; 17] = [
    "allowed_fails",
    "cache_responses",
    "content_policy_fallbacks",
    "context_window_fallbacks",
    "cooldown_time",
    "cost_discount_config",
    "cost_margin_config",
    "default_litellm_params",
    "default_priority",
    "expose_router_debug_in_errors",
    "fallbacks",
    "generated_ids",
    "model_list",
    "num_retries",
    "retry_policy",
    "routing_strategy",
    TIMEOUT,
];

const CONFIG_ROUTER_KEYS: [&str; 5] = [
    "num_retries",
    TIMEOUT,
    "allowed_fails",
    "cooldown_time",
    "default_priority",
];

pub(super) struct FallbackLists {
    fallbacks: Json,
    context_window: Json,
    content_policy: Json,
}

pub(super) fn read_settings(text: &str) -> Result<JsonObject, ConvertError> {
    let fields = object_text(text, "the settings", "a JSON object")?;
    for key in fields.keys() {
        if !KNOWN_SETTINGS.contains(&key.as_str()) {
            return Err(ConvertError::UnknownSetting(key.clone()));
        }
    }
    Ok(fields)
}

pub(super) fn routing_strategy(fields: &JsonObject) -> Result<RoutingStrategy, ConvertError> {
    let name = field::<TextValue>(fields, "routing_strategy")?;
    let strategy = RoutingStrategy::parse(name.as_deref().unwrap_or(DEFAULT_ROUTING_STRATEGY))?;
    // the Python router builds no selector services, so it serves the shuffle alone
    match strategy {
        RoutingStrategy::SimpleShuffle => Ok(strategy),
        RoutingStrategy::Lar1
        | RoutingStrategy::LeastBusy
        | RoutingStrategy::LatencyBasedRouting
        | RoutingStrategy::CostBasedRouting
        | RoutingStrategy::UsageBasedRoutingV2
        | RoutingStrategy::UsageBasedRouting
        | RoutingStrategy::ProviderBudgetRouting => Err(ConvertError::from(
            StrategyDispatchError::InvalidRoutingStrategy {
                value: strategy.wire_name().to_owned(),
                valid: "simple-shuffle, the one strategy the Python router serves",
            },
        )),
    }
}

pub(super) fn fallback_lists(fields: &JsonObject) -> Result<FallbackLists, ConvertError> {
    Ok(FallbackLists {
        fallbacks: fallbacks_field(fields, "fallbacks", true)?,
        context_window: fallbacks_field(fields, "context_window_fallbacks", false)?,
        content_policy: fallbacks_field(fields, "content_policy_fallbacks", true)?,
    })
}

pub(super) fn sdk_settings(
    fields: &JsonObject,
    config: &Config,
    timeout: Json,
    lists: FallbackLists,
) -> Result<RouterSettings, ConvertError> {
    let (cache_responses, expose_router_debug_in_errors) = boolean_settings(fields)?;
    Ok(RouterSettings {
        cache_responses,
        default_priority: config
            .sections
            .request_scheduler
            .default_priority
            .map(i64::from),
        default_litellm_params: default_litellm_params(fields, timeout)?,
        fallbacks: lists.fallbacks,
        context_window_fallbacks: lists.context_window,
        content_policy_fallbacks: lists.content_policy,
        expose_router_debug_in_errors,
    })
}

fn boolean_settings(fields: &JsonObject) -> Result<(bool, bool), ConvertError> {
    let cache_responses = field::<BooleanValue>(fields, "cache_responses")?.unwrap_or(false);
    let expose_router_debug_in_errors =
        field::<BooleanValue>(fields, "expose_router_debug_in_errors")?.unwrap_or(false);
    Ok((cache_responses, expose_router_debug_in_errors))
}

fn default_litellm_params(fields: &JsonObject, timeout: Json) -> Result<JsonObject, ConvertError> {
    let mut defaults = field::<ObjectValue>(fields, "default_litellm_params")?.unwrap_or_default();
    defaults.entry(String::from(TIMEOUT)).or_insert(timeout);
    defaults
        .entry(String::from("max_retries"))
        .or_insert(Json::Number(Number::from(0_i64)));
    let bucket = defaults
        .entry(String::from("metadata"))
        .or_insert(Json::Object(JsonObject::new()));
    if matches!(bucket, Json::Null) {
        *bucket = Json::Object(JsonObject::new());
    }
    let Json::Object(metadata) = bucket else {
        return Err(ConvertError::Field {
            field: "default_litellm_params.metadata",
            expected: "a JSON object",
        });
    };
    metadata.insert(String::from(CACHING_GROUPS), Json::Null);
    Ok(defaults)
}

// The provider discount and margin maps the shared cost engine applies to every priced call.
pub(super) fn cost_settings(fields: &JsonObject) -> Result<SettingsWire, ConvertError> {
    Ok(SettingsWire {
        cost_discount_config: adjustments(fields, "cost_discount_config")?,
        cost_margin_config: adjustments(fields, "cost_margin_config")?,
        model_cost: IndexMap::new(),
    })
}

fn adjustments(fields: &JsonObject, key: &'static str) -> Result<CostAdjustmentMap, ConvertError> {
    let map = field::<ObjectValue>(fields, key)?.unwrap_or_default();
    let text = serde_json::to_string(&map).map_err(|source| ConvertError::Encode { source })?;
    serde_json::from_str(&text).map_err(|_invalid| ConvertError::Field {
        field: key,
        expected: "a map of provider cost adjustments",
    })
}

pub(crate) fn present<'fields>(fields: &'fields JsonObject, key: &str) -> Option<&'fields Json> {
    match fields.get(key) {
        None | Some(Json::Null) => None,
        Some(value) => Some(value),
    }
}

fn fallbacks_field(
    fields: &JsonObject,
    key: &'static str,
    validate: bool,
) -> Result<Json, ConvertError> {
    let Some(entries) = field::<ListValue>(fields, key)? else {
        return Ok(Json::Null);
    };
    if validate {
        validate_fallbacks(Some(entries.as_slice()))?;
    }
    Ok(Json::List(entries))
}

pub(super) fn load_config(
    fields: &JsonObject,
    entries: &[ModelEntry],
    strategy: RoutingStrategy,
    environment: &BTreeMap<String, String>,
) -> Result<Config, ConvertError> {
    let mut router = JsonObject::new();
    if present(fields, "routing_strategy").is_some() {
        router.insert(
            String::from("routing_strategy"),
            Json::Text(strategy.wire_name().to_owned()),
        );
    }
    for key in CONFIG_ROUTER_KEYS {
        if let Some(value) = present(fields, key) {
            router.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(fallbacks) = present(fields, "fallbacks") {
        router.insert(String::from("fallbacks"), fallbacks.clone());
    }
    let mut document = JsonObject::new();
    document.insert(
        String::from("model_list"),
        Json::List(entries.iter().map(sanitized_entry).collect()),
    );
    if !router.is_empty() {
        document.insert(String::from("router_settings"), Json::Object(router));
    }
    let text = serde_json::to_string(&Json::Object(document))
        .map_err(|source| ConvertError::Encode { source })?;
    ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&text)
    .map_err(|source| ConvertError::Config(Box::new(source)))
}
