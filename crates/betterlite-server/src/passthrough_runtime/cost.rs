mod charge_source;
pub mod recorder;
pub mod slot_costs;

use self::charge_source::{ChargeSource, StreamUsage, VideoUsageFields};
use crate::cost_service::{Call, CostService};
use crate::pass_through_logging::gemini_passthrough_logging::cost::{
    CostRequest, PassthroughCompletionCost, PassthroughCostError,
};
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::stream_usage_cost::StreamCostCalculator;
use betterlite_core::cost::completion::args::{
    ChargeInputs, CompletionArgs, ResponseParts, ToolInputs,
};
use betterlite_core::cost::completion::error::CompletionCostError;
use betterlite_core::cost::image_dispatch::policy::ImageResponseView;
use betterlite_core::cost::prepare::{
    BillingTokenCounter, CompletionBillingInput, ResponseView, TypedResponse,
};
use betterlite_core::cost::recording::PortFailure;
use betterlite_core::cost::special::replicate::ReplicateStamps;
use betterlite_core::cost::special::request::{
    ImageParts, LoggingView, TranscriptionDuration, VideoUsage,
};
use betterlite_core::cost::usage::BillingUsage;
use betterlite_core::openai_pricing::cost_error::CostError;
use betterlite_core::openai_pricing::{
    CompletionCost as OpenAiCompletionCost, CompletionCostRequest as OpenAiCostRequest,
};
use betterlite_core::shadow_evidence::chat_text::field;
use betterlite_core::shadow_evidence::cost::PriceMap;
use betterlite_logging::cost_breakdown::{CostBreakdownInput, CostBreakdownTarget};
use betterlite_logging::fields::usage::Usage;
use betterlite_models::decisions::Json;
use betterlite_models::token_cost::error::TokenCostError;
use betterlite_models::tool_fees::billing::BuiltInToolParams;
use betterlite_models::tool_signals::response::{OtherView, ToolBillingResponse};
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_provider::pricing::image::error::ImagePolicyError;
use betterlite_vertex::vertex_relay_metadata::types::{
    CompletionCost as VertexCompletionCost, CompletionCostRequest as VertexCostRequest,
};
use futures_util::FutureExt as _;
use rust_decimal::Decimal;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::SystemTime;
use thiserror::Error;

// The four cost traits the provider services read, all answered by the proxy's one cost service.
pub struct B068Costs {
    pub service: Arc<CostService<ProviderFormulas>>,
    pub counter: Arc<dyn BillingTokenCounter>,
}
#[derive(Debug, Error)]
enum CostPortError {
    // The cost pipeline answers within one poll, so a pending future means its inputs were incomplete.
    #[error("the response cost did not settle synchronously")]
    Pending,
    #[error("the response cost could not be computed: {0}")]
    Cost(#[from] CompletionCostError<ImagePolicyError>),
    // the server's slot keeps its build error, and a price request can only name it
    #[error("the server's cost service is unavailable: {reason}")]
    Slot { reason: String },
}

// B068's completion_cost over one cost service and token counter, for every port that prices a reply.
fn price(
    service: &CostService<ProviderFormulas>,
    counter: &dyn BillingTokenCounter,
    source: &dyn ChargeSource,
) -> Result<Decimal, CostPortError> {
    let usage = source.usage();
    let billed = source
        .responses_usage()
        .unwrap_or(BillingUsage::Chat(&usage));
    let video = source.video_usage();
    let view = ResponseView::Typed(TypedResponse {
        kind: source.kind(),
        model: Some(source.model()),
        usage: billed,
        service_tier: None,
        hidden_params: None,
    });
    let billing = billing_input(source, &view);
    let args = CompletionArgs {
        billing,
        charge: charge_inputs(source, video.as_ref()),
    };
    let call = Call {
        args: &args,
        counter,
    };
    let mut clock = SystemTime::now;
    let settled = service
        .completion_cost(&call, &mut clock, None::<&mut NoBreakdown>)
        .now_or_never()
        .ok_or(CostPortError::Pending)?;
    settled.map_err(CostPortError::Cost)
}

// The typed billing input every pass-through provider's cost reads, with the reply's own view attached.
fn billing_input<'input>(
    source: &'input dyn ChargeSource,
    view: &'input ResponseView<'input>,
) -> CompletionBillingInput<'input> {
    CompletionBillingInput {
        model: Some(source.model()),
        prompt: "",
        messages: &[],
        completion: "",
        call_type: Some(source.call_type()),
        custom_llm_provider: source.provider(),
        region_name: None,
        router_model_id: None,
        custom_pricing: None,
        base_model: None,
        optional_params: None,
        service_tier: source.service_tier(),
        response: Some(view),
    }
}

