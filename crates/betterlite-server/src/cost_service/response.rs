use std::future::{Future, IntoFuture};
use std::mem::replace;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::SystemTime;

use betterlite_core::cost::call_price::model_names::{
    PrefetchTarget, ends_before_breakdown, has_reported_video_cost, names_for,
    response_usage_present, select_prefetch_target,
};
use betterlite_core::cost::completion::args::CompletionArgs;
use betterlite_core::cost::completion::error::CompletionCostError;
use betterlite_core::cost::completion::reading;
use betterlite_core::cost::completion::resolver::{MetadataCacheKind, prefetch_target};
use betterlite_core::cost::prepare::CompletionBillingInput;
use betterlite_core::cost::response::response_cost_calculator;
use betterlite_core::routes::CallType;
use betterlite_logging::cost_breakdown::CostBreakdownTarget;
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_provider::pricing::grounding::GroundingFormulas;
use betterlite_provider::pricing::image::error::ImagePolicyError;
use rust_decimal::Decimal;

use super::{
    Call, CostService, PrefetchKey, effective_call_type, prefetch_key, provider_stated_cost,
};

pub(super) type ChargeResult = Result<Decimal, CompletionCostError<ImagePolicyError>>;
pub(super) type PrefetchFuture<'charge> = Pin<Box<dyn Future<Output = ()> + Send + 'charge>>;
pub(super) type PricingFuture<'charge> =
    Pin<Box<dyn Future<Output = ChargeResult> + Send + 'charge>>;

pub(super) enum ChargeStage<'charge> {
    Prefetch {
        prefetch: PrefetchFuture<'charge>,
        pricing: PricingFuture<'charge>,
    },
    Pricing {
        future: PricingFuture<'charge>,
    },
    Done,
}

// The deferred charge: awaiting it runs the prefetch first, while B068's synchronous FutureExt::now_or_never polls &mut CompletionCharge and drops the prefetch.
pub struct CompletionCharge<'charge> {
    pub(super) stage: ChargeStage<'charge>,
}

pub struct DeferredCharge<'charge> {
    stage: ChargeStage<'charge>,
}

impl<'charge> IntoFuture for CompletionCharge<'charge> {
    type Output = ChargeResult;
    type IntoFuture = DeferredCharge<'charge>;

    fn into_future(self) -> Self::IntoFuture {
        DeferredCharge { stage: self.stage }
    }
}

impl Future for DeferredCharge<'_> {
    type Output = ChargeResult;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let ChargeStage::Prefetch { prefetch, .. } = &mut this.stage
            && prefetch.as_mut().poll(cx).is_pending()
        {
            return Poll::Pending;
        }
        enter_pricing(&mut this.stage);
        poll_pricing(&mut this.stage, cx)
    }
}

impl Future for &mut CompletionCharge<'_> {
    type Output = ChargeResult;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        enter_pricing(&mut this.stage);
        poll_pricing(&mut this.stage, cx)
    }
}

fn enter_pricing(stage: &mut ChargeStage<'_>) {
    if !matches!(stage, ChargeStage::Prefetch { .. }) {
        return;
    }
    let previous = replace(stage, ChargeStage::Done);
    if let ChargeStage::Prefetch { pricing, .. } = previous {
        *stage = ChargeStage::Pricing { future: pricing };
    }
}

fn poll_pricing(stage: &mut ChargeStage<'_>, cx: &mut Context<'_>) -> Poll<ChargeResult> {
    let polled = match stage {
        ChargeStage::Pricing { future } => future.as_mut().poll(cx),
        ChargeStage::Prefetch { .. } | ChargeStage::Done => return Poll::Pending,
    };
    if polled.is_ready() {
        *stage = ChargeStage::Done;
    }
    polled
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

pub(super) async fn prefetch_model_info<Formulas, Client>(
    service: &CostService<Formulas, Client>,
    billing: &CompletionBillingInput<'_>,
) where
    Formulas: GroundingFormulas + Copy + Send + Sync + 'static,
    Client: ModelInfoClient + 'static,
{
    let call_type = effective_call_type(billing);
    let Some(key) = prefetch_key(call_type) else {
        return;
    };
    if billing.model.is_none() {
        return;
    }
    let Some(target) = prefetch_target(&service.lookup, billing) else {
        return;
    };
    let Some(target) = select_prefetch_target(&service.lookup, &service.models, target, call_type)
    else {
        return;
    };
    let Some(hf) = &service.hf else {
        return;
    };
    let resolution = service.lookup.resolution();
    let Ok(names) = names_for(
        &target.model,
        target.provider.as_deref(),
        target.region.as_deref(),
        &service.lookup,
        &resolution,
    ) else {
        return;
    };
    let model = key.model_key(&names);
    service
        .lookup
        .prefetch_with(
            MetadataCacheKind::Helper,
            hf,
            model,
            &names.provider,
            &resolution,
        )
        .await;
}

pub(super) async fn prefetch_for_charge<Formulas, Client>(
    service: &CostService<Formulas, Client>,
    args: &CompletionArgs<'_>,
    breakdown: bool,
) where
    Formulas: GroundingFormulas + Copy + Send + Sync + 'static,
    Client: ModelInfoClient + 'static,
{
    let call_type = effective_call_type(&args.billing);
    let Some(key) = prefetch_key(call_type) else {
        return;
    };
    if args.billing.model.is_none() || args.charge.custom_cost_per_token.is_some() {
        return;
    }
    if has_reported_video_cost(&service.lookup, args, call_type) {
        return;
    }
    let helper = args.charge.custom_cost_per_second.is_none();
    let full = breakdown && response_usage_present(args) && !ends_before_breakdown(args, call_type);
    if !helper && !full {
        return;
    }
    let Some(target) = prefetch_target(&service.lookup, &args.billing) else {
        return;
    };
    let Some(target) = select_prefetch_target(&service.lookup, &service.models, target, call_type)
    else {
        return;
    };
    prefetch_selected(service, &target, key, helper, full).await;
}

async fn prefetch_selected<Formulas, Client>(
    service: &CostService<Formulas, Client>,
    target: &PrefetchTarget,
    key: PrefetchKey,
    helper: bool,
    full: bool,
) where
    Formulas: GroundingFormulas + Copy + Send + Sync + 'static,
    Client: ModelInfoClient + 'static,
{
    let Some(hf) = &service.hf else {
        return;
    };
    let resolution = service.lookup.resolution();
    if helper
        && let Ok(names) = names_for(
            &target.model,
            target.provider.as_deref(),
            target.region.as_deref(),
            &service.lookup,
            &resolution,
        )
    {
        let model = key.model_key(&names);
        service
            .lookup
            .prefetch_with(
                MetadataCacheKind::Helper,
                hf,
                model,
                &names.provider,
                &resolution,
            )
            .await;
    }
    if full && let Some(provider) = target.provider.as_deref() {
        service
            .lookup
            .prefetch_with(
                MetadataCacheKind::Full,
                hf,
                &target.model,
                provider,
                &resolution,
            )
            .await;
    }
}
