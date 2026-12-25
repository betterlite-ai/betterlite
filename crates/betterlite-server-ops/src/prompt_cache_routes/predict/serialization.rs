use betterlite_anthropic::cache_aware_routing::types::{
    CacheCostScenario, CachePredictionArm, CacheTokenBuckets,
};
use rust_decimal::Decimal;
use serde::{Serialize, Serializer, ser::SerializeStruct as _};

#[derive(Serialize)]
struct Scenario {
    tokens: CacheTokenBuckets,
    #[serde(with = "rust_decimal::serde::arbitrary_precision")]
    input_cost: Decimal,
}

pub(super) fn arm<S>(value: &CachePredictionArm, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let scenario = |cost: &CacheCostScenario| Scenario {
        tokens: cost.tokens,
        input_cost: cost.input_cost,
    };
    let mut fields = serializer.serialize_struct("CachePredictionArm", 9)?;
    fields.serialize_field("deployment_id", &value.deployment_id)?;
    fields.serialize_field("model", &value.model)?;
    fields.serialize_field("cache_state", &value.cache_state)?;
    fields.serialize_field("reason", &value.reason)?;
    fields.serialize_field("estimate", &value.estimate.as_ref().map(scenario))?;
    fields.serialize_field("cold", &value.cold.as_ref().map(scenario))?;
    fields.serialize_field("warm", &value.warm.as_ref().map(scenario))?;
    fields.serialize_field("evidence", &value.evidence)?;
    fields.serialize_field("token_count_source", &value.token_count_source)?;
    fields.end()
}
