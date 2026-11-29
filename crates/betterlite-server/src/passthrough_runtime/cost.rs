mod charge_source;

use self::charge_source::{Charge, ChargeSource, charge_of};
use crate::cost_service::{Call, CostService};
use crate::pass_through_logging::gemini_passthrough_logging::cost::{
    CostRequest, PassthroughCompletionCost, PassthroughCostError,
};
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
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
use betterlite_core::cost::special::request::{ImageParts, LoggingView, TranscriptionDuration};
use betterlite_core::cost::usage::BillingUsage;
use betterlite_core::openai_pricing::cost_error::CostError;
use betterlite_core::openai_pricing::{
    CompletionCost as OpenAiCompletionCost, CompletionCostRequest as OpenAiCostRequest,
};
use betterlite_logging::cost_breakdown::{CostBreakdownInput, CostBreakdownTarget};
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
}
impl B068Costs {
    fn price(&self, charge: Charge<'_>) -> Result<Decimal, CostPortError> {
        let view = ResponseView::Typed(TypedResponse {
            kind: charge.kind,
            model: Some(charge.model),
            usage: BillingUsage::Chat(&charge.usage),
            service_tier: None,
            hidden_params: None,
        });
        let billing = CompletionBillingInput {
            model: Some(charge.model),
            prompt: "",
            messages: &[],
            completion: "",
            call_type: Some(charge.call_type),
            custom_llm_provider: charge.provider,
            region_name: None,
            router_model_id: None,
            custom_pricing: None,
            base_model: None,
            optional_params: None,
            service_tier: None,
            response: Some(&view),
        };
        let args = CompletionArgs {
            billing,
            charge: charge_inputs(charge.vertex_location),
        };
        let call = Call {
            args: &args,
            counter: self.counter.as_ref(),
        };
        let mut clock = SystemTime::now;
        let settled = self
            .service
            .completion_cost(&call, &mut clock, None::<&mut NoBreakdown>)
            .now_or_never();
        match settled {
            None => Err(CostPortError::Pending),
            Some(Ok(cost)) => Ok(cost),
            Some(Err(error)) => Err(CostPortError::Cost(error)),
        }
    }
}
impl ResponseCostService for B068Costs {
    fn completion_cost(&self, request: &ResponseCostRequest<'_>) -> Result<Decimal, PortFailure> {
        self.price(charge_of(request)).map_err(PortFailure::from)
    }
}
impl PassthroughCompletionCost for B068Costs {
    fn completion_cost(&self, request: &CostRequest<'_>) -> Result<Decimal, PassthroughCostError> {
        let model = request.model().to_owned();
        self.price(charge_of(request))
            .map_err(|_error| PassthroughCostError::Unavailable { model })
    }
}
impl OpenAiCompletionCost for B068Costs {
    fn completion_cost(&self, request: &OpenAiCostRequest<'_>) -> Result<Decimal, CostError> {
        self.price(charge_of(request))
            .map_err(|_error| CostError::UnknownModel(TokenCostError::UnknownModel))
    }
}
impl VertexCompletionCost for B068Costs {
    fn completion_cost(&self, request: &VertexCostRequest<'_>) -> Option<Decimal> {
        self.price(charge_of(request)).ok()
    }
}

// A completion charge that reads no tools, images or videos; the usage view carries the tokens.
fn charge_inputs<'charge>(vertex_location: Option<&'charge str>) -> ChargeInputs<'charge> {
    ChargeInputs {
        passthrough_image: false,
        total_time: None,
        data_residency: None,
        vertex_location,
        custom_cost_per_token: None,
        custom_cost_per_second: None,
        logging: LoggingView {
            model: None,
            params: None,
            timing: None,
        },
        response: response_parts(),
        ocr_billing: None,
        vector_response: None,
        search_hidden_params: None,
        server_tool_projection: None,
        tools: tool_inputs(),
    }
}

fn response_parts() -> ResponseParts<'static> {
    ResponseParts {
        cost_response: None,
        image: ImageParts {
            response: ImageResponseView::Other,
            quality: None,
            image_count: None,
            size: None,
        },
        video_usage: None,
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
