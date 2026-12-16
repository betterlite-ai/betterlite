use std::collections::BTreeMap;
use std::time::SystemTime;

use betterlite_config::cost_adjustments::{AdjustmentEntry, Settings as AdjustmentSettings};
use betterlite_core::cost::call_price::model_names::ModelNames;
use betterlite_core::cost::call_price::policy::ProviderPricePolicy;
use betterlite_core::cost::completion::args::{
    CompletionArgs, CostCalculator, SpecialBorrows, SyncImage, ToolBorrows,
};
use betterlite_core::cost::completion::completion_cost as completion_stage;
use betterlite_core::cost::completion::lookup::{CatalogLookup, LookupError};
use betterlite_core::cost::completion::reading;
use betterlite_core::cost::image_dispatch::error::ImageDispatchError;
use betterlite_core::cost::image_dispatch::options::SizePattern;
use betterlite_core::cost::image_dispatch::policy::ImageResponseView;
use betterlite_core::cost::prepare::{BillingTokenCounter, CompletionBillingInput, ResponseView};
use betterlite_core::cost::special::policy::SpecialPricePolicy;
use betterlite_core::cost::usage::{ResponseKind, infer_call_type};
use betterlite_core::routes::CallType;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::cost_breakdown::CostBreakdownTarget;
use betterlite_models::decisions::Json;
use betterlite_models::full_model_metadata::cache::ModelInfoCache;
use betterlite_models::lemonade_model_metadata::ModelInfoClient;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::provider_model_sets::ProviderModelSets;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::tool_fees::prices::ToolPrices;
use betterlite_provider::pricing::ProviderPricing;
use betterlite_provider::pricing::grounding::{
    GroundingFormulas, GroundingPricing, ProviderFormulas,
};
use betterlite_provider::pricing::image::ProviderImagePricing;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

pub mod response;
mod tests;

// DEFAULT_REPLICATE_GPU_PRICE_PER_SECOND: every Replicate call is priced as an A100 80GB second.
const REPLICATE_PRICE_PER_SECOND: Decimal = Decimal::from_parts(14, 0, 0, false, 4);
const COST_HEADER: &str = "llm_provider-x-litellm-response-cost";

#[derive(Debug, thiserror::Error)]
pub enum CostServiceError {
    #[error("the price lookup could not be built: {0}")]
    Lookup(#[from] LookupError),
    #[error("the image size pattern could not be built: {0}")]
    Pattern(#[from] ImageDispatchError),
}

// The price formulas one deployment installs: a later provider replaces its own entry and every other operation keeps its typed unavailable answer.
pub struct Policies<Formulas> {
    pub price: Box<dyn ProviderPricePolicy + Send + Sync>,
    pub special: Box<dyn SpecialPricePolicy + Send + Sync>,
    pub formulas: Formulas,
}

impl Policies<ProviderFormulas> {
    #[must_use]
    pub fn native() -> Self {
        Self {
            price: Box::new(ProviderPricing),
            special: Box::new(ProviderPricing),
            formulas: ProviderFormulas,
        }
    }
}

// The one cost resource the request owners share: the catalog bound to its effective lookup, the installed policies and the configured adjustments.
pub struct CostService<Formulas, Client = ProxiedClient> {
    // The transport belongs to the async charge paths only. Other server users borrow the synchronous catalog.
    hf: Option<HfConfigClient<Client>>,
    pub(crate) lookup: CatalogLookup,
    pub(crate) policies: Policies<Formulas>,
    pub(crate) pattern: SizePattern,
    pub(crate) models: ProviderModelSets,
    pub(crate) database: TimeZoneDatabase,
    pub(crate) discount: BTreeMap<String, AdjustmentEntry>,
    pub(crate) margin: BTreeMap<String, AdjustmentEntry>,
}

// One charge to price: the call's inputs and the token counter of its model.
pub struct Call<'call, 'args> {
    pub args: &'call CompletionArgs<'args>,
    pub counter: &'call dyn BillingTokenCounter,
}

// What one call borrows besides the service: the image and grounding formulas that read the call's moment and model.
struct Bound<'bound, Formulas> {
    image: SyncImage<'bound, ProviderImagePricing<'bound>>,
    tools: GroundingPricing<'bound, Formulas>,
    resolution: ResolutionContext<'bound>,
}

impl<Formulas, Client> CostService<Formulas, Client>
where
    Formulas: GroundingFormulas + Copy + Send + Sync + 'static,
    Client: ModelInfoClient + 'static,
{
    pub fn new(
        lookup: CatalogLookup,
        adjustments: &AdjustmentSettings,
        policies: Policies<Formulas>,
        database: TimeZoneDatabase,
    ) -> Result<Self, CostServiceError> {
        let mut models = ProviderModelSets::default();
        models.add_known_models(lookup.resolution().catalog);
        Ok(Self {
            hf: None,
            lookup,
            policies,
            pattern: SizePattern::new()?,
            models,
            database,
            discount: adjustments.cost_discount_config.clone(),
            margin: adjustments.cost_margin_config.clone(),
        })
    }

    #[must_use]
    pub(crate) fn with_model_info(
        mut self,
        hf: HfConfigClient<Client>,
        cache: ModelInfoCache,
    ) -> Self {
        self.lookup = self.lookup.with_cache(cache);
        self.hf = Some(hf);
        self
    }

    fn calculator<'call>(
        &'call self,
        bound: &'call Bound<'call, Formulas>,
        counter: &'call dyn BillingTokenCounter,
    ) -> CostCalculator<
        'call,
        CatalogLookup,
        SyncImage<'call, ProviderImagePricing<'call>>,
        CatalogLookup,
    > {
        CostCalculator {
            special: SpecialBorrows {
                lookup: &self.lookup,
                resolver: &self.lookup,
                image_policy: &bound.image,
                special_policy: &*self.policies.special,
                size_pattern: &self.pattern,
                database: &self.database,
                replicate_models: &self.models,
                replicate_price: REPLICATE_PRICE_PER_SECOND,
                discount: &self.discount,
                margin: &self.margin,
            },
            catalog: &self.lookup,
            inference: &self.lookup,
            counter,
            price_policy: &*self.policies.price,
            resolution: &bound.resolution,
            tools: ToolBorrows {
                source: &self.lookup,
                policy: &bound.tools,
                prices: &ToolPrices::PINNED,
            },
        }
    }

