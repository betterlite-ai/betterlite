use std::time::SystemTime;

use async_trait::async_trait;
use betterlite_bedrock::mantle_inputs::cost_region::MantleRegions;
use betterlite_core::cost::call_price::{CallPriceEnv, call_price};
use betterlite_core::cost::completion::args::{
    CompletionArgs, CostCalculator, SpecialBorrows, SyncImage, ToolBorrows,
};
use betterlite_core::cost::completion::lookup::LoadedLookup;
use betterlite_core::cost::completion::usage::pricing::pricing_usage;
use betterlite_core::cost::completion::{completion_cost, reading};
use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_core::cost::recording::VertexRegionNormalizer;
use betterlite_core::cost::usage::{
    BillingResponse, BillingUsage, BillingUsageError, ResponseKind, get_usage_object,
};
use betterlite_logging::cost_breakdown::CostBreakdownTarget;
use betterlite_logging::fields::usage::Usage;
use betterlite_models::cost_usage::transcription::TranscriptionUsage;
use betterlite_models::decisions::Json;
use betterlite_models::decisions::openai::DecisionUsage;
use betterlite_models::decisions::systemone::DecisionsUsage;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::tool_fees::prices::ToolPrices;
use betterlite_provider::pricing::ProviderPricing;
use betterlite_provider::pricing::grounding::{GroundingPricing, ProviderFormulas};
use betterlite_provider::pricing::image::ProviderImagePricing;
use betterlite_tokenizer::count::error::CountError;
use betterlite_vertex::endpoint_target::cost_region::CatalogRegions;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::cost::billing::{CallRequest, RerankUnits};
use crate::cost::convert::UsageRequest;
use crate::cost::error::EngineError;
use crate::cost::settings::Settings;

mod tests;

// DEFAULT_REPLICATE_GPU_PRICE_PER_SECOND: every Replicate call is priced as an A100 80GB second.
const REPLICATE_PRICE_PER_SECOND: Decimal = Decimal::from_parts(14, 0, 0, false, 4);

static PRICING: ProviderPricing = ProviderPricing;

// One cost resource: the price map, the resolver and the adjustments every call reads.
pub(crate) struct Engine {
    pub(crate) settings: Settings,
}

// The region ports borrow the engine's catalog and the session's Mantle settings for one call.
pub(crate) struct RegionPorts<'call> {
    pub(crate) view: LoadedLookup<'call>,
    pub(crate) mantle: MantleRegions<'call>,
}

impl VertexRegionNormalizer for RegionPorts<'_> {
    fn region(&self, model: &str, configured: Option<&str>) -> String {
        CatalogRegions {
            catalog: &self.view.snapshot.catalog,
        }
        .region(model, configured)
    }
}

// What one call borrows besides the engine: the image policy, the grounding formulas and the resolution.
struct Bound<'bound> {
    view: &'bound LoadedLookup<'bound>,
    image: SyncImage<'bound, ProviderImagePricing<'bound>>,
    tools: GroundingPricing<'bound, ProviderFormulas>,
    resolution: ResolutionContext<'bound>,
}

impl Engine {
    // cost_per_token: the explicit counters, or the supplied usage object, priced by B068.
    pub(crate) fn cost_per_token(
        &self,
        request: &CallRequest,
    ) -> Result<(Decimal, Decimal), EngineError> {
        let usage = match request.usage.as_ref() {
            Some(mapping) => usage_from_mapping(mapping)?,
            None => None,
        };
        let pricing = usage.as_ref().map(pricing_usage).transpose()?;
        let rerank = request
            .rerank_billed_units
            .as_ref()
            .map(RerankUnits::billed);
        let input = request.input(pricing.as_ref(), rerank.as_ref());
        let mut clock = SystemTime::now;
        let moment = reading(&mut clock)?;
        let view = self.settings.lookup.load();
        let resolution = self.settings.lookup.resolution(&view.snapshot);
        let env = CallPriceEnv {
            lookup: &view,
            policy: &PRICING,
            resolution: &resolution,
            database: &self.settings.database,
            moment,
        };
        let priced = call_price(&input, &env)?;
        Ok((priced.prompt_cost, priced.completion_cost))
    }

    // completion_cost with no tokenizer, over a request Python sent or the arguments the recorder built.
    pub(crate) async fn charge<Clock, Target>(
        &self,
        args: &CompletionArgs<'_>,
        clock: &mut Clock,
        target: Option<&mut Target>,
    ) -> Result<Decimal, EngineError>
    where
        Clock: FnMut() -> SystemTime + Send,
        Target: CostBreakdownTarget + Send,
    {
        let view = self.settings.lookup.load();
        let bound = self.bound(args.billing.model, clock, &view)?;
        let counter = NoCounting;
        let calculator = self.calculator(&bound, &counter);
        Ok(completion_cost(&calculator, args, clock, target).await?)
    }

