use betterlite_core::cost::call_price::policy::RerankPriceRequest;
use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_models::decisions::Json;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use betterlite_models::price_lookup::PriceRecord;
use betterlite_models::tiered_pricing::Scalar;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_openai::api::rerank_contracts::records::RerankBilledUnits;
use rust_decimal::Decimal;

const QUERY_RATE: &str = "input_cost_per_query";
const TOKEN_RATE: &str = "input_cost_per_token";

// LiteLLM's rerank overrides bill Jina and Voyage by tokens; other providers use query units.
pub fn rerank_cost<Rate>(
    provider: &str,
    billed_units: Option<&RerankBilledUnits>,
    mut rate: Rate,
) -> Result<GenericCostResult, PolicyError>
where
    Rate: FnMut(&str) -> Result<Option<Decimal>, PolicyError>,
{
    let Some(units) = billed_units else {
        return Ok(GenericCostResult {
            prompt_cost: Decimal::ZERO,
            completion_cost: Decimal::ZERO,
        });
    };
    let (price_key, count) = match provider {
        "jina_ai" | "voyage" => (TOKEN_RATE, units.total_tokens.flatten()),
        _ => (QUERY_RATE, units.search_units.flatten()),
    };
    let (Some(price), Some(count)) = (rate(price_key)?, count) else {
        return Ok(GenericCostResult {
            prompt_cost: Decimal::ZERO,
            completion_cost: Decimal::ZERO,
        });
    };
    let prompt_cost = price
        .checked_mul(Decimal::from(count))
        .ok_or(PolicyError::Overflow)?;
    Ok(GenericCostResult {
        prompt_cost,
        completion_cost: Decimal::ZERO,
    })
}

pub fn rerank_price(request: &RerankPriceRequest<'_>) -> Result<GenericCostResult, PolicyError> {
    rerank_cost(request.provider, request.billed_units, |key| {
        numeric(request.model_info, key)
    })
}

pub fn numeric(record: Option<&PriceRecord>, key: &str) -> Result<Option<Decimal>, PolicyError> {
    match record.and_then(|found| found.get(key)) {
        Some(Scalar::Number(number)) => parse_decimal_lexeme(&number.to_string())
            .map(Some)
            .map_err(PolicyError::InvalidPrice),
        Some(Scalar::Bool(flag)) => Ok(Some(Decimal::from(u8::from(*flag)))),
        Some(Scalar::Null | Scalar::Text(_) | Scalar::Array(_) | Scalar::Object(_)) | None => {
            Ok(None)
        }
    }
}

mod tests;
