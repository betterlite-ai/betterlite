use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::SystemTime;

use betterlite_core::cost::call_price::model_names::{
    PrefetchTarget, ends_before_breakdown, is_video_call, names_for, normalized_usage,
    select_prefetch_target, video_fetches_metadata,
};
use betterlite_core::cost::completion::args::CompletionArgs;
use betterlite_core::cost::completion::error::CompletionCostError;
use betterlite_core::cost::completion::lookup::CatalogLookup;
use betterlite_core::cost::completion::reading;
use betterlite_core::cost::completion::resolver::{
    MetadataCacheKind as Cache, prefetch_target, uses_full_cache,
};
use betterlite_core::cost::completion::tool_source::tool_metadata;
use betterlite_core::cost::response::response_cost_calculator;
use betterlite_core::routes::CallType;
use betterlite_logging::cost_breakdown::CostBreakdownTarget;
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_provider::pricing::grounding::GroundingFormulas;
use betterlite_provider::pricing::image::error::ImagePolicyError;
use futures_util::future::BoxFuture;
use rust_decimal::Decimal;

use super::{Call, CostService, effective_call_type, provider_stated_cost};

pub(super) type ChargeResult = Result<Decimal, CompletionCostError<ImagePolicyError>>;

// Awaited charges wait for metadata. B068 polls a borrowed charge once and can only use cached prices.
pub struct CompletionCharge<'charge> {
    pub(super) prefetch: BoxFuture<'charge, ()>,
    pub(super) pricing: BoxFuture<'charge, ChargeResult>,
}

impl<'charge> IntoFuture for CompletionCharge<'charge> {
    type Output = ChargeResult;
    type IntoFuture = BoxFuture<'charge, ChargeResult>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            self.prefetch.await;
            self.pricing.await
        })
    }
}

impl Future for &mut CompletionCharge<'_> {
    type Output = ChargeResult;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_mut().pricing.as_mut().poll(cx)
    }
}

// response_cost_calculator with every collaborator the cost service owns.
pub async fn response_cost<Formulas, Target, Clock, Client>(
    service: &CostService<Formulas, Client>,
    call: &Call<'_, '_>,
    cache_hit: Option<bool>,
    clock: &mut Clock,
    target: Option<&mut Target>,
) -> Result<Decimal, CompletionCostError<ImagePolicyError>>
where
    Formulas: GroundingFormulas + Copy + Send + Sync + 'static,
    Client: ModelInfoClient + 'static,
    Target: CostBreakdownTarget + Send,
    Clock: FnMut() -> SystemTime + Send,
{
    let bound = service.bound_at(call.args.billing.model, reading(clock)?);
    if cache_hit != Some(true) && !provider_stated_cost(call.args.billing.response) {
        prefetch_for_charge(service, call.args, target.is_some()).await;
    }
    let calculator = service.calculator(&bound, call);
    response_cost_calculator(&calculator, call.args, cache_hit, clock, target).await
}

pub(super) async fn prefetch_for_charge<Formulas, Client>(
    service: &CostService<Formulas, Client>,
    args: &CompletionArgs<'_>,
    breakdown: bool,
) where
    Formulas: Sync,
    Client: ModelInfoClient,
{
    let Some(hf) = &service.hf else {
        return;
    };
    let kind = effective_call_type(&args.billing);
    let Some(target) = charge_target(service, args, kind) else {
        return;
    };
    let Some(provider) = target.provider.as_deref() else {
        return;
    };
    let lookup = &service.lookup;
    let model = &target.model;
    if ends_before_breakdown(args, kind) {
        lookup.prefetch_with(Cache::Full, hf, model, provider).await;
        return;
    }
    if let Some((cache, key, resolved)) = rate_key(lookup, args, kind, &target) {
        lookup.prefetch_with(cache, hf, &key, &resolved).await;
    }
    let usage = normalized_usage(args);
    let tools = &args.charge.tools;
    if tools.google_maps_requests.is_some() {
        lookup.prefetch_with(Cache::Tool, hf, model, provider).await;
    }
    if let Some(cache) = tool_metadata(tools, provider, usage.as_ref()) {
        lookup.prefetch_with(cache, hf, model, provider).await;
    }
    if breakdown && args.charge.custom_cost_per_token.is_none() && usage.is_some() {
        lookup.prefetch_with(Cache::Full, hf, model, provider).await;
    }
}

fn charge_target<Formulas, Client>(
    service: &CostService<Formulas, Client>,
    args: &CompletionArgs<'_>,
    kind: CallType,
) -> Option<PrefetchTarget> {
    args.billing.model?;
    let lookup = &service.lookup;
    let candidate = prefetch_target(lookup, &args.billing)?;
    if ends_before_breakdown(args, kind) {
        if is_video_call(kind) {
            return video_fetches_metadata(lookup, args).then_some(candidate);
        }
        if kind == CallType::PrivateArealtime {
            return Some(candidate);
        }
        if !matches!(kind, CallType::Search | CallType::Asearch) {
            return None;
        }
    }
    if matches!(kind, CallType::Ocr | CallType::Aocr)
        && args.charge.custom_cost_per_token.is_none()
        && args.charge.custom_cost_per_second.is_none()
    {
        args.charge.ocr_billing?.validate().ok()?;
    }
    select_prefetch_target(lookup, &service.models, candidate, kind, &service.tiers)
}

fn rate_key(
    lookup: &CatalogLookup,
    args: &CompletionArgs<'_>,
    kind: CallType,
    target: &PrefetchTarget,
) -> Option<(Cache, String, String)> {
    if args.charge.custom_cost_per_token.is_some() || args.charge.custom_cost_per_second.is_some() {
        return None;
    }
    let names = names_for(
        &target.model,
        target.provider.as_deref(),
        target.region.as_deref(),
        lookup,
        &lookup.resolution(),
    )
    .ok()?;
    let cache = if uses_full_cache(kind) {
        Cache::Full
    } else {
        Cache::Helper
    };
    let key = if matches!(
        kind,
        CallType::Speech | CallType::Aspeech | CallType::Transcription | CallType::Atranscription
    ) {
        names.without_prefix
    } else {
        names.model
    };
    Some((cache, key, names.provider))
}

// PriceLookup's record-only method normally promotes a helper entry. Batch and other full-model calls must not.
pub(super) struct FullPrices<'lookup>(pub(super) &'lookup CatalogLookup);

impl PriceLookup for FullPrices<'_> {
    fn effective_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        self.0
            .effective_priced_model(model, custom_llm_provider)
            .map(|priced| priced.record)
    }

    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        self.0.raw_cost_map_entry(key)
    }

    fn effective_priced_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        self.0.effective_priced_model(model, custom_llm_provider)
    }
}
