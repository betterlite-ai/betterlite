use std::str::FromStr as _;

use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_logging::logging_metadata::router::RouterModelError;
use betterlite_logging::logging_privacy::internal::{Origin, call_category, is_unbilled};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::{MantleRegionResolver, PortFailure, VertexRegionNormalizer};
use crate::cost::context::error::BillingContextError;

pub mod metadata;

const BACKGROUND_COST_POLL_ORIGIN: &str = "background_response_cost_poll";
const SPEECH_CALL_TYPES: [&str; 2] = ["speech", "aspeech"];
const VERTEX_PROVIDER_PREFIX: &str = "vertex_ai";
const MANTLE_PROVIDER: &str = "bedrock_mantle";

#[derive(Debug, thiserror::Error)]
pub enum PreparationError {
    #[error("the {field} value must be an object or a falsy value")]
    Metadata { field: &'static str },
    #[error("the base_model value must be a string")]
    BaseModel,
    #[error("the {field} value must be a string")]
    Field { field: &'static str },
    #[error("the router model id could not be read: {0}")]
    Router(#[source] RouterModelError),
    #[error("the deployment model info could not be read: {0}")]
    Pricing(#[from] BillingContextError),
    #[error("the bedrock region could not be resolved: {0}")]
    Mantle(#[source] PortFailure),
}

// Every value response_cost_calculator reads, copied so the call log can be mutated afterwards.
pub(super) struct BillingIdentity {
    pub(super) model: String,
    pub(super) cache_hit: Option<bool>,
    pub(super) custom_llm_provider: Option<String>,
    pub(super) base_model: Option<String>,
    pub(super) custom_pricing: bool,
    pub(super) router_model_id: Option<String>,
    pub(super) data_residency: Option<String>,
    pub(super) vertex_location: Option<String>,
    pub(super) region_name: Option<String>,
    pub(super) prompt: String,
}

// StandardLoggingModelCostFailureDebugInformation: the identity that was attempted, when it was known.
pub(super) fn failure_information(
    message: &str,
    billing: Option<&BillingIdentity>,
    call_type: &str,
) -> Json {
    let mut fields = IndexMap::from([
        ("error_str".to_owned(), Json::Text(message.to_owned())),
        ("traceback_str".to_owned(), Json::Text(String::new())),
    ]);
    if let Some(known) = billing {
        fields.insert("model".to_owned(), Json::Text(known.model.clone()));
        fields.insert(
            "cache_hit".to_owned(),
            known.cache_hit.map_or(Json::Null, Json::Bool),
        );
        fields.insert(
            "custom_llm_provider".to_owned(),
            known
                .custom_llm_provider
                .as_deref()
                .map_or_else(|| Json::Null, |found| Json::Text(found.to_owned())),
        );
        fields.insert(
            "base_model".to_owned(),
            known
                .base_model
                .as_deref()
                .map_or_else(|| Json::Null, |found| Json::Text(found.to_owned())),
        );
        fields.insert("call_type".to_owned(), Json::Text(call_type.to_owned()));
        fields.insert(
            "custom_pricing".to_owned(),
            Json::Bool(known.custom_pricing),
        );
    }
    Json::Object(fields)
}

// A logging field declared as a string; a value of another type names the field.
pub(super) fn text_field(
    map: &IndexMap<String, Json>,
    field: &'static str,
) -> Result<Option<String>, PreparationError> {
    match map.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(PreparationError::Field { field })
        }
    }
}

pub(super) fn text_value(value: &Json) -> Option<&str> {
    match value {
        Json::Text(text) => Some(text),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

pub(super) const fn object_value(value: &Json) -> Option<&IndexMap<String, Json>> {
    match value {
        Json::Object(fields) => Some(fields),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}

// _prompt_for_cost_calculation: only text-to-speech prices its input string directly.
pub(super) fn prompt(log: &LoggingState) -> String {
    if !SPEECH_CALL_TYPES.contains(&log.call_type.as_str()) {
        return String::new();
    }
    log.model_call_details
        .get("input")
        .and_then(text_value)
        .unwrap_or_default()
        .to_owned()
}

// _resolve_vertex_location_for_cost: explicit parameters, then the logged ones, then the default.
pub(super) fn vertex_location(
    log: &LoggingState,
    model: &str,
    settings: &VertexSettings,
    regions: &(dyn VertexRegionNormalizer + Sync),
) -> Result<Option<String>, PreparationError> {
    let provider = text_field(&log.model_call_details, "custom_llm_provider")?;
    Ok(resolve_vertex_location(
        provider.as_deref(),
        [&log.optional_params, &log.litellm_params],
        model,
        settings,
        regions,
    ))
}

// _resolve_vertex_location_for_cost over a provider and its two parameter maps, for a caller without a logging object.
#[must_use]
pub fn resolve_vertex_location(
    provider: Option<&str>,
    params: [&IndexMap<String, Json>; 2],
    model: &str,
    settings: &VertexSettings,
    regions: &(dyn VertexRegionNormalizer + Sync),
) -> Option<String> {
    if !provider.is_some_and(|name| name.starts_with(VERTEX_PROVIDER_PREFIX)) {
        return None;
    }
    let configured = params
        .into_iter()
        .find_map(explicit_location)
        .or(settings.location.as_deref());
    Some(regions.region(model, configured))
}

fn explicit_location(params: &IndexMap<String, Json>) -> Option<&str> {
    ["vertex_location", "vertex_ai_location"]
        .iter()
        .find_map(|field| {
            params
                .get(*field)
                .and_then(text_value)
                .filter(|text| !text.is_empty())
        })
}

// _resolve_mantle_region_for_cost: only bedrock_mantle resolves a region, from the logged params.
pub(super) fn mantle_region(
    log: &LoggingState,
    mantle: &(dyn MantleRegionResolver + Sync),
) -> Result<Option<String>, PreparationError> {
    let provider = text_field(&log.model_call_details, "custom_llm_provider")?;
    let empty = IndexMap::new();
    let params = log
        .model_call_details
        .get("litellm_params")
        .and_then(object_value)
        .unwrap_or(&empty);
    resolve_mantle_region(provider.as_deref(), params, mantle).map_err(PreparationError::Mantle)
}

// _resolve_mantle_region_for_cost over a provider and its litellm_params, for a caller without a logging object.
pub fn resolve_mantle_region(
    provider: Option<&str>,
    litellm_params: &IndexMap<String, Json>,
    mantle: &(dyn MantleRegionResolver + Sync),
) -> Result<Option<String>, PortFailure> {
    if provider != Some(MANTLE_PROVIDER) {
        return Ok(None);
    }
    mantle.region(litellm_params).map(Some)
}

// A stored cache flag the caller did not pass through: an absent key reads False, an explicit null None.
pub(super) fn stored_cache_hit(log: &LoggingState) -> Option<bool> {
    match log.model_call_details.get("cache_hit") {
        None => Some(false),
        Some(Json::Bool(flag)) => Some(*flag),
        Some(Json::Null | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            None
        }
    }
}

// additional_response_cost adds only a positive number; Python's bool counts as 1 or 0.
pub(super) fn additional_cost(log: &LoggingState) -> Option<Decimal> {
    let value = log.model_call_details.get("additional_response_cost")?;
    match value {
        Json::Bool(flag) => Some(if *flag { Decimal::ONE } else { Decimal::ZERO }),
        Json::Number(_) => amount(value),
        Json::Null | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}

pub(super) fn total_with_additional(amount: Decimal, additional: Option<Decimal>) -> Decimal {
    match additional {
        Some(extra) if extra > Decimal::ZERO => amount.checked_add(extra).unwrap_or(amount),
        Some(_) | None => amount,
    }
}

pub(super) fn amount(value: &Json) -> Option<Decimal> {
    match value {
        Json::Number(number) => Decimal::from_str(&number.to_string()).ok(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    }
}

// is_unbilled_non_inference_call: only management reads are free, minus background responses and the poller.
#[must_use]
pub fn unbilled_call(
    call_type: &str,
    litellm_params: &IndexMap<String, Json>,
    background: bool,
) -> bool {
    is_unbilled(
        call_category(Some(call_type)),
        cost_poll_origin(litellm_params),
        background,
    )
}

pub(super) fn unbilled(log: &LoggingState, background: bool) -> bool {
    let LoggingState {
        call_type,
        litellm_params,
        ..
    } = log;
    unbilled_call(call_type, litellm_params, background)
}

// The origin is looked up in metadata first, then litellm_metadata, as LiteLLM's merge does.
fn cost_poll_origin(litellm_params: &IndexMap<String, Json>) -> Option<Origin> {
    let found = ["metadata", "litellm_metadata"].iter().find_map(|name| {
        let fields = object_value(litellm_params.get(*name)?)?;
        fields.get("internal_call_origin")
    });
    match found {
        Some(Json::Text(origin)) if origin == BACKGROUND_COST_POLL_ORIGIN => {
            Some(Origin::BackgroundResponseCostPoll)
        }
        Some(_) | None => None,
    }
}
