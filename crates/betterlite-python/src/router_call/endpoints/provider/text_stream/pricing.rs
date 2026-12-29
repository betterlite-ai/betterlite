mod tests;

use super::super::{GenericError, convert};
use betterlite_core::cost::context::{
    CostResponse, IdentityRequest, ProviderInference, billing_model_name,
};
use betterlite_core::cost::usage::tiers::resolve_billable_service_tier;
use betterlite_logging::datadog_llm_obs::values::as_text;
use betterlite_logging::logging_state::pricing::takes_custom_pricing;
use betterlite_models::{
    cost_usage::CostUsage,
    duration_cost::wall_clock::per_second_pricing_cost,
    price_lookup::{PriceLookup, PriceRecord, PricedModel},
    resolution::ProviderIdentity,
    source::{CatalogSnapshot, CatalogStore},
    token_cost::{GenericCostRequest, generic_cost_per_token, prompt_overlap::PromptExtras},
};
use betterlite_openai::text_completion_transport::call::TextCompletionRequest;
use betterlite_router::routing_baselines::pricing::priced_model;
use betterlite_router_ports::completion_ports::clients::TEXT_PRICING;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::cost::{CostError, CostInput, StreamLogging};
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Plan {
    router_model_id: Option<String>,
    custom_pricing: bool,
    chat: bool,
    base_model: Option<String>,
    prices: RequestMap,
    service_tier: Option<String>,
}

pub(super) struct Clock {
    pub(super) elapsed: Box<dyn Fn() -> Duration + Send + Sync>,
    pub(super) moment: fn() -> DateTime<Utc>,
    pub(super) zones: &'static TimeZoneDatabase,
}

pub(super) struct Pricing {
    catalog: Arc<CatalogSnapshot>,
    requested: String,
    plan: Plan,
    clock: Clock,
    provider: String,
}

impl Pricing {
    pub(super) fn take(
        store: &CatalogStore,
        request: &mut TextCompletionRequest,
        clock: Clock,
    ) -> Result<(Option<Self>, bool), GenericError> {
        if !request.acompletion {
            return Ok((None, false));
        }
        let options = &mut request.optional_params;
        let entry = options.remove(TEXT_PRICING).or_else(|| {
            options
                .get_mut("extra_body")?
                .as_object_mut()?
                .remove(TEXT_PRICING)
        });
        let Some(value) = entry else {
            return Ok((None, false));
        };
        if let Some(body) = options.get("extra_body").and_then(|item| item.as_object())
            && body.is_empty()
        {
            options.remove("extra_body");
        }
        let model = request.model.as_deref().unwrap_or_default();
        let mut plan: Plan = convert(&value)?;
        plan.service_tier = options
            .get("service_tier")
            .and_then(|tier| tier.as_str())
            .map(str::to_owned);
        let chat = plan.chat;
        Ok((Some(Self::new(store, model, plan, clock)), chat))
    }

    fn new(store: &CatalogStore, model: &str, plan: Plan, clock: Clock) -> Self {
        let name = plan.prices.get("litellm_provider").and_then(as_text);
        let provider = name.unwrap_or("openai").to_owned();
        Self {
            catalog: store.load(),
            requested: model.to_owned(),
            plan,
            clock,
            provider,
        }
    }

    pub(super) fn set_served_tier(&mut self, served: Option<&str>) {
        let requested = self.plan.service_tier.as_deref();
        self.plan.service_tier = resolve_billable_service_tier(requested, served);
    }

    fn selected(&self, input: &CostInput<'_>) -> Option<String> {
        let hidden = convert(input.hidden_params).ok()?;
        let response = CostResponse::Object {
            model: Some(input.model),
            hidden_params: Some(&hidden),
            response_ms: None,
        };
        let request = IdentityRequest {
            model: Some(&self.requested),
            response: Some(&response),
            base_model: self.plan.base_model.as_deref(),
            custom_pricing: Some(self.plan.custom_pricing),
            custom_llm_provider: self.provider(),
            router_model_id: self.plan.router_model_id.as_deref(),
            region_name: None,
        };
        billing_model_name(&request, self, self)
    }

    fn cost(&self, input: &CostInput<'_>, elapsed: Duration) -> Option<Decimal> {
        let selected = self.selected(input);
        let candidates = [
            selected.as_deref(),
            Some(input.model),
            Some(&self.requested),
        ];
        let model = candidates
            .into_iter()
            .flatten()
            .find(|name| self.effective_model_info(name, self.provider()).is_some())?;
        let micros = i128::try_from(elapsed.as_micros()).ok()?;
        let millis = Decimal::try_from_i128_with_scale(micros, 3).ok()?;
        if let Some((prompt, output)) =
            per_second_pricing_cost(model, self.provider(), Some(millis), self).ok()?
        {
            return prompt.checked_add(output);
        }
        let (usage, extras) = counters(input.usage).ok()?;
        let request = GenericCostRequest {
            model,
            custom_llm_provider: self.provider(),
            usage: &usage,
            prompt_extras: &extras,
            supplied_pricing: None,
            service_tier: self.plan.service_tier.as_deref(),
            data_residency: None,
            vertex_location: None,
            moment: (self.clock.moment)(),
        };
        let rates = generic_cost_per_token(&request, self, self.clock.zones).ok()?;
        rates.prompt_cost.checked_add(rates.completion_cost)
    }

    fn entry(&self, key: &str) -> Option<PricedModel> {
        if self.plan.router_model_id.as_deref() == Some(key) {
            return priced_model(&self.plan.prices, None);
        }
        let raw = self.catalog.cost_map.entries.get(key)?;
        let fields = serde_json::from_str(raw.get()).ok()?;
        if takes_custom_pricing(&fields) {
            priced_model(&fields, None)
        } else {
            None
        }
    }
}

impl ProviderInference for Pricing {
    type Failure = Infallible;

    fn inferred_provider(&self, _model: &str) -> Result<ProviderIdentity, Self::Failure> {
        Ok(ProviderIdentity::Custom(self.provider.clone()))
    }
}

impl PriceLookup for Pricing {
    fn effective_model_info(&self, model: &str, provider: Option<&str>) -> Option<PriceRecord> {
        self.effective_priced_model(model, provider)
            .map(|price| price.record)
    }

    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        self.entry(key).map(|price| price.record)
    }

    fn effective_priced_model(&self, model: &str, provider: Option<&str>) -> Option<PricedModel> {
        self.entry(model).or_else(|| {
            let bare = model.strip_prefix(provider?)?.strip_prefix('/')?;
            self.entry(bare)
        })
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
    let details = usage.prompt_tokens_details.as_ref();
    let completion = usage.completion_tokens_details.as_ref();
    let tokens = CostUsage {
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        total_tokens: usage.total_tokens,
        prompt_details: details.map(convert).transpose()?,
        completion_details: completion.map(convert).transpose()?,
        cache_read_tokens: details
            .and_then(|data| data.cached_tokens)
            .or(usage.cache_read_input_tokens),
        numeric_extras: BTreeMap::new(),
    };
    let mut extras = PromptExtras::default();
    if let Some(prompt) = details {
        extras.cache_write_tokens = prompt.cache_write_tokens;
        extras.cache_creation_tokens = prompt
            .cache_creation_tokens
            .or(usage.cache_creation_input_tokens);
        let creation = prompt.cache_creation_token_details.as_ref();
        extras.cache_creation_token_details = creation.map(convert).transpose()?;
        let cached = prompt.extra.get("cached_tokens_details");
        extras.cached_tokens_details = cached.map(convert).transpose()?;
    }
    Ok((tokens, extras))
}