impl ResponseCostService for B068Costs {
    fn completion_cost(&self, request: &ResponseCostRequest<'_>) -> Result<Decimal, PortFailure> {
        price(&self.service, self.counter.as_ref(), request).map_err(PortFailure::from)
    }
}
impl PassthroughCompletionCost for B068Costs {
    fn completion_cost(&self, request: &CostRequest<'_>) -> Result<Decimal, PassthroughCostError> {
        let model = request.model().to_owned();
        price(&self.service, self.counter.as_ref(), request)
            .map_err(|_error| PassthroughCostError::Unavailable { model })
    }
}
impl OpenAiCompletionCost for B068Costs {
    fn completion_cost(&self, request: &OpenAiCostRequest<'_>) -> Result<Decimal, CostError> {
        price(&self.service, self.counter.as_ref(), request)
            .map_err(|_error| CostError::UnknownModel(TokenCostError::UnknownModel))
    }
}
impl VertexCompletionCost for B068Costs {
    fn completion_cost(&self, request: &VertexCostRequest<'_>) -> Option<Decimal> {
        price(&self.service, self.counter.as_ref(), request).ok()
    }
}
// _completion_cost_or_none: a frame the call's own recorder could not price, priced by its model name, a failure unpriced
impl StreamCostCalculator for B068Costs {
    fn completion_cost(
        &self,
        usage: &Usage,
        model_name: &str,
        service_tier: Option<&str>,
    ) -> Option<Decimal> {
        let source = StreamUsage {
            usage,
            model: model_name,
            service_tier,
        };
        price(&self.service, self.counter.as_ref(), &source).ok()
    }
}
// LiteLLM's _price_map_cost for a shadow leg: the reply's model and stamped provider on the pass-through pricing path, a failure unpriced.
impl PriceMap for B068Costs {
    fn completion_cost(&self, response: &Json) -> Option<Decimal> {
        let Some(Json::Text(model)) = field(response, "model") else {
            return None;
        };
        let hidden = field(response, "_hidden_params");
        let provider = match hidden.and_then(|params| field(params, "custom_llm_provider")) {
            Some(Json::Text(name)) => Some(name.as_str()),
            None | Some(_) => None,
        };
        let request = ResponseCostRequest {
            response,
            model,
            custom_llm_provider: provider,
            custom_pricing: None,
            router_model_id: None,
        };
        ResponseCostService::completion_cost(self, &request).ok()
    }
}

// A completion charge that reads no tools, images or videos beyond the reply's own video usage.
fn charge_inputs<'input>(
    source: &'input dyn ChargeSource,
    video: Option<&'input VideoUsageFields>,
) -> ChargeInputs<'input> {
    ChargeInputs {
        passthrough_image: false,
        total_time: None,
        data_residency: None,
        vertex_location: source.vertex_location(),
        custom_cost_per_token: source.custom_cost_per_token(),
        custom_cost_per_second: None,
        logging: LoggingView {
            model: None,
            params: None,
            timing: None,
        },
        response: response_parts(video.map(VideoUsageFields::usage)),
        ocr_billing: None,
        vector_response: None,
        search_hidden_params: None,
        server_tool_projection: None,
        tools: tool_inputs(),
    }
}

fn response_parts(video_usage: Option<VideoUsage<'_>>) -> ResponseParts<'_> {
    ResponseParts {
        cost_response: None,
        image: ImageParts {
            response: ImageResponseView::Other,
            quality: None,
            image_count: None,
            size: None,
        },
        video_usage,
        transcription: TranscriptionDuration::default(),
        rerank: None,
        protocol: None,
        replicate: ReplicateStamps::default(),
        model_response: None,
    }
}

fn tool_inputs() -> ToolInputs {
    ToolInputs {
        response: ToolBillingResponse::Other(OtherView { usage: None }),
        params: BuiltInToolParams::default(),
        google_maps_requests: None,
    }
}

// No pass-through leaf records a breakdown; only the total is read.
struct NoBreakdown;
impl CostBreakdownTarget for NoBreakdown {
    type Failure = Infallible;
    fn set_cost_breakdown(&mut self, _input: &CostBreakdownInput) -> Result<(), Infallible> {
        Ok(())
    }
}
