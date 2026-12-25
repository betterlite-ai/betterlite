use crate::cost_service::CostService;
use crate::pass_through_logging::transcribe_logging::{TRANSCRIBE_PRICED_MODEL, TranscribeRates};
use betterlite_logging::fields::usage::Usage;
use betterlite_logging::fields::usage::parse::usage_from_mapping;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::tiered_pricing::Scalar;
use betterlite_transcribe::policy::cost::transcribe_cost_per_second;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use std::sync::Arc;

// One shared B193/B205 lookup behind the trait object several services take by value.
#[derive(Clone)]
pub struct SharedPrices {
    pub inner: Arc<dyn PriceLookup + Send + Sync>,
}
impl PriceLookup for SharedPrices {
    fn effective_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        self.inner.effective_model_info(model, custom_llm_provider)
    }
    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        self.inner.raw_cost_map_entry(key)
    }
    fn effective_priced_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        self.inner
            .effective_priced_model(model, custom_llm_provider)
    }
}

// The server's one cost service prices pass-through logs by its catalog lookup, as litellm.model_cost backs both
impl<Formulas, Client> PriceLookup for CostService<Formulas, Client> {
    fn effective_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        self.lookup.effective_model_info(model, custom_llm_provider)
    }
    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        self.lookup.raw_cost_map_entry(key)
    }
    fn effective_priced_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        self.lookup
            .effective_priced_model(model, custom_llm_provider)
    }
}

// The live catalog's transcribe entry, read as LiteLLM's cost_per_second; a missing or invalid entry stays None.
pub struct CatalogSpeechRates {
    pub prices: Arc<dyn PriceLookup + Send + Sync>,
}
impl TranscribeRates for CatalogSpeechRates {
    fn cost_per_second(&self) -> Option<Decimal> {
        let entry = self.prices.raw_cost_map_entry(TRANSCRIBE_PRICED_MODEL)?;
        let Scalar::Number(rate) = entry.get("input_cost_per_second")? else {
            return None;
        };
        let text = format!(
            "{{\"transcribe/StartTranscriptionJob\":{{\"input_cost_per_second\":{rate}}}}}"
        );
        transcribe_cost_per_second(&text)
    }
}

pub(super) fn usage_from_body(body: &Json) -> Usage {
    let Json::Object(fields) = body else {
        return Usage::default();
    };
    if let Some(Json::Object(usage)) = fields.get("usage") {
        return usage_from_mapping(usage).unwrap_or_default();
    }
    let Some(Json::Object(metadata)) = fields.get("usageMetadata") else {
        return Usage::default();
    };
    let mut mapping: JsonObject = IndexMap::new();
    for (source, target) in [
        ("promptTokenCount", "prompt_tokens"),
        ("candidatesTokenCount", "completion_tokens"),
        ("totalTokenCount", "total_tokens"),
        ("cachedContentTokenCount", "cache_read_input_tokens"),
    ] {
        if let Some(value) = metadata.get(source) {
            mapping.insert(target.to_owned(), value.clone());
        }
    }
    usage_from_mapping(&mapping).unwrap_or_default()
}