    fn calculator<'call>(
        &'call self,
        bound: &'call Bound<'call>,
        counter: &'call dyn BillingTokenCounter,
    ) -> CostCalculator<
        'call,
        LoadedLookup<'call>,
        SyncImage<'call, ProviderImagePricing<'call>>,
        LoadedLookup<'call>,
    > {
        CostCalculator {
            special: SpecialBorrows {
                lookup: bound.view,
                resolver: bound.view,
                image_policy: &bound.image,
                special_policy: &PRICING,
                size_pattern: &self.settings.pattern,
                database: &self.settings.database,
                replicate_models: &self.settings.models,
                replicate_price: REPLICATE_PRICE_PER_SECOND,
                discount: &self.settings.discount,
                margin: &self.settings.margin,
            },
            catalog: bound.view,
            inference: bound.view,
            counter,
            price_policy: &PRICING,
            resolution: &bound.resolution,
            tools: ToolBorrows {
                source: bound.view,
                policy: &bound.tools,
                prices: &ToolPrices::PINNED,
            },
        }
    }

    fn bound<'call, Clock>(
        &'call self,
        model_key: Option<&'call str>,
        clock: &mut Clock,
        view: &'call LoadedLookup<'call>,
    ) -> Result<Bound<'call>, EngineError>
    where
        Clock: FnMut() -> SystemTime,
    {
        Ok(Bound {
            view,
            image: SyncImage {
                build: |lookup, database, moment| ProviderImagePricing {
                    lookup,
                    database,
                    moment,
                },
                lookup: view,
                database: &self.settings.database,
                moment: reading(clock)?,
            },
            tools: GroundingPricing {
                formulas: ProviderFormulas,
                model_key,
            },
            resolution: self.settings.lookup.resolution(&view.snapshot),
        })
    }
}

// get_usage_object over the usage Python read off a response, typed by the kind that carried it.
pub(crate) fn usage_object(request: &UsageRequest) -> Result<Option<Usage>, EngineError> {
    let Some(mapping) = request.usage.as_ref() else {
        return Ok(None);
    };
    let kind = request.kind.unwrap_or(ResponseKind::Other);
    let text = serde_json::to_string(mapping).map_err(BillingUsageError::Json)?;
    match kind {
        ResponseKind::Transcription => {
            let typed: TranscriptionUsage =
                serde_json::from_str(&text).map_err(BillingUsageError::Json)?;
            usage_answer(kind, BillingUsage::Transcription(&typed))
        }
        ResponseKind::DecisionsIr => {
            let typed: DecisionsUsage =
                serde_json::from_str(&text).map_err(BillingUsageError::Json)?;
            usage_answer(kind, BillingUsage::DecisionsIr(&typed))
        }
        ResponseKind::DecisionsOpenAi => {
            let typed: DecisionUsage =
                serde_json::from_str(&text).map_err(BillingUsageError::Json)?;
            usage_answer(kind, BillingUsage::DecisionsOpenAi(&typed))
        }
        ResponseKind::Chat
        | ResponseKind::ChatStream
        | ResponseKind::Embedding
        | ResponseKind::Speech
        | ResponseKind::Rerank
        | ResponseKind::Image
        | ResponseKind::TextCompletion
        | ResponseKind::SendMessage
        | ResponseKind::Responses
        | ResponseKind::Other => usage_answer(kind, BillingUsage::Mapping(mapping)),
    }
}

fn usage_from_mapping(
    mapping: &IndexMap<String, Json>,
) -> Result<Option<Usage>, BillingUsageError> {
    get_usage_object(&BillingResponse {
        kind: ResponseKind::Other,
        usage: BillingUsage::Mapping(mapping),
        service_tier: None,
        hidden_params: None,
    })
}

fn usage_answer(kind: ResponseKind, usage: BillingUsage<'_>) -> Result<Option<Usage>, EngineError> {
    get_usage_object(&BillingResponse {
        kind,
        usage,
        service_tier: None,
        hidden_params: None,
    })
    .map_err(EngineError::from)
}

// LiteLLM counts tokens only when a response has no usage; with no tokenizer, counting fails.
struct NoCounting;

#[async_trait]
impl BillingTokenCounter for NoCounting {
    async fn count_messages(&self, _model: &str, _messages: &[Json]) -> Result<usize, CountError> {
        Err(CountError::MissingInput)
    }

    async fn count_text(&self, _model: &str, text: &str) -> Result<usize, CountError> {
        if text.is_empty() {
            return Ok(0);
        }
        Err(CountError::MissingInput)
    }
}