    fn bound_at<'call>(
        &'call self,
        model_key: Option<&'call str>,
        moment: DateTime<Utc>,
    ) -> Bound<'call, Formulas> {
        Bound {
            image: SyncImage {
                build: |lookup, database, at| ProviderImagePricing {
                    lookup,
                    database,
                    moment: at,
                },
                lookup: &self.lookup,
                database: &self.database,
                moment,
            },
            tools: GroundingPricing {
                formulas: self.policies.formulas,
                model_key,
            },
            resolution: self.lookup.resolution(),
        }
    }

    // completion_cost with every collaborator this resource owns.
    #[must_use]
    pub fn completion_cost<'charge, Target, Clock>(
        &'charge self,
        call: &'charge Call<'charge, 'charge>,
        clock: &'charge mut Clock,
        target: Option<&'charge mut Target>,
    ) -> response::CompletionCharge<'charge>
    where
        Target: CostBreakdownTarget + Send,
        Clock: FnMut() -> SystemTime + Send,
    {
        let moment = reading(clock);
        let breakdown = target.is_some();
        let pricing: response::PricingFuture<'charge> = Box::pin(async move {
            let bound = self.bound_at(call.args.billing.model, moment?);
            let calculator = self.calculator(&bound, call.counter);
            completion_stage(&calculator, call.args, clock, target).await
        });
        let prefetch: response::PrefetchFuture<'charge> =
            Box::pin(response::prefetch_for_charge(self, call.args, breakdown));
        response::CompletionCharge {
            stage: response::ChargeStage::Prefetch { prefetch, pricing },
        }
    }
}

fn provider_stated_cost(response: Option<&ResponseView<'_>>) -> bool {
    let Some(ResponseView::Typed(typed)) = response else {
        return false;
    };
    let Some(Json::Object(headers)) = typed
        .hidden_params
        .and_then(|hidden| hidden.get("additional_headers"))
    else {
        return false;
    };
    !matches!(headers.get(COST_HEADER), None | Some(Json::Null))
}

pub(super) fn effective_call_type(billing: &CompletionBillingInput<'_>) -> CallType {
    let kind = match billing.response {
        Some(ResponseView::Typed(typed)) => typed.kind,
        Some(ResponseView::Realtime { .. } | ResponseView::Dictionary(_) | ResponseView::Other)
        | None => ResponseKind::Other,
    };
    infer_call_type(billing.call_type, kind).unwrap_or(CallType::Completion)
}

#[derive(Clone, Copy)]
enum PrefetchKey {
    Model,
    WithoutPrefix,
}

impl PrefetchKey {
    const fn model_key(self, names: &ModelNames) -> &str {
        match self {
            Self::Model => names.model.as_str(),
            Self::WithoutPrefix => names.without_prefix.as_str(),
        }
    }
}

const fn prefetch_key(call_type: CallType) -> Option<PrefetchKey> {
    if matches!(
        call_type,
        CallType::SendMessage
            | CallType::AsendMessage
            | CallType::CallMcpTool
            | CallType::VectorStoreSearch
            | CallType::AvectorStoreSearch
    ) {
        None
    } else if matches!(
        call_type,
        CallType::Speech | CallType::Aspeech | CallType::Transcription | CallType::Atranscription
    ) {
        Some(PrefetchKey::WithoutPrefix)
    } else {
        Some(PrefetchKey::Model)
    }
}

// An actual Hugging Face image response is priced from deployment prices and the raw cost map, never metadata.
pub(super) fn is_hf_image_response(
    args: &CompletionArgs<'_>,
    call_type: CallType,
    provider: Option<&str>,
) -> bool {
    let image_call = args.charge.passthrough_image
        || matches!(
            call_type,
            CallType::ImageGeneration
                | CallType::AimageGeneration
                | CallType::ImageEdit
                | CallType::AimageEdit
        );
    image_call
        && provider == Some("huggingface")
        && matches!(
            args.charge.response.image.response,
            ImageResponseView::Image(_)
        )
}
