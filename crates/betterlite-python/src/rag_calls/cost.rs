use crate::cost::settings::{Settings, SettingsWire};
use betterlite_core::api::media_relay_logging::spend::decimal_json;
use betterlite_models::decisions::Json;
use betterlite_models::price_fields::decimal_lexeme::parse_decimal_lexeme;
use betterlite_models::price_lookup::{PriceLookup as _, PriceRecord};
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_models::tiered_pricing::Scalar;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_openai::api::rerank_contracts::records::RerankBilledUnits;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreSearchResponse;
use betterlite_sdk::rag_query_call::pipeline::native::VectorStoreCost;
use rust_decimal::Decimal;
const DEFAULT_VECTOR_PROVIDER: &str = "openai";
const VERTEX_PROVIDER: &str = "vertex_ai";
const VERTEX_SEARCH_API: &str = "search_api";
const VERTEX_SEARCH_MODEL: &str = "vertex_ai/search_api";
const QUERY_RATE: &str = "input_cost_per_query";
const TOKEN_RATE: &str = "input_cost_per_token";
const JINA_PROVIDER: &str = "jina_ai";
const VOYAGE_PROVIDER: &str = "voyage";
// vector_store_search_cost and rerank_cost over the wheel's price map, as LiteLLM's calculators price them
pub(crate) struct RagPricing {
    settings: Settings,
}
impl RagPricing {
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn build(text: &str) -> Result<Self, BuildError> {
        let wire: SettingsWire = serde_json::from_str(text).map_err(BuildError::Json)?;
        let settings = Settings::build(wire).map_err(BuildError::Settings)?;
        Ok(Self { settings })
    }
    // the rerank response's _hidden_params.response_cost, or none when the provider declares no price
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn rerank_cost(
        &self,
        model: &str,
        provider: &str,
        units: Option<&RerankBilledUnits>,
    ) -> Option<Json> {
        let record = self
            .settings
            .lookup
            .effective_model_info(model, Some(provider));
        let (key, counted) = match provider {
            JINA_PROVIDER | VOYAGE_PROVIDER => (TOKEN_RATE, units?.total_tokens.flatten()),
            _ => (QUERY_RATE, units?.search_units.flatten()),
        };
        let rate = numeric(record.as_ref(), key).ok()??;
        let cost = rate.checked_mul(Decimal::from(counted?))?;
        Some(decimal_json(cost))
    }
    // vector_store_search_cost: only vertex search_api declares a price, and it is the catalog's per-query rate
    #[cfg_attr(test, mutants::skip)]
    fn vector_cost(&self, provider: &str, api_type: Option<&str>) -> GenericCostResult {
        let zero = GenericCostResult {
            prompt_cost: Decimal::ZERO,
            completion_cost: Decimal::ZERO,
        };
        if provider != VERTEX_PROVIDER || api_type != Some(VERTEX_SEARCH_API) {
            return zero;
        }
        let record = self
            .settings
            .lookup
            .effective_model_info(VERTEX_SEARCH_MODEL, None);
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
impl VectorStoreCost for RagPricing {
    #[cfg_attr(test, mutants::skip)]
    fn search_cost(
        &self,
        provider: &str,
        model: Option<&str>,
        _response: &VectorStoreSearchResponse,
    ) -> Option<GenericCostResult> {
        let resolved = model
            .filter(|name| name.contains('/'))
            .map(|slashed| {
                resolve(
                    &ResolutionRequest {
                        model: slashed,
                        custom_llm_provider: None,
                        api_base: None,
                        api_key: None,
                    },
                    &self.settings.lookup.resolution(),
                )
            })
            .transpose()
            .ok()?;
        let found = resolved
            .as_ref()
            .map_or(provider, |found| found.provider.slug());
        let api_type = resolved.as_ref().map(|found| found.model.as_str());
        Some(self.vector_cost(found, api_type))
    }
}
#[derive(Debug, thiserror::Error)]
pub(crate) enum BuildError {
    #[error("the pricing settings are not JSON of the expected shape: {0}")]
    Json(#[source] serde_json::Error),
    #[error(transparent)]
    Settings(#[from] crate::cost::settings::SettingsError),
}
#[cfg_attr(test, mutants::skip)]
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
