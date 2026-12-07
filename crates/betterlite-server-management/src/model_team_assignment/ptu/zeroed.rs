use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr as _;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_fields::nested::SearchContextPricing;
use betterlite_models::ptu_pricing::PtuModelInfo;
use betterlite_models::ptu_pricing::pricing_fields::{
    CUSTOM_PRICING_FIELDS, TIERED_PRICING_FIELD, ZEROED_RATE_FIELDS,
};
use betterlite_models::ptu_pricing::zeroed::{PtuZero, PtuZeroedPricing, zeroed_ptu_pricing};
use rust_decimal::Decimal;
use serde_json::Number;

use super::error::PtuPricingError;
use super::{DeploymentBlobs, PTU_PRICED_PAIR, ptu_scalars};
use crate::jobs::ptu::attribution::PtuAttribution;

// scale 1 keeps the zero's text 0.0, the float LiteLLM writes into both blobs
const ZERO_RATE: Decimal = Decimal::from_parts(0, 0, 0, false, 1);

async fn bills_reserved_capacity(
    model_info: &JsonObject,
    attribution: &dyn PtuAttribution,
) -> bool {
    attribution.enabled().await
        && PTU_PRICED_PAIR.into_iter().all(|field| {
            model_info
                .get(field)
                .is_some_and(|value| !matches!(value, Json::Null))
        })
}

// only a price the caller supplies is refused; one already stored is zeroed on the next save instead
pub async fn check_ptu_unpriced(
    model_info: &JsonObject,
    supplied: &JsonObject,
    attribution: &dyn PtuAttribution,
) -> Result<(), PtuPricingError> {
    if !bills_reserved_capacity(model_info, attribution).await {
        return Ok(());
    }
    let mut priced: BTreeSet<&'static str> = CUSTOM_PRICING_FIELDS
        .into_iter()
        .filter(|field| supplied.get(*field).is_some_and(is_nonzero_price))
        .collect();
    let tiers_supplied = match supplied.get(TIERED_PRICING_FIELD) {
        None | Some(Json::Null) => false,
        Some(Json::List(tiers)) => !tiers.is_empty(),
        Some(Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => true,
    };
    if tiers_supplied {
        priced.insert(TIERED_PRICING_FIELD);
    }
    if priced.is_empty() {
        return Ok(());
    }
    Err(PtuPricingError::Priced {
        priced: priced.into_iter().collect(),
    })
}

// empty unless the deployment bills reserved capacity, since per-token rates would charge the same traffic twice
pub async fn ptu_zeroed_pricing(
    blobs: DeploymentBlobs<'_>,
    supplied: &JsonObject,
    attribution: &dyn PtuAttribution,
) -> Result<PtuZeroedPricing, PtuPricingError> {
    let empty = PtuZeroedPricing {
        entries: BTreeMap::new(),
    };
    if !bills_reserved_capacity(blobs.model_info, attribution).await {
        return Ok(empty);
    }
    check_ptu_unpriced(blobs.model_info, supplied, attribution).await?;
    let scalars = ptu_scalars(blobs.model_info);
    let declared = declared_pricing(blobs);
    let enabled = attribution.enabled().await;
    Ok(zeroed_ptu_pricing(&PtuModelInfo::from(&scalars), &declared, enabled).unwrap_or(empty))
}

// the custom rates either blob already bills, which reserved capacity must stop charging
fn declared_pricing(blobs: DeploymentBlobs<'_>) -> BTreeSet<String> {
    CUSTOM_PRICING_FIELDS
        .into_iter()
        .filter(|field| {
            [blobs.model_info, blobs.litellm_params]
                .into_iter()
                .any(|blob| blob.get(*field).is_some_and(is_nonzero_price))
        })
        .map(str::to_owned)
        .collect()
}

pub fn write_ptu_pricing(
    pricing: &PtuZeroedPricing,
    blob: &mut JsonObject,
) -> Result<(), PtuPricingError> {
    for (field, zero) in &pricing.entries {
        let value = match zero {
            PtuZero::Rate(_rate) => rate_json(ZERO_RATE)?,
            PtuZero::EmptyTiers => Json::List(Vec::new()),
            PtuZero::SearchContext(table) => search_context_json(table)?,
        };
        blob.insert((*field).to_owned(), value);
    }
    Ok(())
}

fn search_context_json(table: &SearchContextPricing) -> Result<Json, PtuPricingError> {
    let sizes = [
        ("search_context_size_low", table.search_context_size_low),
        (
            "search_context_size_medium",
            table.search_context_size_medium,
        ),
        ("search_context_size_high", table.search_context_size_high),
    ];
    let mut rates = JsonObject::new();
    for (size, rate) in sizes {
        if let Some(price) = rate {
            rates.insert(size.to_owned(), rate_json(price)?);
        }
    }
    Ok(Json::Object(rates))
}

fn rate_json(rate: Decimal) -> Result<Json, PtuPricingError> {
    Number::from_str(&rate.to_string())
        .map(Json::Number)
        .map_err(|source| PtuPricingError::Rate { rate, source })
}

// an all-zero table is how a rate is expressed as free
#[must_use]
pub fn is_nonzero_price(value: &Json) -> bool {
    if let Json::Object(table) = value {
        return table.values().any(is_nonzero_rate);
    }
    is_nonzero_rate(value)
}

#[must_use]
pub fn is_zero_price(value: &Json) -> bool {
    match value {
        Json::Number(number) => is_zero(number),
        Json::List(items) => items.is_empty(),
        Json::Object(table) => !table.is_empty() && !is_nonzero_price(value),
        Json::Null | Json::Bool(_) | Json::Text(_) => false,
    }
}

fn is_nonzero_rate(value: &Json) -> bool {
    let Json::Number(number) = value else {
        return false;
    };
    !is_zero(number)
}

// Python reads the lexeme as a float, so only the mantissa decides zero: 0e-30 is 0.0 and 1e400 is inf
fn is_zero(number: &Number) -> bool {
    let text = number.to_string();
    text.split(['e', 'E']).next().is_some_and(|mantissa| {
        mantissa
            .chars()
            .all(|digit| matches!(digit, '0' | '.' | '-'))
    })
}
