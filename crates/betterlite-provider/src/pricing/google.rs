use std::sync::Arc;

use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_core::cost::call_price::policy::{
    CharacterPriceRequest, TokenPriceRequest, VertexRoute,
};
use betterlite_core::routes::CallType;
use betterlite_models::catalog::{BundledCatalog, CatalogEntry, ModelCatalog};
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::token_cost::error::TokenCostError;
use betterlite_models::token_cost::generic_cost_per_token as calculate_generic_cost;
use betterlite_models::token_cost::prompt_overlap::PromptExtras;
use betterlite_models::token_cost::regional;
use betterlite_models::token_cost::{GenericCostRequest, GenericCostResult};
use betterlite_models::usage_sum::Usage;
use betterlite_vertex::google_pricing::character::{CharacterRequest, cost_per_character};
use betterlite_vertex::google_pricing::delegate::{GenericTokenPricing, GenericTokenRequest};
use betterlite_vertex::google_pricing::error::GooglePricingError;
use betterlite_vertex::google_pricing::routing::{CostMetric, cost_router};
use betterlite_vertex::google_pricing::studio;
use betterlite_vertex::google_pricing::token::{TokenRequest, cost_per_token};
use betterlite_vertex::google_pricing::usage::GoogleUsage;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

// The installed Google policy: Vertex and Gemini charges run through the B1319 formulas, and their token rate
// and regional uplift come from B068's generic calculator over the bundled model cost map.
pub(super) fn token_cost(
    request: &TokenPriceRequest<'_>,
) -> Result<GenericCostResult, PolicyError> {
    match request.provider {
        "vertex_ai" | "vertex_ai_beta" => vertex_token_cost(request),
        "gemini" => studio_token_cost(request),
        provider => Err(unavailable(provider)),
    }
}

pub(super) fn character_cost(
    request: &CharacterPriceRequest<'_>,
) -> Result<GenericCostResult, PolicyError> {
    match request.provider {
        "vertex_ai" | "vertex_ai_beta" => vertex_character_cost(request),
        provider => Err(unavailable(provider)),
    }
}

pub(super) fn vertex_route(model: &str, call_type: CallType) -> Result<VertexRoute, PolicyError> {
    let mut bundled = BundledCatalog::default();
    let lookup = GoogleLookup {
        catalog: bundled.get(),
    };
    if lookup.entry(model, Some("vertex_ai")).is_none() {
        return Err(unavailable("vertex_ai"));
    }
    Ok(
        match cost_router(model, "vertex_ai", call_type_name(call_type)) {
            CostMetric::PerCharacter => VertexRoute::Character,
            CostMetric::PerToken => VertexRoute::Token,
        },
    )
}

fn vertex_token_cost(request: &TokenPriceRequest<'_>) -> Result<GenericCostResult, PolicyError> {
    let delegate = bundled_delegate(request.prompt_extras);
    let entry = delegate
        .lookup
        .entry(request.model, Some(request.provider))
        .ok_or_else(|| unavailable(request.provider))?;
    let usage = google_usage(request.usage);
    cost_per_token(
        &delegate,
        entry,
        &usage,
        &TokenRequest {
            model: request.model,
            custom_llm_provider: request.provider,
            service_tier: request.service_tier,
            vertex_location: request.vertex_location,
        },
    )
    .map_err(|error| pricing_failure(request.provider, &error))
}

fn studio_token_cost(request: &TokenPriceRequest<'_>) -> Result<GenericCostResult, PolicyError> {
    let delegate = bundled_delegate(request.prompt_extras);
    let usage = google_usage(request.usage);
    studio::cost_per_token(&delegate, request.model, &usage, request.service_tier)
        .map_err(|error| pricing_failure(request.provider, &error))
}

fn vertex_character_cost(
    request: &CharacterPriceRequest<'_>,
) -> Result<GenericCostResult, PolicyError> {
    let delegate = bundled_delegate(request.prompt_extras);
    let entry = delegate
        .lookup
        .entry(request.model, Some(request.provider))
        .ok_or_else(|| unavailable(request.provider))?;
    let usage = google_usage(request.usage);
    cost_per_character(
        &delegate,
        entry,
        &usage,
        &CharacterRequest {
            model: request.model,
            custom_llm_provider: request.provider,
            prompt_characters: request.prompt_characters.map(Decimal::from),
            completion_characters: request.completion_characters.map(Decimal::from),
            service_tier: request.service_tier,
            vertex_location: request.vertex_location,
        },
    )
    .map_err(|error| pricing_failure(request.provider, &error))
}

