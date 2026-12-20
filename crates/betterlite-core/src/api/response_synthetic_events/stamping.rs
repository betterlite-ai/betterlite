use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde_json::Number;
use std::error::Error;
use std::str::FromStr as _;

use super::billing::{UsageSource, usage_as_model};

pub enum CostTarget<'target> {
    Model(&'target ResponsesApiResponse),
    Object(&'target IndexMap<String, Json>),
}

#[async_trait]
pub trait ResponsesCostCalculator: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    async fn response_cost(&self, target: &CostTarget<'_>) -> Result<Option<Decimal>, Self::Error>;
}

pub async fn stamp_usage_cost<C>(response: &mut ResponsesApiResponse, calculator: Option<&C>)
where
    C: ResponsesCostCalculator,
{
    let Some(cost_calculator) = calculator else {
        return;
    };
    if response
        .usage
        .as_ref()
        .is_none_or(|usage| usage.cost.is_some())
    {
        return;
    }
    let answer = cost_calculator
        .response_cost(&CostTarget::Model(response))
        .await;
    let Ok(Some(cost)) = answer else {
        return;
    };
    if cost <= Decimal::ZERO {
        return;
    }
    if let Some(usage) = response.usage.as_mut() {
        usage.cost = Some(normalized_cost(cost));
    }
}

pub async fn stamp_object_usage_cost<C>(object: &mut IndexMap<String, Json>, calculator: Option<&C>)
where
    C: ResponsesCostCalculator,
{
    let Some(cost_calculator) = calculator else {
        return;
    };
    let Some(usage_value) = object.get("usage") else {
        return;
    };
    let Some(usage) = usage_as_model(Some(UsageSource::Value(usage_value))) else {
        return;
    };
    let Ok(usage_json) = serde_json::to_value(&usage).and_then(serde_json::from_value::<Json>)
    else {
        return;
    };
    object.insert("usage".to_owned(), usage_json);
    if usage.cost.is_some() {
        return;
    }
    let answer = cost_calculator
        .response_cost(&CostTarget::Object(object))
        .await;
    let Ok(Some(cost)) = answer else {
        return;
    };
    if cost <= Decimal::ZERO {
        return;
    }
    if let Some(Json::Object(fields)) = object.get_mut("usage") {
        fields.insert("cost".to_owned(), cost_value(cost));
    }
}

fn normalized_cost(cost: Decimal) -> Decimal {
    let mut normalized = cost.normalize();
    if normalized.scale() == 0 {
        normalized.rescale(1);
    }
    normalized
}

fn cost_value(cost: Decimal) -> Json {
    match Number::from_str(&normalized_cost(cost).to_string()) {
        Ok(number) => Json::Number(number),
        Err(_error) => Json::Null,
    }
}
