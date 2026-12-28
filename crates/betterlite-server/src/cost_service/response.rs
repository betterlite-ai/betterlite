use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::SystemTime;

use betterlite_core::cost::call_price::model_names::{
    PrefetchTarget, ends_before_breakdown, is_video_call, names_for, normalized_usage,
    select_prefetch_target, video_fetches_metadata,
};
use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_core::cost::call_price::policy::{ProviderPricePolicy, TokenPriceRequest};
use betterlite_core::cost::completion::args::CompletionArgs;
use betterlite_core::cost::completion::error::CompletionCostError;
use betterlite_core::cost::completion::lookup::CatalogLookup;
use betterlite_core::cost::completion::reading;
use betterlite_core::cost::completion::resolver::{
    MetadataCacheKind as Cache, prefetch_target, uses_full_cache,
};
use betterlite_core::cost::completion::tool_source::{ToolReads, tool_metadata};
use betterlite_core::cost::prepare::ResponseView;
use betterlite_core::cost::realtime::pricing::{RealtimeCostRequest, stream_cost};
use betterlite_core::cost::response::response_cost_calculator;
use betterlite_core::cost::special::policy::ModelResolver as _;
use betterlite_core::routes::CallType;
use betterlite_logging::cost_breakdown::CostBreakdownTarget;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::token_cost::GenericCostResult;
use betterlite_provider::pricing::grounding::GroundingFormulas;
use betterlite_provider::pricing::image::error::ImagePolicyError;
use betterlite_streaming::streamed_response_assembly::cost::XAI_PROVIDER;
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture;
use indexmap::IndexSet;
use rust_decimal::Decimal;

use super::{Call, CostService, effective_call_type, provider_stated_cost};
pub(super) type ChargeResult = Result<Decimal, CompletionCostError<ImagePolicyError>>;
type ToolFetch<'service> = Option<BoxFuture<'service, ()>>;
// Awaited charges wait for metadata. B068 polls a borrowed charge once and can only use cached prices.
pub struct CompletionCharge<'charge> {
    pub(super) prefetch: BoxFuture<'charge, ToolFetch<'charge>>,
    pub(super) pricing: BoxFuture<'charge, ChargeResult>,
}
impl<'charge> IntoFuture for CompletionCharge<'charge> {
    type Output = ChargeResult;
    type IntoFuture = BoxFuture<'charge, ChargeResult>;
    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let tools = self.prefetch.await;
            let charge = self.pricing.await?;
            if let Some(fetch) = tools {
                fetch.await;
            }
            Ok(charge)
        })
    }
}
impl Future for &mut CompletionCharge<'_> {
    type Output = ChargeResult;
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_mut().pricing.as_mut().poll(cx)
    }
}

