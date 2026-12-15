use std::future::Future;
use std::mem::replace;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::SystemTime;

use betterlite_core::cost::completion::args::CompletionArgs;
use betterlite_core::cost::completion::completion_cost as completion_stage;
use betterlite_core::cost::completion::error::CompletionCostError;
use betterlite_core::cost::context::{IdentityRequest, billing_model_name};
use betterlite_core::cost::prepare::{CompletionBillingInput, ResponseView};
use betterlite_core::cost::response::response_cost_calculator;
use betterlite_core::cost::special::policy::ModelResolver as _;
use betterlite_logging::cost_breakdown::CostBreakdownTarget;
use betterlite_models::decisions::Json;
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_provider::pricing::grounding::GroundingFormulas;
use betterlite_provider::pricing::image::error::ImagePolicyError;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::{Call, CostService, custom_rates_settle, response_cost_view, response_settles};

type ChargeResult = Result<Decimal, CompletionCostError<ImagePolicyError>>;
type PrefetchFuture<'charge> = Pin<Box<dyn Future<Output = ()> + Send + 'charge>>;
type PricingFuture<'charge> = Pin<Box<dyn Future<Output = ChargeResult> + Send + 'charge>>;

enum ChargeStage<'charge> {
    Prefetch {
        prefetch: PrefetchFuture<'charge>,
        pricing: PricingFuture<'charge>,
    },
    Pricing {
        future: PricingFuture<'charge>,
    },
    Done,
}

// The deferred charge: normal awaits finish the prefetch first, while B068's synchronous poll drops it and settles from cached or soft metadata.
pub struct CompletionCharge<'charge> {
    stage: ChargeStage<'charge>,
}

impl<'charge> CompletionCharge<'charge> {
    #[must_use]
    pub(super) fn new<Target, Clock, Formulas, Client>(
        service: &'charge CostService<Formulas, Client>,
        call: &'charge Call<'charge, 'charge>,
        clock: &'charge mut Clock,
        target: Option<&'charge mut Target>,
    ) -> Self
    where
        Target: CostBreakdownTarget + Send,
        Clock: FnMut() -> SystemTime + Send,
        Formulas: GroundingFormulas + Copy + Send + Sync + 'static,
        Client: ModelInfoClient + 'static,
    {
        let pricing: PricingFuture<'charge> = match service.bound(call.args.billing.model, clock) {
            Ok(bound) => {
                let bound_service = service;
                let bound_call = call;
                Box::pin(async move {
                    let calculator = bound_service.calculator(&bound, bound_call.counter);
                    completion_stage(&calculator, bound_call.args, clock, target).await
                })
            }
            Err(error) => Box::pin(async move { Err(error) }),
        };
        let prefetch: PrefetchFuture<'charge> = Box::pin(service.prefetch_for_charge(call.args));
        Self {
            stage: ChargeStage::Prefetch { prefetch, pricing },
        }
    }

    #[must_use]
    pub fn now_or_never(self) -> Option<Result<Decimal, CompletionCostError<ImagePolicyError>>> {
        match self.stage {
            ChargeStage::Prefetch { prefetch, pricing } => {
                drop(prefetch);
                FutureExt::now_or_never(pricing)
            }
            ChargeStage::Pricing { future } => FutureExt::now_or_never(future),
            ChargeStage::Done => None,
        }
    }
}

impl<'charge> Future for CompletionCharge<'charge> {
    type Output = Result<Decimal, CompletionCostError<ImagePolicyError>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if let ChargeStage::Prefetch { prefetch, .. } = &mut this.stage
            && prefetch.as_mut().poll(cx).is_pending()
        {
            return Poll::Pending;
        }
        if matches!(&this.stage, ChargeStage::Prefetch { .. }) {
            let stage = replace(&mut this.stage, ChargeStage::Done);
            let ChargeStage::Prefetch { pricing, .. } = stage else {
                return Poll::Pending;
            };
            this.stage = ChargeStage::Pricing { future: pricing };
        }
        let polled = match &mut this.stage {
            ChargeStage::Pricing { future } => future.as_mut().poll(cx),
            ChargeStage::Prefetch { .. } | ChargeStage::Done => return Poll::Pending,
        };
        if polled.is_ready() {
            this.stage = ChargeStage::Done;
        }
        polled
    }
}

struct PrefetchTarget {
    model: String,
    provider: Option<String>,
    region: Option<String>,
}

