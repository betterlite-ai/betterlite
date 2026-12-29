use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_config::cost_adjustments::{AdjustmentEntry, Settings as AdjustmentSettings};
use betterlite_config::sections::full_model_metadata::TogetherLimits;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::cost::call_price::model_names::ends_before_breakdown;
use betterlite_core::cost::call_price::policy::ProviderPricePolicy;
use betterlite_core::cost::completion::args::{
    CompletionArgs, CostCalculator, SpecialBorrows, SyncImage, ToolBorrows,
};
use betterlite_core::cost::completion::completion_cost as completion_stage;
use betterlite_core::cost::completion::lookup::{CatalogLookup, LoadedLookup, LookupError};
use betterlite_core::cost::completion::reading;
use betterlite_core::cost::completion::resolver::uses_full_cache;
use betterlite_core::cost::completion::tool_source::RecordedSource;
use betterlite_core::cost::image_dispatch::error::ImageDispatchError;
use betterlite_core::cost::image_dispatch::options::SizePattern;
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
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::tool_fees::prices::ToolPrices;
use betterlite_provider::pricing::ProviderPricing;
use betterlite_provider::pricing::grounding::{
    GroundingFormulas, GroundingPricing, ProviderFormulas,
};
use betterlite_provider::pricing::image::ProviderImagePricing;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use betterlite_tokenizer::count::error::CountError;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use self::adjustments::Adjustments;
use self::view::{ChargeView, FullPrices};

pub(crate) mod adjustments;
pub mod calculation;
pub(crate) mod deployment;
pub mod response;
pub(crate) mod stream_billing;
pub(crate) mod success_cost;
mod tests;
pub(crate) mod view;
mod xai;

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
    tiers: TogetherLimits,
    pub(crate) vertex: VertexSettings,
    pub(crate) lookup: CatalogLookup,
    pub(crate) policies: Policies<Formulas>,
    pub(crate) pattern: SizePattern,
    models: CatalogDerived<ProviderModelSets>,
    pub(crate) database: TimeZoneDatabase,
    pub(crate) discount: BTreeMap<String, AdjustmentEntry>,
    pub(crate) margin: BTreeMap<String, AdjustmentEntry>,
    // the running proxy's stored litellm_settings rows replace the two maps for each charge
    pub(crate) overrides: Arc<RuntimeOverrides>,
}

// One charge to price: the call's inputs and the token counter of its model.
pub struct Call<'call, 'args> {
    pub args: &'call CompletionArgs<'args>,
    pub counter: &'call dyn BillingTokenCounter,
}

// completion_cost is never asked to count anything: the priced tokens are the ones the usage already declares.
pub struct NeverCounts;

#[async_trait]
impl BillingTokenCounter for NeverCounts {
    async fn count_messages(&self, _model: &str, _messages: &[Json]) -> Result<usize, CountError> {
        Ok(0)
    }

    async fn count_text(&self, _model: &str, _text: &str) -> Result<usize, CountError> {
        Ok(0)
    }
}

// What one call borrows besides the service: the image and grounding formulas that read the call's moment and model, and the adjustments in force for it.
pub(crate) struct Bound<'bound, Formulas> {
    pub(crate) image: SyncImage<'bound, ProviderImagePricing<'bound>>,
    pub(crate) tools: GroundingPricing<'bound, Formulas>,
    pub(crate) resolution: ResolutionContext<'bound>,
    pub(crate) view: &'bound ChargeView<'bound>,
    full: FullPrices<'bound>,
    tool_source: RecordedSource<'bound, LoadedLookup<'bound>>,
    pub(crate) adjustments: Adjustments,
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
        overrides: Arc<RuntimeOverrides>,
    ) -> Result<Self, CostServiceError> {
        Ok(Self {
            hf: None,
            tiers: TogetherLimits::default(),
            vertex: VertexSettings::default(),
            lookup,
            policies,
            pattern: SizePattern::new()?,
            models: CatalogDerived::default(),
            database,
            discount: adjustments.cost_discount_config.clone(),
            margin: adjustments.cost_margin_config.clone(),
            overrides,
        })
    }

    #[must_use]
    pub(crate) fn with_model_info(
        mut self,
        hf: HfConfigClient<Client>,
        cache: ModelInfoCache,
        tiers: TogetherLimits,
    ) -> Self {
        self.tiers = tiers;
        self.lookup = self.lookup.with_cache(cache);
        self.hf = Some(hf);
        self
    }
    fn calculator<'call>(
        &'call self,
        bound: &'call Bound<'call, Formulas>,
        call: &'call Call<'_, '_>,
    ) -> CostCalculator<
        'call,
        LoadedLookup<'call>,
        SyncImage<'call, ProviderImagePricing<'call>>,
        LoadedLookup<'call>,
    > {
        let lookup = &bound.view.lookup;
        let kind = effective_call_type(&call.args.billing);
        CostCalculator {
            special: SpecialBorrows {
                lookup: if uses_full_cache(kind) || ends_before_breakdown(call.args, kind) {
                    &bound.full
                } else {
                    lookup
                },
                resolver: lookup,
                image_policy: &bound.image,
                special_policy: &*self.policies.special,
                size_pattern: &self.pattern,
                database: &self.database,
                replicate_models: &bound.view.models,
                replicate_price: REPLICATE_PRICE_PER_SECOND,
                discount: &bound.adjustments.discount,
                margin: &bound.adjustments.margin,
            },
            catalog: lookup,
            inference: lookup,
            counter: call.counter,
            price_policy: &*self.policies.price,
            resolution: &bound.resolution,
            tools: ToolBorrows {
                source: &bound.tool_source,
                policy: &bound.tools,
                prices: &ToolPrices::PINNED,
            },
        }
    }

    pub(crate) fn bound_at<'call>(
        &'call self,
        model_key: Option<&'call str>,
        moment: DateTime<Utc>,
        view: &'call ChargeView<'call>,
    ) -> Bound<'call, Formulas> {
        Bound {
            view,
            image: SyncImage {
                build: |lookup, database, at| ProviderImagePricing {
                    lookup,
                    database,
                    moment: at,
                },
                lookup: &view.lookup,
                database: &self.database,
                moment,
            },
            tools: GroundingPricing {
                formulas: self.policies.formulas,
                model_key,
            },
            resolution: self.lookup.resolution(&view.lookup.snapshot),
            full: FullPrices(&view.lookup, None),
            tool_source: RecordedSource {
                source: &view.lookup,
                reads: Arc::clone(&view.reads),
            },
            adjustments: self.adjustments(),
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
        let view = Arc::new(ChargeView::load(self));
        let prefetch = response::prefetch_for_charge(
            self,
            call,
            target.is_some(),
            moment.as_ref().copied().unwrap_or_default(),
            Arc::clone(&view),
        );
        let pricing = Box::pin(async move {
            let bound = self.bound_at(call.args.billing.model, moment?, &view);
            let calculator = self.calculator(&bound, call);
            completion_stage(&calculator, call.args, clock, target).await
        });
        response::CompletionCharge {
            prefetch: Box::pin(prefetch),
            pricing,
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