struct XaiReportedCost(Decimal);
impl ProviderPricePolicy for XaiReportedCost {
    fn token_cost(&self, _: &TokenPriceRequest<'_>) -> Result<GenericCostResult, PolicyError> {
        Ok(GenericCostResult {
            prompt_cost: Decimal::ZERO,
            completion_cost: self.0,
        })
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
    let reads = Arc::new(ToolReads::default());
    let bound = service.bound_at(call.args.billing.model, reading(clock)?, Arc::clone(&reads));
    let tools = if cache_hit != Some(true) && !provider_stated_cost(call.args.billing.response) {
        prefetch_for_charge(service, call, target.is_some(), bound.image.moment, reads).await
    } else {
        None
    };
    let mut calculator = service.calculator(&bound, call);
    let quote;
    if call.args.billing.custom_llm_provider == Some(XAI_PROVIDER)
        && let Some(cost) = normalized_usage(call.args).and_then(|usage| usage.cost)
        && cost >= Decimal::ZERO
    {
        quote = XaiReportedCost(cost);
        calculator.price_policy = &quote;
    }
    let charge = response_cost_calculator(&calculator, call.args, cache_hit, clock, target).await?;
    if let Some(fetch) = tools {
        fetch.await;
    }
    Ok(charge)
}
pub(super) async fn prefetch_for_charge<'service, Formulas, Client>(
    service: &'service CostService<Formulas, Client>,
    call: &Call<'_, '_>,
    breakdown: bool,
    moment: DateTime<Utc>,
    reads: Arc<ToolReads>,
) -> ToolFetch<'service>
where
    Formulas: Sync,
    Client: ModelInfoClient,
{
    let hf = service.hf.as_ref()?;
    let kind = effective_call_type(&call.args.billing);
    let candidate = prefetch_target(&service.lookup, &call.args.billing, call.counter).await?;
    let target = charge_target(service, call, kind, candidate)?;
    let provider = target.provider.as_deref()?;
    let lookup = &service.lookup;
    let model = &target.model;
    if ends_before_breakdown(call.args, kind) {
        if kind == CallType::PrivateArealtime {
            for name in realtime_models(service, call.args, &target, provider, moment) {
                lookup.prefetch_with(Cache::Full, hf, &name, provider).await;
            }
        } else {
            lookup.prefetch_with(Cache::Full, hf, model, provider).await;
        }
        return None;
    }
    if let Some((cache, key, resolved)) = rate_key(lookup, call.args, kind, &target) {
        lookup.prefetch_with(cache, hf, &key, &resolved).await;
    }
    let usage = normalized_usage(call.args);
    if breakdown && call.args.charge.custom_cost_per_token.is_none() && usage.is_some() {
        lookup.prefetch_with(Cache::Full, hf, model, provider).await;
    }
    // A failed token charge never reaches tools. Delay the prefix retry until pricing succeeds.
    let cache = tool_metadata(call.args, provider, usage.as_ref())?;
    let provider_name = target.provider?;
    Some(Box::pin(async move {
        fetch_tool_metadata(lookup, hf, cache, &reads, (target.model, provider_name)).await;
    }))
}
async fn fetch_tool_metadata<Client>(
    lookup: &CatalogLookup,
    hf: &HfConfigClient<Client>,
    cache: Cache,
    reads: &ToolReads,
    fallback: (String, String),
) where
    Client: ModelInfoClient,
{
    let (fetch_model, fetch_provider) = match reads.winner() {
        Some((winner, Some(winner_provider))) => (winner, winner_provider),
        Some((winner, None)) => match lookup.resolve_model(&winner).ok() {
            Some(resolved) => (resolved.model, resolved.provider.slug().to_owned()),
            None => return,
        },
        None => fallback,
    };
    lookup
        .prefetch_with(cache, hf, &fetch_model, &fetch_provider)
        .await;
}
fn charge_target<Formulas, Client>(
    service: &CostService<Formulas, Client>,
    call: &Call<'_, '_>,
    kind: CallType,
    candidate: PrefetchTarget,
) -> Option<PrefetchTarget> {
    let args = call.args;
    let lookup = &service.lookup;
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
// Reuse realtime pricing so a declared zero rate stops candidate selection here too.
fn realtime_models<Formulas, Client>(
    service: &CostService<Formulas, Client>,
    args: &CompletionArgs<'_>,
    target: &PrefetchTarget,
    provider: &str,
    moment: DateTime<Utc>,
) -> IndexSet<String> {
    // The billing model alone would omit the separately priced transcription repository.
    let Some(ResponseView::Realtime { record, .. }) = args.billing.response else {
        return IndexSet::new();
    };
    let model = target.model.as_str();
    let selected = target.selected_model.as_deref().unwrap_or(model);
    let custom = args.billing.custom_pricing == Some(true);
    let request = RealtimeCostRequest {
        results: &record.results,
        combined_usage: &record.usage,
        custom_llm_provider: provider,
        litellm_model_name: model,
        data_residency: args.charge.data_residency,
        custom_pricing_model: custom.then_some(selected),
        base_pricing_model: (args.billing.base_model.is_some() && !custom).then_some(selected),
        moment,
    };
    let names = Mutex::new(IndexSet::new());
    let prices = FullPrices(&service.lookup, Some(&names));
    let _charge = stream_cost::<LoggingState>(&request, &prices, &service.database, None);
    names.into_inner().unwrap_or_else(PoisonError::into_inner)
}
// PriceLookup's record-only method normally promotes a helper entry. Batch and other full-model calls must not.
pub(super) struct FullPrices<'lookup>(
    pub(super) &'lookup CatalogLookup,
    pub(super) Option<&'lookup Mutex<IndexSet<String>>>,
);
impl PriceLookup for FullPrices<'_> {
    fn effective_model_info(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        self.read(model, custom_llm_provider).map(|row| row.record)
    }
    fn raw_cost_map_entry(&self, key: &str) -> Option<PriceRecord> {
        self.0.raw_cost_map_entry(key)
    }
    fn effective_priced_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        self.read(model, custom_llm_provider)
    }
}
impl FullPrices<'_> {
    fn read(&self, model: &str, provider: Option<&str>) -> Option<PricedModel> {
        if let Some(names) = self.1 {
            let mut repositories = names.lock().unwrap_or_else(PoisonError::into_inner);
            repositories.insert(model.to_owned());
        }
        self.0.priced(Cache::Full, model, provider)
    }
}