enum Rebind {
    Name(Option<String>),
    Invalid,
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
    let bound = service.bound(call.args.billing.model, clock)?;
    if !response_settles(call.args.billing.response, cache_hit) {
        service.prefetch_for_charge(call.args).await;
    }
    let calculator = service.calculator(&bound, call.counter);
    response_cost_calculator(&calculator, call.args, cache_hit, clock, target).await
}

impl<Formulas, Client> CostService<Formulas, Client>
where
    Formulas: GroundingFormulas + Copy + Send + Sync + 'static,
    Client: ModelInfoClient + 'static,
{
    pub(super) async fn prefetch_model_info(&self, billing: &CompletionBillingInput<'_>) {
        if billing.model.is_none() {
            return;
        }
        let Some(hf) = &self.hf else {
            return;
        };
        let Some(target) = self.prefetch_target(billing) else {
            return;
        };
        self.lookup
            .prefetch_with(
                hf,
                &target.model,
                target.provider.as_deref(),
                target.region.as_deref(),
            )
            .await;
    }

    async fn prefetch_for_charge(&self, args: &CompletionArgs<'_>) {
        if custom_rates_settle(&args.charge) {
            return;
        }
        self.prefetch_model_info(&args.billing).await;
    }

    fn prefetch_target(&self, billing: &CompletionBillingInput<'_>) -> Option<PrefetchTarget> {
        let response = response_cost_view(billing.response);
        let identity = IdentityRequest {
            model: billing.model,
            response: response.as_ref(),
            base_model: billing.base_model,
            custom_pricing: billing.custom_pricing,
            custom_llm_provider: billing.custom_llm_provider,
            router_model_id: billing.router_model_id,
            region_name: billing.region_name,
        };
        let model = billing_model_name(&identity, &self.lookup, &self.lookup)?;
        let mut provider = billing.custom_llm_provider.map(str::to_owned);
        let mut region = billing.region_name.map(str::to_owned);
        if !rebind_response(billing.response, &mut provider, &mut region) {
            return None;
        }
        let explicit_pricing = billing.custom_pricing == Some(true) || billing.base_model.is_some();
        let region = if explicit_pricing { None } else { region };
        if provider.is_none() {
            return Some(self.resolved_target(model, region));
        }
        Some(PrefetchTarget {
            model,
            provider,
            region,
        })
    }

    fn resolved_target(&self, model: String, region: Option<String>) -> PrefetchTarget {
        match self.lookup.resolve_model(&model) {
            Ok(resolved) => PrefetchTarget {
                model: resolved.model,
                provider: Some(resolved.provider.slug().to_owned()),
                region,
            },
            Err(failure) => {
                tracing::debug!(?failure, "Error inferring custom_llm_provider");
                PrefetchTarget {
                    model,
                    provider: None,
                    region,
                }
            }
        }
    }
}

fn rebind_response(
    response: Option<&ResponseView<'_>>,
    provider: &mut Option<String>,
    region: &mut Option<String>,
) -> bool {
    match response {
        Some(ResponseView::Typed(typed)) => match typed.hidden_params {
            Some(hidden) => rebind_typed(hidden, provider, region),
            None => true,
        },
        Some(ResponseView::Realtime { .. }) => {
            *provider = provider.take().filter(|name| !name.is_empty());
            true
        }
        Some(ResponseView::Dictionary(_) | ResponseView::Other) | None => true,
    }
}

fn rebind_typed(
    hidden: &IndexMap<String, Json>,
    provider: &mut Option<String>,
    region: &mut Option<String>,
) -> bool {
    let current = provider.take();
    let Rebind::Name(next) = hidden_name(current, hidden, "custom_llm_provider", true) else {
        return false;
    };
    *provider = next;
    let current = region.take();
    let Rebind::Name(next) = hidden_name(current, hidden, "region_name", false) else {
        return false;
    };
    *region = next;
    true
}

fn hidden_name(
    current: Option<String>,
    hidden: &IndexMap<String, Json>,
    field: &'static str,
    filter_empty: bool,
) -> Rebind {
    match hidden.get(field) {
        None => {
            let kept = if filter_empty {
                current.filter(|name| !name.is_empty())
            } else {
                current
            };
            Rebind::Name(kept)
        }
        Some(Json::Null) => Rebind::Name(None),
        Some(Json::Text(text)) => Rebind::Name(Some(text.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => Rebind::Invalid,
    }
}
