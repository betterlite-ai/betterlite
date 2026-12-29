mod tests;
use super::super::fields::{take_map, text_at};
use super::super::{EndpointError, GenericError, convert, text_options::names};
use super::{Instant, RequestMap, TEXT_COMPLETION_PROVIDER, TextSession, chat, object_field};
use betterlite_core::cost::context::ProviderInference;
use betterlite_core::cost::context::{CostResponse, IdentityRequest, billing_model_name};
use betterlite_core::cost::recording::identity::metadata::{base_model, uses_custom_pricing};
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_logging::logging_state::pricing::takes_custom_pricing;
use betterlite_models::{
    cost_usage::CostUsage,
    duration_cost::wall_clock::per_second_pricing_cost,
    lookup::{info::ModelQuery, resolve::find_info},
    price_lookup::{PriceLookup, PriceRecord, PricedModel},
    resolution::ProviderIdentity,
    source::CatalogSnapshot,
    token_cost::{GenericCostRequest, generic_cost_per_token, prompt_overlap::PromptExtras},
};
use betterlite_router::routing_baselines::pricing::priced_model;
use betterlite_router_ports::completion_ports::clients::TEXT_PRICING;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::cost::{CostError, CostInput, StreamLogging};
use betterlite_tokenizer::model_capabilities::BEDROCK_NAMES;
use chrono::{DateTime, Utc};
use jiff::tz::{TimeZoneDatabase, db};
use rust_decimal::Decimal;
use std::{convert::Infallible, sync::Arc, time::Duration};

pub(in crate::router_call::endpoints) struct Clock {
    elapsed: Box<dyn Fn() -> Duration + Send + Sync>,
    moment: fn() -> DateTime<Utc>,
    zones: &'static TimeZoneDatabase,
}
pub(in crate::router_call::endpoints) fn billing_clock() -> Clock {
    let start = Instant::now();
    Clock {
        elapsed: Box::new(move || start.elapsed()),
        moment: Utc::now,
        zones: db(),
    }
}

pub(in crate::router_call::endpoints) struct Pricing {
    catalog: Arc<CatalogSnapshot>,
    requested: String,
    router_model_id: Option<String>,
    pub(in crate::router_call::endpoints) chat: Option<chat::Policy>,
    base: Option<String>,
    custom: bool,
    prices: RequestMap,
    clock: Clock,
    provider: String,
    pub(super) service_tier: Option<String>,
}
impl Pricing {
    pub(in crate::router_call::endpoints) fn take(
        args: &mut RequestMap,
        session: &TextSession,
        clock: Clock,
    ) -> Result<Option<Self>, GenericError> {
        let Some(prices) = take_map(args, TEXT_PRICING)? else {
            return Ok(None);
        };
        let drops = names(args, "additional_drop_params")?;
        if drops.iter().any(|key| key == "stream") {
            return Ok(None);
        }
        let model = args.get("model").and_then(as_text).unwrap_or_default();
        let (prefix, name) = model.split_once('/').unwrap_or(("openai", model));
        let custom = text_at(args, "custom_llm_provider")?;
        let chat_model = session.capabilities.chat_models.contains(name);
        let provider = match custom.as_deref().unwrap_or(prefix) {
            "openai" if !chat_model => TEXT_COMPLETION_PROVIDER,
            other => other,
        };
        let info = args.get("model_info");
        let id = info.and_then(|data| object_field(data, "id"));
        let requested = name.to_owned();
        Ok(Some(Self {
            catalog: session.model_cost.load(),
            provider: provider.to_owned(),
            service_tier: text_at(args, "service_tier")?
                .filter(|_| !drops.iter().any(|key| key == "service_tier")),
            base: base_model(args).map_err(EndpointError::Invalid)?,
            custom: prices.contains_key("off_peak_pricing")
                || uses_custom_pricing(args).map_err(EndpointError::Invalid)?,
            router_model_id: id.and_then(as_text).map(str::to_owned),
            prices,
            chat: (provider == "openai")
                .then(|| chat::policy(session, args, &requested))
                .transpose()?,
            requested,
            clock,
        }))
    }
    fn cost(&self, input: &CostInput<'_>, elapsed: Duration) -> Option<Decimal> {
        let hidden = convert(input.hidden_params).ok()?;
        let response = CostResponse::Object {
            model: Some(input.model),
            hidden_params: Some(&hidden),
            response_ms: None,
        };
        let identity = IdentityRequest {
            model: Some(&self.requested),
            response: Some(&response),
            base_model: self.base.as_deref(),
            custom_pricing: Some(self.custom),
            custom_llm_provider: self.provider(),
            router_model_id: self.router_model_id.as_deref(),
            region_name: None,
        };
        let selected = billing_model_name(&identity, self, self)?;
        let model = [selected.as_str(), input.model, self.requested.as_str()]
            .into_iter()
            .find(|name| self.effective_model_info(name, self.provider()).is_some())?;
        let micros = i128::try_from(elapsed.as_micros()).ok()?;
        let millis = Decimal::try_from_i128_with_scale(micros, 3).ok()?;
        let timed = per_second_pricing_cost(model, self.provider(), Some(millis), self).ok()?;
        if let Some((prompt, output)) = timed {
            return prompt.checked_add(output);
        }
        let (usage, extras) = counters(input.usage).ok()?;
        let request = GenericCostRequest {
            model,
            custom_llm_provider: self.provider(),
            usage: &usage,
            prompt_extras: &extras,
            supplied_pricing: None,
            service_tier: self.service_tier.as_deref(),
            data_residency: None,
            vertex_location: None,
            moment: (self.clock.moment)(),
        };
        let rates = generic_cost_per_token(&request, self, self.clock.zones).ok()?;
        rates.prompt_cost.checked_add(rates.completion_cost)
    }
    fn catalog_price(&self, model: &str) -> Option<PricedModel> {
        let query = ModelQuery {
            model: model.strip_prefix("openai/").unwrap_or(model),
            provider: self.provider(),
        };
        let found = find_info(&self.catalog.catalog, &BEDROCK_NAMES, &query).ok()??;
        let raw = self.catalog.cost_map.entries.get(&found.key)?;
        let fields: RequestMap = serde_json::from_str(raw.get()).ok()?;
        takes_custom_pricing(&fields).then_some(())?;
        priced_model(&fields, None)
    }
}

