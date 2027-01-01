use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_core::cost::call_price::policy::{
    CharacterPriceRequest, TokenPriceRequest, VertexRoute,
};
use betterlite_core::routes::CallType;
use betterlite_models::catalog::{CatalogEntry, ModelCatalog};
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::lookup::info::ModelQuery;
use betterlite_models::lookup::resolve::find_info;
use betterlite_models::price_fields::nested::TierPricing;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::tiered_pricing::{Scalar, Tier, TierRange};
use betterlite_models::token_cost::error::TokenCostError;
use betterlite_models::token_cost::generic_cost_per_token as calculate_generic_cost;
use betterlite_models::token_cost::prompt_overlap::PromptExtras;
use betterlite_models::token_cost::regional;
use betterlite_models::token_cost::{GenericCostRequest, GenericCostResult};
use betterlite_models::usage_sum::Usage;
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;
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

// The installed Google policy: B1319's formulas price Vertex and Gemini calls from B068's calculator over the request catalog.
pub(super) fn token_cost(
    request: &TokenPriceRequest<'_>,
) -> Result<GenericCostResult, PolicyError> {
    match request.provider {
        "vertex_ai" | "vertex_ai_beta" => vertex_cost(request, None),
        "gemini" => studio_token_cost(request),
        provider => Err(PolicyError::UnavailableAdapter(provider.to_owned())),
    }
}

pub(super) fn character_cost(
    request: &CharacterPriceRequest<'_>,
) -> Result<GenericCostResult, PolicyError> {
    require_vertex(request.provider)?;
    let input = TokenPriceRequest {
        catalog: request.catalog,
        moment: request.moment,
        database: request.database,
        model: request.model,
        provider: request.provider,
        usage: request.usage,
        prompt_extras: request.prompt_extras,
        service_tier: request.service_tier,
        vertex_location: request.vertex_location,
    };
    vertex_cost(
        &input,
        Some((request.prompt_characters, request.completion_characters)),
    )
}

// only Vertex bills per character; every other provider has no character rate
fn require_vertex(provider: &str) -> Result<(), PolicyError> {
    let vertex = ["vertex_ai", "vertex_ai_beta"];
    if vertex.contains(&provider) {
        return Ok(());
    }
    Err(PolicyError::UnavailableAdapter(provider.to_owned()))
}

pub(super) fn vertex_route(
    model: &str,
    call_type: CallType,
    catalog: &ModelCatalog,
) -> Result<VertexRoute, PolicyError> {
    if record_entry(catalog, model, Some("vertex_ai")).is_none() {
        return Err(PolicyError::UnavailableAdapter("vertex_ai".to_owned()));
    }
    Ok(
        match cost_router(model, "vertex_ai", call_type_name(call_type)) {
            CostMetric::PerCharacter => VertexRoute::Character,
            CostMetric::PerToken => VertexRoute::Token,
        },
    )
}

fn vertex_cost(
    input: &TokenPriceRequest<'_>,
    characters: Option<(Option<i64>, Option<i64>)>,
) -> Result<GenericCostResult, PolicyError> {
    let delegate = GoogleDelegate::from(input);
    let usage = google_usage(input.usage);
    let Some(entry) = record_entry(input.catalog, input.model, Some(input.provider)) else {
        return Err(PolicyError::UnavailableAdapter(input.provider.to_owned()));
    };
    let formula = match characters {
        None => cost_per_token(
            &delegate,
            entry,
            &usage,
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
            &usage,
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

impl<'request> From<&TokenPriceRequest<'request>> for GoogleDelegate<'request> {
    fn from(request: &TokenPriceRequest<'request>) -> Self {
        Self {
            lookup: GoogleLookup {
                catalog: request.catalog,
            },
            prompt_extras: request.prompt_extras,
            moment: request.moment,
            database: request.database,
        }
    }
}

fn studio_token_cost(request: &TokenPriceRequest<'_>) -> Result<GenericCostResult, PolicyError> {
    let delegate = GoogleDelegate::from(request);
    let usage = google_usage(request.usage);
    studio::cost_per_token(&delegate, request.model, &usage, request.service_tier)
        .map_err(|error| pricing_failure(request.provider, &error))
}

struct GoogleDelegate<'request> {
    lookup: GoogleLookup<'request>,
    moment: DateTime<Utc>,
    database: &'request TimeZoneDatabase,
    prompt_extras: &'request PromptExtras,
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
            self.database,
        )
    }

    fn vertex_endpoint_uplift(
        &self,
        record: &CatalogEntry,
        vertex_location: Option<&str>,
    ) -> Decimal {
        let prices = transcode(&record.prices).unwrap_or_default();
        regional::vertex_endpoint_uplift(&prices, vertex_location)
    }
}

struct GoogleLookup<'request> {
    catalog: &'request ModelCatalog,
}

// get_model_info resolves the vertex aliases, the -NNN strip and the provider-filtered candidates before the cost map
fn record_entry<'catalog>(
    catalog: &'catalog ModelCatalog,
    model: &str,
    provider: Option<&str>,
) -> Option<&'catalog CatalogEntry> {
    let query = ModelQuery { model, provider };
    let resolved = find_info(catalog, &BEDROCK_NAMES, &query).ok().flatten()?;
    let canonical = catalog.lookup.get(resolved.key.as_str())?;
    catalog.entries.get(canonical.as_ref())
}

// Decimal serialization preserves exact prices as text, but tier selection needs numeric bounds.
fn token_tier(source: &TierPricing) -> Option<Tier> {
    let mut tier: Tier = transcode(source).ok()?;
    tier.range = match &source.range {
        None => TierRange::Missing,
        Some(bounds) => TierRange::Values(
            bounds
                .iter()
                .map(|bound| bound.to_string().parse().ok().map(Scalar::Number))
                .collect::<Option<_>>()?,
        ),
    };
    Some(tier)
}

impl PriceLookup for GoogleLookup<'_> {
    fn effective_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        let entry = record_entry(self.catalog, model, custom_llm_provider)?;
        transcode(&entry.prices).ok()
    }

    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        let canonical = self.catalog.lookup.get(key)?;
        let entry = self.catalog.entries.get(canonical.as_ref())?;
        transcode(&entry.prices).ok()
    }

    fn effective_priced_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        let prices = &record_entry(self.catalog, model, custom_llm_provider)?.prices;
        Some(PricedModel {
            record: transcode(prices).ok()?,
            tiered_pricing: prices.tiers.iter().map(token_tier).collect::<Option<_>>()?,
            off_peak_pricing: transcode(&prices.off_peak).ok()?,
            off_peak_cache_read_present: prices
                .off_peak
                .as_ref()
                .is_some_and(|block| block.cache_read_input_token_cost.is_some()),
        })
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