struct GoogleDelegate<'request> {
    lookup: GoogleLookup,
    prompt_extras: &'request PromptExtras,
    database: TimeZoneDatabase,
    moment: DateTime<Utc>,
}

// The pricing seam hands the policy no lookup, so the delegate reads the bundled model cost map the server embeds.
fn bundled_delegate<'request>(prompt_extras: &'request PromptExtras) -> GoogleDelegate<'request> {
    let mut bundled = BundledCatalog::default();
    GoogleDelegate {
        lookup: GoogleLookup {
            catalog: bundled.get(),
        },
        prompt_extras,
        database: TimeZoneDatabase::none(),
        moment: Utc::now(),
    }
}

impl GenericTokenPricing for GoogleDelegate<'_> {
    fn generic_cost_per_token(
        &self,
        request: &GenericTokenRequest<'_>,
    ) -> Result<GenericCostResult, TokenCostError> {
        let usage = CostUsage::from(request.usage);
        calculate_generic_cost(
            &GenericCostRequest {
                model: request.model,
                custom_llm_provider: Some(request.custom_llm_provider),
                usage: &usage,
                prompt_extras: self.prompt_extras,
                supplied_pricing: None,
                service_tier: request.service_tier,
                data_residency: None,
                vertex_location: request.vertex_location,
                moment: self.moment,
            },
            &self.lookup,
            &self.database,
        )
    }

    fn vertex_endpoint_uplift(
        &self,
        record: &CatalogEntry,
        vertex_location: Option<&str>,
    ) -> Decimal {
        regional::vertex_endpoint_uplift(&record_of(record).unwrap_or_default(), vertex_location)
    }
}

struct GoogleLookup {
    catalog: Arc<ModelCatalog>,
}

impl GoogleLookup {
    // get_model_info: the provider-prefixed key first, then the model as the call names it
    fn entry(&self, model: &str, custom_llm_provider: Option<&str>) -> Option<&CatalogEntry> {
        custom_llm_provider
            .map(|provider| format!("{}/{model}", catalog_provider(provider)))
            .as_deref()
            .and_then(|key| self.catalog_entry(key))
            .or_else(|| self.catalog_entry(model))
    }

    fn catalog_entry(&self, key: &str) -> Option<&CatalogEntry> {
        let canonical = self.catalog.lookup.get(key)?;
        self.catalog.entries.get(canonical.as_ref())
    }
}

impl PriceLookup for GoogleLookup {
    fn effective_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        record_of(self.entry(model, custom_llm_provider)?)
    }

    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        self.catalog_entry(key).and_then(record_of)
    }

    fn effective_priced_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        Some(PricedModel {
            record: self.effective_model_info(model, custom_llm_provider)?,
            tiered_pricing: Vec::new(),
            off_peak_pricing: None,
            off_peak_cache_read_present: false,
        })
    }
}

// The map's price fields as the record shape B068's calculator reads, the round trip the shared catalog prices use.
fn record_of(entry: &CatalogEntry) -> Option<PriceRecord> {
    serde_json::from_value(serde_json::to_value(&entry.prices).ok()?).ok()
}

// get_model_info prices a vertex_ai_beta call from its vertex_ai record.
fn catalog_provider(provider: &str) -> &str {
    if provider == "vertex_ai_beta" {
        "vertex_ai"
    } else {
        provider
    }
}

// cost_router only separates the two embedding call types; every other call behaves as a completion.
fn call_type_name(call_type: CallType) -> &'static str {
    if call_type == CallType::Embedding {
        "embedding"
    } else if call_type == CallType::Aembedding {
        "aembedding"
    } else {
        "completion"
    }
}

fn google_usage(usage: &CostUsage) -> GoogleUsage {
    GoogleUsage {
        tokens: Usage::from(usage),
        ..GoogleUsage::default()
    }
}

// The policy seam types every refusal as one unavailable provider, so the formula's own error only reaches the log.
fn pricing_failure(provider: &str, error: &GooglePricingError) -> PolicyError {
    tracing::warn!(provider, %error, "google pricing failed");
    unavailable(provider)
}

fn unavailable(provider: &str) -> PolicyError {
    PolicyError::UnavailableAdapter(provider.to_owned())
}

mod tests;