impl ProviderInference for Pricing {
    type Failure = Infallible;
    fn inferred_provider(&self, _: &str) -> Result<ProviderIdentity, Self::Failure> {
        Ok(ProviderIdentity::Custom(self.provider.clone()))
    }
}
impl PriceLookup for Pricing {
    fn effective_model_info(&self, model: &str, _: Option<&str>) -> Option<PriceRecord> {
        self.effective_priced_model(model, self.provider())
            .map(|price| price.record)
    }
    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        if self.router_model_id.as_deref() == Some(key) {
            return self.effective_model_info(key, self.provider());
        }
        serde_json::from_str(self.catalog.cost_map.entries.get(key)?.get()).ok()
    }
    fn effective_priced_model(&self, model: &str, _: Option<&str>) -> Option<PricedModel> {
        let key = model
            .strip_prefix(&format!("{}/", self.provider))
            .unwrap_or(model);
        if self.router_model_id.as_deref() != Some(key) {
            return self.catalog_price(model);
        }
        let inherit = self.prices.contains_key("tiered_pricing")
            || self.prices.contains_key("off_peak_pricing");
        let backend = inherit
            .then(|| self.catalog_price(&self.requested))
            .flatten();
        priced_model(&self.prices, backend.as_ref())
    }
}
impl StreamLogging for Pricing {
    fn provider(&self) -> Option<&str> {
        Some(&self.provider)
    }
    fn response_cost(&self, input: &CostInput<'_>) -> Result<Option<Decimal>, CostError> {
        Ok(self.cost(input, (self.clock.elapsed)()))
    }
}

fn counters(usage: &Usage) -> Result<(CostUsage, PromptExtras), GenericError> {
    let mut tokens: CostUsage = convert(usage)?;
    tokens.completion_details = convert(&usage.completion_tokens_details)?;
    tokens.cache_read_tokens = usage.cache_read_input_tokens;
    let mut extras = PromptExtras::default();
    if let Some(prompt) = &usage.prompt_tokens_details {
        tokens.prompt_details = Some(convert(prompt)?);
        tokens.cache_read_tokens = prompt.cached_tokens.or(tokens.cache_read_tokens);
        extras.cache_write_tokens = prompt.cache_write_tokens;
        let created = usage.cache_creation_input_tokens;
        extras.cache_creation_tokens = prompt.cache_creation_tokens.or(created);
        extras.cache_creation_token_details = convert(&prompt.cache_creation_token_details)?;
        extras.cached_tokens_details = convert(&prompt.extra.get("cached_tokens_details"))?;
    }
    Ok((tokens, extras))
}
