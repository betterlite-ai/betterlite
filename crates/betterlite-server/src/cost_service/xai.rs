use std::sync::{Mutex, PoisonError};

use betterlite_core::cost::call_price::error::CallPriceError;
use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_core::cost::call_price::policy::{ProviderPricePolicy, TokenPriceRequest};
use betterlite_core::cost::completion::error::CompletionCostError;
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::modality_cost::error::ModalityCostError as Modality;
use betterlite_models::off_peak::rate::OffPeakRateError::{NonFinite, Unrepresentable};
use betterlite_models::price_lookup::PriceLookup;
use betterlite_models::tiered_pricing::TieredPricingError::{
    MalformedRange, Rate as TierRate, UnsupportedRateShape,
};
use betterlite_models::token_cost::error::TokenCostError;
use betterlite_models::token_cost::{self, GenericCostRequest, GenericCostResult};
use betterlite_models::token_rates::TokenRateError;
use betterlite_openai::xai_usage::error::XaiUsageError;
use betterlite_openai::xai_usage::{GenericTokenPricing, XaiUsage, cost_per_token};
use betterlite_streaming::streamed_response_assembly::cost::XAI_PROVIDER;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

use super::response::ChargeResult;

pub(super) struct XaiPricing<'call> {
    pub lookup: &'call (dyn PriceLookup + Sync),
    pub database: &'call TimeZoneDatabase,
    pub moment: DateTime<Utc>,
    pub unmapped: Mutex<Option<TokenCostError>>,
}

impl XaiPricing<'_> {
    // PolicyError has no generic pricing variant. Only restore the final candidate's failure.
    pub(super) fn finish(self, result: ChargeResult) -> ChargeResult {
        if let Err(CompletionCostError::Price(CallPriceError::Policy(
            PolicyError::UnavailableAdapter(provider),
        ))) = &result
            && provider == XAI_PROVIDER
            && let Some(source) = self
                .unmapped
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner)
        {
            return Err(CompletionCostError::Price(CallPriceError::Generic(source)));
        }
        result
    }

    fn policy_error(&self, cause: TokenCostError) -> PolicyError {
        match cause {
            TokenCostError::Overflow | TokenCostError::Rate(TokenRateError::Overflow) => {
                PolicyError::Overflow
            }
            TokenCostError::InvalidGeoMultiplier { source, .. }
            | TokenCostError::Rate(
                TokenRateError::Rate { source, .. }
                | TokenRateError::Tier(TierRate(source))
                | TokenRateError::OffPeak(Unrepresentable { source, .. }),
            ) => PolicyError::InvalidPrice(source),
            TokenCostError::Modality(error) => self.modality_error(error),
            TokenCostError::UnknownModel
            | TokenCostError::UnsupportedGeoMultiplierShape { .. }
            | TokenCostError::Rate(
                TokenRateError::InvalidThreshold { .. }
                | TokenRateError::Tier(UnsupportedRateShape(_) | MalformedRange)
                | TokenRateError::OffPeak(NonFinite { .. }),
            ) => self.preserve(cause),
        }
    }

    fn modality_error(&self, cause: Modality) -> PolicyError {
        match cause {
            Modality::CacheAllocationOverflow
            | Modality::ReasoningRemovalOverflow
            | Modality::PromptCostOverflow
            | Modality::CacheWritingCostOverflow
            | Modality::Component(TokenRateError::Overflow) => PolicyError::Overflow,
            Modality::Rate(TierRate(source))
            | Modality::Component(TokenRateError::Rate { source, .. }) => {
                PolicyError::InvalidPrice(source)
            }
            Modality::Rate(UnsupportedRateShape(_) | MalformedRange)
            | Modality::Component(
                TokenRateError::InvalidThreshold { .. }
                | TokenRateError::Tier(UnsupportedRateShape(_) | MalformedRange | TierRate(_))
                | TokenRateError::OffPeak(NonFinite { .. } | Unrepresentable { .. }),
            ) => self.preserve(TokenCostError::Modality(cause)),
        }
    }

    fn preserve(&self, cause: TokenCostError) -> PolicyError {
        *self.unmapped.lock().unwrap_or_else(PoisonError::into_inner) = Some(cause);
        PolicyError::UnavailableAdapter(XAI_PROVIDER.to_owned())
    }
}

impl ProviderPricePolicy for XaiPricing<'_> {
    fn token_cost(&self, input: &TokenPriceRequest<'_>) -> Result<GenericCostResult, PolicyError> {
        // The prepared usage has already dropped the provider quote for custom pricing.
        let usage = XaiUsage {
            tokens: input.usage.clone(),
            cost: input.usage.numeric_extras.get("cost").copied(),
            cost_in_usd_ticks: None,
            server_side_tool_usage_details: None,
        };
        let delegate = XaiTokens(self, input);
        let (prompt_cost, completion_cost) = cost_per_token(&delegate, input.model, &usage)
            .map_err(|error| match error {
                XaiUsageError::Overflow => PolicyError::Overflow,
                XaiUsageError::Pricing(cause) => self.policy_error(cause),
            })?;
        Ok(GenericCostResult {
            prompt_cost,
            completion_cost,
        })
    }
}

struct XaiTokens<'call>(&'call XaiPricing<'call>, &'call TokenPriceRequest<'call>);

impl GenericTokenPricing for XaiTokens<'_> {
    fn generic_cost_per_token(
        &self,
        model: &str,
        provider: &str,
        usage: &CostUsage,
    ) -> Result<GenericCostResult, TokenCostError> {
        let Self(policy, request) = self;
        let input = GenericCostRequest {
            model,
            custom_llm_provider: Some(provider),
            usage,
            prompt_extras: request.prompt_extras,
            supplied_pricing: None,
            service_tier: request.service_tier,
            data_residency: None,
            vertex_location: None,
            moment: policy.moment,
        };
        token_cost::generic_cost_per_token(&input, policy.lookup, policy.database)
    }
}
