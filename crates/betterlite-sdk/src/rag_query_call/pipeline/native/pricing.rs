use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_core::cost::completion::lookup::CatalogLookup;
use betterlite_models::decisions::Json;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use betterlite_models::price_lookup::{PriceLookup as _, PriceRecord};
use betterlite_models::resolution::{ResolutionRequest, ResolvedModel, resolve};
use betterlite_models::tiered_pricing::Scalar;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_openai::api::rerank_contracts::records::{RerankBilledUnits, RerankResponse};
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use rust_decimal::Decimal;

use super::VectorStoreCost;

const VERTEX_PROVIDER: &str = "vertex_ai";
const VERTEX_SEARCH_API: &str = "search_api";
const VERTEX_SEARCH_MODEL: &str = "vertex_ai/search_api";
const QUERY_RATE: &str = "input_cost_per_query";
const TOKEN_RATE: &str = "input_cost_per_token";
const JINA_PROVIDER: &str = "jina_ai";
const VOYAGE_PROVIDER: &str = "voyage";
const RESPONSE_COST: &str = "response_cost";

// vector_store_search_cost and rerank_cost over one price map, as LiteLLM's calculators price them
pub struct RagPricing<'lookup> {
    pub lookup: &'lookup CatalogLookup,
}

impl RagPricing<'_> {
    // the rerank response's _hidden_params.response_cost, or none when the provider declares no price
    #[must_use]
    pub fn rerank_cost(
        &self,
        model: &str,
        provider: &str,
        units: Option<&RerankBilledUnits>,
    ) -> Option<Json> {
        let record = self.lookup.effective_model_info(model, Some(provider));
        let (key, counted) = match provider {
            JINA_PROVIDER | VOYAGE_PROVIDER => (TOKEN_RATE, units?.total_tokens.flatten()),
            _ => (QUERY_RATE, units?.search_units.flatten()),
        };
        let rate = numeric(record.as_ref(), key).ok()??;
        let cost = rate.checked_mul(Decimal::from(counted?))?;
        Some(decimal_json(cost))
    }

    // arerank leaves rerank_cost in _hidden_params, so the query sums it with the search cost
    pub fn price_rerank(&self, response: &mut RerankResponse, model: &str, provider: &str) {
        let units = response
            .meta
            .as_ref()
            .and_then(|meta| meta.billed_units.as_ref())
            .and_then(Option::as_ref);
        if let Some(cost) = self.rerank_cost(model, provider, units) {
            response
                .hidden_params
                .insert(String::from(RESPONSE_COST), cost);
        }
    }

    // get_llm_provider over the same price map, for a caller that holds only the model name
    #[must_use]
    pub fn resolved(&self, model: &str) -> Option<ResolvedModel> {
        let request = ResolutionRequest {
            model,
            custom_llm_provider: None,
            api_base: None,
            api_key: None,
        };
        resolve(
            &request,
            &self.lookup.resolution(&self.lookup.model_cost.load()),
        )
        .ok()
    }

    // vector_store_search_cost: only vertex search_api declares a price, and it is the catalog's per-query rate
    fn vector_cost(&self, provider: &str, api_type: Option<&str>) -> GenericCostResult {
        let zero = GenericCostResult {
            prompt_cost: Decimal::ZERO,
            completion_cost: Decimal::ZERO,
        };
        if provider != VERTEX_PROVIDER || api_type != Some(VERTEX_SEARCH_API) {
            return zero;
        }
        let record = self.lookup.effective_model_info(VERTEX_SEARCH_MODEL, None);
        let price = numeric(record.as_ref(), QUERY_RATE)
            .ok()
            .flatten()
            .unwrap_or_default();
        GenericCostResult {
            prompt_cost: price,
            completion_cost: Decimal::ZERO,
        }
    }
}

impl VectorStoreCost for RagPricing<'_> {
    fn search_cost(
        &self,
        provider: &str,
        model: Option<&str>,
        _response: &VectorStoreSearchResponse,
    ) -> Option<GenericCostResult> {
        let slashed = model.filter(|name| name.contains('/'));
        let resolved = match slashed {
            Some(name) => Some(self.resolved(name)?),
            None => None,
        };
        let found = resolved
            .as_ref()
            .map_or(provider, |entry| entry.provider.slug());
        let api_type = resolved.as_ref().map(|entry| entry.model.as_str());
        Some(self.vector_cost(found, api_type))
    }
}

fn numeric(record: Option<&PriceRecord>, key: &str) -> Result<Option<Decimal>, DecimalRateError> {
    match record.and_then(|found| found.get(key)) {
        Some(Scalar::Number(number)) => parse_decimal_lexeme(&number.to_string())
            .map(Some)
            .map_err(|_source| DecimalRateError),
        Some(Scalar::Bool(flag)) => Ok(Some(Decimal::from(u8::from(*flag)))),
        Some(Scalar::Null | Scalar::Text(_) | Scalar::Array(_) | Scalar::Object(_)) | None => {
            Ok(None)
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("a price does not parse as an exact decimal")]
struct DecimalRateError;
