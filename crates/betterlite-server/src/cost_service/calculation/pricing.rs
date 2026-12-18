use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_core::cost::call_price::policy::{
    CharacterPriceRequest, ProviderPricePolicy, RerankPriceRequest, TokenPriceRequest, VertexRoute,
};
use betterlite_core::routes::CallType;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use betterlite_models::price_lookup::PriceRecord;
use betterlite_models::tiered_pricing::Scalar;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_openai::api::rerank_contracts::records::RerankBilledUnits;
use betterlite_openai::host_rerank::jina_rerank_cost;
use betterlite_openai::voyage_rerank::{
    VoyageRerankBilledUnits, calculate_rerank_cost as voyage_rerank_cost,
};
use betterlite_provider::pricing::ProviderPricing;
use rust_decimal::Decimal;

const QUERY_RATE: &str = "input_cost_per_query";
const TOKEN_RATE: &str = "input_cost_per_token";
const JINA_PROVIDER: &str = "jina_ai";
const VOYAGE_PROVIDER: &str = "voyage";

// The installed native policy: ProviderPricing's formulas plus LiteLLM's rerank cost.
pub(crate) struct NativePricing;

impl ProviderPricePolicy for NativePricing {
    fn vertex_route(&self, model: &str, call_type: CallType) -> Result<VertexRoute, PolicyError> {
        ProviderPricing.vertex_route(model, call_type)
    }

    fn token_cost(
        &self,
        request: &TokenPriceRequest<'_>,
    ) -> Result<GenericCostResult, PolicyError> {
        ProviderPricing.token_cost(request)
    }

    fn character_cost(
        &self,
        request: &CharacterPriceRequest<'_>,
    ) -> Result<GenericCostResult, PolicyError> {
        ProviderPricing.character_cost(request)
    }

    fn rerank_cost(
        &self,
        request: &RerankPriceRequest<'_>,
    ) -> Result<GenericCostResult, PolicyError> {
        let Some(units) = request.billed_units else {
            return Ok(GenericCostResult {
                prompt_cost: Decimal::ZERO,
                completion_cost: Decimal::ZERO,
            });
        };
        let provider = request.provider;
        let (prompt_cost, completion_cost) = match provider {
            JINA_PROVIDER => jina_rerank_cost(
                Some(units),
                numeric_rate(request.model_info, TOKEN_RATE, provider)?,
            )
            .map_err(|_overflow| PolicyError::UnavailableAdapter(provider.to_owned()))?,
            VOYAGE_PROVIDER => voyage_rerank_cost(
                numeric_rate(request.model_info, TOKEN_RATE, provider)?,
                Some(&VoyageRerankBilledUnits {
                    total_tokens: units.total_tokens.flatten(),
                }),
            )
            .map_err(|_overflow| PolicyError::UnavailableAdapter(provider.to_owned()))?,
            _ => query_rerank_cost(request.model_info, units, provider)?,
        };
        Ok(GenericCostResult {
            prompt_cost,
            completion_cost,
        })
    }
}

fn query_rerank_cost(
    model_info: Option<&PriceRecord>,
    units: &RerankBilledUnits,
    provider: &str,
) -> Result<(Decimal, Decimal), PolicyError> {
    let (Some(unit_rate), Some(queries)) = (
        numeric_rate(model_info, QUERY_RATE, provider)?,
        units.search_units.flatten(),
    ) else {
        return Ok((Decimal::ZERO, Decimal::ZERO));
    };
    let cost = unit_rate
        .checked_mul(Decimal::from(queries))
        .ok_or_else(|| PolicyError::UnavailableAdapter(provider.to_owned()))?;
    Ok((cost, Decimal::ZERO))
}

fn numeric_rate(
    model_info: Option<&PriceRecord>,
    key: &str,
    provider: &str,
) -> Result<Option<Decimal>, PolicyError> {
    match model_info.and_then(|record| record.get(key)) {
        Some(Scalar::Number(number)) => parse_decimal_lexeme(&number.to_string())
            .map(Some)
            .map_err(|_invalid| PolicyError::UnavailableAdapter(provider.to_owned())),
        Some(Scalar::Bool(flag)) => Ok(Some(Decimal::from(u8::from(*flag)))),
        Some(Scalar::Null | Scalar::Text(_) | Scalar::Array(_) | Scalar::Object(_)) | None => {
            Ok(None)
        }
    }
}
