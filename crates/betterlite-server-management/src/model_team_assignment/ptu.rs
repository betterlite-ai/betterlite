pub mod delta;
pub mod error;
pub mod zeroed;

use std::collections::BTreeMap;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::ptu_pricing::{PtuModelInfo, ptu_config_error};
use betterlite_models::tiered_pricing::Scalar;
use serde::de::IgnoredAny;

pub use self::delta::{PtuPatch, PtuPricingDelta, ptu_pricing_delta};
pub use self::error::PtuPricingError;
pub use self::zeroed::{check_ptu_unpriced, ptu_zeroed_pricing, write_ptu_pricing};
use super::error::ModelTeamAssignmentError;
use crate::jobs::ptu::attribution::PtuAttribution;

// LiteLLM's PTU_MODEL_INFO_FIELDS, in its order, which the refusal lists
pub const PTU_FIELDS: [&str; 4] = [
    "ptu_count",
    "cost_per_ptu_per_hour",
    "ptu_effective_from",
    "ptu_effective_to",
];

// LiteLLM's _PTU_PRICED_PAIR: the two fields that make a deployment bill reserved capacity
pub const PTU_PRICED_PAIR: [&str; 2] = ["ptu_count", "cost_per_ptu_per_hour"];

// both blobs of a deployment as LiteLLM dumps them with exclude_none, so a null reads as absent
#[derive(Clone, Copy, Debug)]
pub struct DeploymentBlobs<'blob> {
    pub model_info: &'blob JsonObject,
    pub litellm_params: &'blob JsonObject,
}

// empty while attribution is off, so disabling pauses PTU instead of erasing what an earlier opt-in stored
#[must_use]
pub async fn explicitly_cleared_ptu_fields(
    incoming: Option<&JsonObject>,
    attribution: &dyn PtuAttribution,
) -> Vec<&'static str> {
    let Some(model_info) = incoming else {
        return Vec::new();
    };
    if !attribution.enabled().await {
        return Vec::new();
    }
    PTU_FIELDS
        .into_iter()
        .filter(|field| matches!(model_info.get(*field), Some(Json::Null)))
        .collect()
}

// the PTU invariant holds over the model_info the patch would store, not over the fields it happened to send
#[must_use]
pub async fn merged_ptu_model_info(
    stored: &JsonObject,
    incoming: Option<&JsonObject>,
    attribution: &dyn PtuAttribution,
) -> JsonObject {
    let cleared = explicitly_cleared_ptu_fields(incoming, attribution).await;
    let mut merged = JsonObject::new();
    for (field, value) in stored.iter().chain(incoming.into_iter().flatten()) {
        if !matches!(value, Json::Null) && !cleared.contains(&field.as_str()) {
            merged.insert(field.clone(), value.clone());
        }
    }
    merged
}

// judged on the request's own model_info, so an unrelated patch of a model that still stores PTU terms passes
pub async fn check_ptu_fields_allowed(
    incoming: &JsonObject,
    attribution: &dyn PtuAttribution,
) -> Result<(), ModelTeamAssignmentError> {
    if attribution.enabled().await {
        return Ok(());
    }
    let supplied: Vec<&'static str> = PTU_FIELDS
        .into_iter()
        .filter(|field| {
            incoming
                .get(*field)
                .is_some_and(|value| !matches!(value, Json::Null))
        })
        .collect();
    if supplied.is_empty() {
        return Ok(());
    }
    Err(ModelTeamAssignmentError::PtuDisabled { supplied })
}

pub fn check_ptu_model_info(model_info: &JsonObject) -> Result<(), ModelTeamAssignmentError> {
    let scalars = ptu_scalars(model_info);
    ptu_config_error(&PtuModelInfo::from(&scalars), None).map_or(Ok(()), |message| {
        Err(ModelTeamAssignmentError::PtuInvalid { message })
    })
}

#[must_use]
pub fn ptu_scalars(model_info: &JsonObject) -> BTreeMap<String, Scalar> {
    let mut scalars = BTreeMap::new();
    for field in PTU_FIELDS.into_iter().chain(["team_id"]) {
        if let Some(value) = model_info.get(field) {
            scalars.insert(field.to_owned(), scalar(value));
        }
    }
    scalars
}

// the PTU rules read only the scalars, so a list or object keeps just its shape
fn scalar(value: &Json) -> Scalar {
    match value {
        Json::Null => Scalar::Null,
        Json::Bool(flag) => Scalar::Bool(*flag),
        Json::Number(number) => Scalar::Number(number.clone()),
        Json::Text(text) => Scalar::Text(text.clone()),
        Json::List(items) => Scalar::Array(items.iter().map(|_item| IgnoredAny).collect()),
        Json::Object(_) => Scalar::Object(IgnoredAny),
    }
}
