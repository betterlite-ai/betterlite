use std::future::{Future, IntoFuture};
use std::mem::replace;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::SystemTime;

use betterlite_core::cost::call_price::model_names::{
    PrefetchTarget, ends_before_breakdown, is_video_call, names_for, response_usage_present,
    select_prefetch_target, video_fetches_metadata,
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
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_provider::pricing::grounding::GroundingFormulas;
use betterlite_provider::pricing::image::error::ImagePolicyError;
use rust_decimal::Decimal;

use super::{
    Call, CostService, effective_call_type, is_hf_image_response, prefetch_key,
    provider_stated_cost,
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

struct Prefetcher<'call, 'args, Formulas, Client> {
    service: &'call CostService<Formulas, Client>,
    hf: &'call HfConfigClient<Client>,
    args: &'call CompletionArgs<'args>,
    call_type: CallType,
}

impl<'call, 'args, Formulas, Client> Prefetcher<'call, 'args, Formulas, Client>
where
    Formulas: GroundingFormulas + Copy + Send + Sync + 'static,
    Client: ModelInfoClient + 'static,
{
    async fn special(&self, candidate: PrefetchTarget) -> Option<PrefetchTarget> {
        if is_hf_image_response(self.args, self.call_type, candidate.provider.as_deref()) {
            return None;
        }
        if is_video_call(self.call_type) {
            self.video(&candidate).await;
            return None;
        }
        if matches!(self.call_type, CallType::Search | CallType::Asearch) {
            self.search(candidate).await;
            return None;
        }
        Some(candidate)
    }

    async fn video(&self, target: &PrefetchTarget) {
        if !video_fetches_metadata(&self.service.lookup, self.args, self.call_type) {
            return;
        }
        let Some(provider) = target.provider.as_deref() else {
            return;
        };
        self.fetch(Cache::Full, &target.model, provider).await;
    }

    async fn search(&self, candidate: PrefetchTarget) {
        let Some(target) = self.target(candidate) else {
            return;
        };
        let Some(provider) = target.provider.as_deref() else {
            return;
        };
        self.fetch(Cache::Full, &target.model, provider).await;
    }

    fn target(&self, candidate: PrefetchTarget) -> Option<PrefetchTarget> {
        let resolution = self.service.lookup.resolution();
        let tiers = together_tiers(resolution.environment);
        select_prefetch_target(
            &self.service.lookup,
            &self.service.models,
            candidate,
            self.call_type,
            &tiers,
        )
    }

    async fn fetch(&self, kind: Cache, model: &str, provider: &str) {
        self.service
            .lookup
            .prefetch_with(kind, self.hf, model, provider)
            .await;
    }

    async fn run(&self, plan: PrefetchPlan) {
        if let Some((model, provider)) = &plan.helper {
            self.fetch(Cache::Helper, model, provider).await;
        }
        for (model, provider) in &plan.full {
            self.fetch(Cache::Full, model, provider).await;
        }
    }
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
    if prefetch_key(call_type).is_none() || args.billing.model.is_none() {
        return;
    }
    let (Some(hf), Some(candidate)) = (
        service.hf.as_ref(),
        prefetch_target(&service.lookup, &args.billing),
    ) else {
        return;
    };
    let prefetcher = Prefetcher {
        service,
        hf,
        args,
        call_type,
    };
    let Some(candidate) = prefetcher.special(candidate).await else {
        return;
    };
    let Some(target) = prefetcher.target(candidate) else {
        return;
    };
    let plan = plan_regular(&service.lookup, args, call_type, &target, breakdown);
    prefetcher.run(plan).await;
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
        let model = key.model_key(&names);
        if uses_full_cache(call_type) {
            plan.add_full(model, &names.provider);
        } else {
            plan.helper = Some((model.to_owned(), names.provider.clone()));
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
