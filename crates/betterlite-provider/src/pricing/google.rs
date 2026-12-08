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
use betterlite_vertex::google_pricing::usage::{GoogleUsage, ServerToolUse};
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

// The installed Google policy: B1319's formulas price Vertex and Gemini calls from B068's calculator over the bundled map.
pub(super) fn token_cost(
    request: &TokenPriceRequest<'_>,
) -> Result<GenericCostResult, PolicyError> {
    match request.provider {
        "vertex_ai" | "vertex_ai_beta" => vertex_cost(VertexPrice::Token(request)),
        "gemini" => studio_token_cost(request),
        provider => Err(PolicyError::UnavailableAdapter(provider.to_owned())),
    }
}

pub(super) fn character_cost(
    request: &CharacterPriceRequest<'_>,
) -> Result<GenericCostResult, PolicyError> {
    require_vertex(request.provider)?;
    vertex_cost(VertexPrice::Character(request))
}

// only Vertex bills per character; every other provider has no character rate
fn require_vertex(provider: &str) -> Result<(), PolicyError> {
    let vertex = ["vertex_ai", "vertex_ai_beta"];
    if vertex.contains(&provider) {
        return Ok(());
    }
    Err(PolicyError::UnavailableAdapter(provider.to_owned()))
}

pub(super) fn vertex_route(model: &str, call_type: CallType) -> Result<VertexRoute, PolicyError> {
    let mut bundled = BundledCatalog::default();
    let catalog = bundled.get();
    if record_entry(&catalog, model, Some("vertex_ai")).is_none() {
        return Err(PolicyError::UnavailableAdapter("vertex_ai".to_owned()));
    }
    Ok(
        match cost_router(model, "vertex_ai", call_type_name(call_type)) {
            CostMetric::PerCharacter => VertexRoute::Character,
            CostMetric::PerToken => VertexRoute::Token,
        },
    )
}

// The two vertex formulas share their inputs, so one function prepares them and picks the formula by the call's metric.
enum VertexPrice<'call, 'request> {
    Token(&'call TokenPriceRequest<'request>),
    Character(&'call CharacterPriceRequest<'request>),
}

struct GooglePriceInput<'request> {
    model: &'request str,
    provider: &'request str,
    service_tier: Option<&'request str>,
    vertex_location: Option<&'request str>,
    prompt_extras: &'request PromptExtras,
    usage: GoogleUsage,
    characters: Option<(Option<i64>, Option<i64>)>,
}

fn vertex_cost(price: VertexPrice<'_, '_>) -> Result<GenericCostResult, PolicyError> {
    let input = prepare_input(price);
    let delegate = bundled_delegate(input.prompt_extras);
    let Some(entry) = record_entry(&delegate.lookup.catalog, input.model, Some(input.provider))
    else {
        return Err(PolicyError::UnavailableAdapter(input.provider.to_owned()));
    };
    let formula = match input.characters {
        None => cost_per_token(
            &delegate,
            entry,
            &input.usage,
            &TokenRequest {
                model: input.model,
                custom_llm_provider: input.provider,
                service_tier: input.service_tier,
                vertex_location: input.vertex_location,
            },
        ),
        Some((prompt, completion)) => cost_per_character(
            &delegate,
            entry,
            &input.usage,
            &CharacterRequest {
                model: input.model,
                custom_llm_provider: input.provider,
                prompt_characters: prompt.map(Decimal::from),
                completion_characters: completion.map(Decimal::from),
                service_tier: input.service_tier,
                vertex_location: input.vertex_location,
            },
        ),
    };
    formula.map_err(|error| pricing_failure(input.provider, &error))
}

// both vertex formulas read the same request fields, so one conversion prepares their shared input
fn prepare_input<'request>(price: VertexPrice<'_, 'request>) -> GooglePriceInput<'request> {
    match price {
        VertexPrice::Token(request) => GooglePriceInput {
            model: request.model,
            provider: request.provider,
            service_tier: request.service_tier,
            vertex_location: request.vertex_location,
            prompt_extras: request.prompt_extras,
            usage: google_usage(request.usage),
            characters: None,
        },
        VertexPrice::Character(request) => GooglePriceInput {
            model: request.model,
            provider: request.provider,
            service_tier: request.service_tier,
            vertex_location: request.vertex_location,
            prompt_extras: request.prompt_extras,
            usage: google_usage(request.usage),
            characters: Some((request.prompt_characters, request.completion_characters)),
        },
    }
}

fn studio_token_cost(request: &TokenPriceRequest<'_>) -> Result<GenericCostResult, PolicyError> {
    let delegate = bundled_delegate(request.prompt_extras);
    let usage = google_usage(request.usage);
    studio::cost_per_token(&delegate, request.model, &usage, request.service_tier)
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
        let serialized = serde_json::to_value(&record.prices).unwrap_or_default();
        let prices: PriceRecord = serde_json::from_value(serialized).unwrap_or_default();
        regional::vertex_endpoint_uplift(&prices, vertex_location)
    }
}

struct GoogleLookup {
    catalog: Arc<ModelCatalog>,
}

// get_model_info: the provider-prefixed key first, then the model as the call names it
fn record_entry<'catalog>(
    catalog: &'catalog ModelCatalog,
    model: &str,
    provider: Option<&str>,
) -> Option<&'catalog CatalogEntry> {
    let prefixed = provider.map(|custom| format!("{}/{model}", catalog_provider(custom)));
    if let Some(key) = prefixed.as_deref()
        && let Some(canonical) = catalog.lookup.get(key)
    {
        return catalog.entries.get(canonical.as_ref());
    }
    let canonical = catalog.lookup.get(model)?;
    catalog.entries.get(canonical.as_ref())
}

// the price record a cost map entry's prices decode to
fn price_record(entry: &CatalogEntry) -> Option<PriceRecord> {
    let serialized = serde_json::to_value(&entry.prices).ok()?;
    let record = serde_json::from_value(serialized).ok()?;
    Some(record)
}

impl PriceLookup for GoogleLookup {
    fn effective_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        price_record(record_entry(&self.catalog, model, custom_llm_provider)?)
    }

    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        let canonical = self.catalog.lookup.get(key)?;
        let entry = self.catalog.entries.get(canonical.as_ref())?;
        price_record(entry)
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
        server_tool_use: ServerToolUse::default(),
    }
}

// The policy seam types every refusal as one unavailable provider, so the formula's own error only reaches the log.
fn pricing_failure(provider: &str, error: &GooglePricingError) -> PolicyError {
    tracing::warn!(provider, %error, "google pricing failed");
    PolicyError::UnavailableAdapter(provider.to_owned())
}

mod tests;
