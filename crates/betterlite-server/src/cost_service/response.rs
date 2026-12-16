use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::SystemTime;

use betterlite_core::cost::call_price::model_names::{
    PrefetchTarget, ends_before_breakdown, is_image_response, is_video_call, names_for,
    response_usage_present, select_prefetch_target, video_fetches_metadata,
};
use betterlite_core::cost::completion::args::CompletionArgs;
use betterlite_core::cost::completion::error::CompletionCostError;
use betterlite_core::cost::completion::lookup::CatalogLookup;
use betterlite_core::cost::completion::reading;
use betterlite_core::cost::completion::resolver::{
    MetadataCacheKind as Cache, PrefetchPlan, prefetch_target, together_tiers, uses_full_cache,
};
use betterlite_core::cost::completion::tool_source::tool_billing_reads_model_info;
use betterlite_core::cost::response::response_cost_calculator;
use betterlite_core::routes::CallType;
use betterlite_logging::cost_breakdown::CostBreakdownTarget;
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_provider::pricing::grounding::GroundingFormulas;
use betterlite_provider::pricing::image::error::ImagePolicyError;
use futures_util::future::BoxFuture;
use rust_decimal::Decimal;

use super::{Call, CostService, effective_call_type, prefetch_key, provider_stated_cost};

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
    let calculator = service.calculator(&bound, call.counter);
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
    let Some(plan) = charge_plan(service, args, breakdown) else {
        return;
    };
    let lookup = &service.lookup;
    if let Some((model, provider)) = plan.helper {
        lookup
            .prefetch_with(Cache::Helper, hf, &model, &provider)
            .await;
    }
    for (model, provider) in plan.full {
        lookup
            .prefetch_with(Cache::Full, hf, &model, &provider)
            .await;
    }
}

fn charge_plan<Formulas, Client>(
    service: &CostService<Formulas, Client>,
    args: &CompletionArgs<'_>,
    breakdown: bool,
) -> Option<PrefetchPlan> {
    let call_type = effective_call_type(&args.billing);
    prefetch_key(call_type)?;
    args.billing.model?;
    let lookup = &service.lookup;
    let candidate = prefetch_target(lookup, &args.billing)?;
    if candidate.provider.as_deref() == Some("huggingface") && is_image_response(args, call_type) {
        return None;
    }
    // Video resolves its repository before Together and Replicate token pricing can change it.
    let target = if is_video_call(call_type) {
        if !video_fetches_metadata(lookup, args) {
            return None;
        }
        candidate
    } else {
        let tiers = together_tiers(lookup.resolution().environment);
        select_prefetch_target(lookup, &service.models, candidate, call_type, &tiers)?
    };
    if is_video_call(call_type) || matches!(call_type, CallType::Search | CallType::Asearch) {
        let mut plan = PrefetchPlan::default();
        plan.add_full(&target.model, target.provider.as_deref()?);
        return Some(plan);
    }
    Some(plan_regular(lookup, args, call_type, &target, breakdown))
}

fn plan_regular(
    lookup: &CatalogLookup,
    args: &CompletionArgs<'_>,
    call_type: CallType,
    target: &PrefetchTarget,
    breakdown: bool,
) -> PrefetchPlan {
    let resolution = lookup.resolution();
    let custom =
        args.charge.custom_cost_per_token.is_some() || args.charge.custom_cost_per_second.is_some();
    let mut plan = PrefetchPlan::default();
    if !custom
        && let Ok(names) = names_for(
            &target.model,
            target.provider.as_deref(),
            target.region.as_deref(),
            lookup,
            &resolution,
        )
        && let Some(key) = prefetch_key(call_type)
    {
        if uses_full_cache(call_type) {
            plan.add_full(key.model_key(&names), &names.provider);
        } else {
            plan.helper = Some((key.model_key(&names).to_owned(), names.provider));
        }
    }
    add_full_records(&mut plan, args, call_type, target, breakdown);
    plan
}

fn add_full_records(
    plan: &mut PrefetchPlan,
    args: &CompletionArgs<'_>,
    call_type: CallType,
    target: &PrefetchTarget,
    breakdown: bool,
) {
    let Some(provider) = target.provider.as_deref() else {
        return;
    };
    if breakdown
        && args.charge.custom_cost_per_token.is_none()
        && response_usage_present(args)
        && !ends_before_breakdown(args, call_type)
    {
        plan.add_full(&target.model, provider);
    }
    let tools = &args.charge.tools;
    if tool_billing_reads_model_info(tools, provider) {
        plan.add_full(&target.model, provider);
    }
}
