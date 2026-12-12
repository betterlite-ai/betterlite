use betterlite_anthropic::cache_aware_routing::types::CachePredictionArm;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::json_body::BodyError;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CachePredictionRequest {
    pub current_deployment_id: String,
    pub candidate_deployment_id: String,
    pub request: JsonObject,
}

impl CachePredictionRequest {
    pub fn validate(&self) -> Result<(), BodyError> {
        for (name, value) in [
            ("current_deployment_id", &self.current_deployment_id),
            ("candidate_deployment_id", &self.candidate_deployment_id),
        ] {
            if !(1..=256).contains(&value.chars().count()) {
                return Err(BodyError::value_error(
                    &["body", name],
                    "Expected 1 to 256 characters".to_owned(),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Serialize)]
pub struct CachePredictionResponse {
    #[serde(serialize_with = "super::serialization::arm")]
    pub stay: CachePredictionArm,
    #[serde(serialize_with = "super::serialization::arm")]
    pub switch: CachePredictionArm,
    #[serde(with = "rust_decimal::serde::arbitrary_precision_option")]
    pub switch_delta: Option<Decimal>,
    #[serde(with = "rust_decimal::serde::arbitrary_precision_option")]
    pub cache_rebuild_penalty: Option<Decimal>,
    pub pricing_basis: &'static str,
    pub cache_guarantee: bool,
}

pub(super) fn compose(
    stay: CachePredictionArm,
    switch: CachePredictionArm,
) -> CachePredictionResponse {
    let switch_delta = switch
        .estimate
        .as_ref()
        .zip(stay.estimate.as_ref())
        .and_then(|(candidate, current)| candidate.input_cost.checked_sub(current.input_cost));
    let cache_rebuild_penalty = switch
        .estimate
        .as_ref()
        .zip(switch.warm.as_ref())
        .and_then(|(candidate, warm)| candidate.input_cost.checked_sub(warm.input_cost));
    CachePredictionResponse {
        stay,
        switch,
        switch_delta,
        cache_rebuild_penalty,
        pricing_basis: "input_before_discounts_and_margins",
        cache_guarantee: false,
    }
}
