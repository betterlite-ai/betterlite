use crate::cost_service::Call;
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::response_synthetic_events::billing::{
    UsageEstimate, UsageSource, usage_as_model,
};
use betterlite_core::api::response_synthetic_events::stamping::{
    CostTarget, ResponsesCostCalculator,
};
use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_core::api::responses_stream_events::terminal::{Terminal, bill};
use betterlite_core::cost::completion::args::{
    ChargeInputs, CompletionArgs, ResponseParts, ToolInputs,
};
use betterlite_core::cost::image_dispatch::policy::ImageResponseView;
use betterlite_core::cost::prepare::{
    BillingTokenCounter, CompletionBillingInput, ResponseView, TypedResponse,
};
use betterlite_core::cost::special::replicate::ReplicateStamps;
use betterlite_core::cost::special::request::{ImageParts, LoggingView, TranscriptionDuration};
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::routes::CallType;
use betterlite_logging::cost_breakdown::{CostBreakdownInput, CostBreakdownTarget};
use betterlite_models::decisions::Json;
use betterlite_models::tool_fees::billing::BuiltInToolParams;
use betterlite_models::tool_signals::response::{OtherView, ToolBillingResponse};
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::api::responses_objects::ResponseApiUsage;
use betterlite_tokenizer::count::error::CountError;
use futures_util::FutureExt as _;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use serde_json::Number;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::SystemTime;

// The terminal stamp LiteLLM runs over a Responses stream: usage.cost from the proxy's cost service.
pub(super) struct StreamCost {
    server: Arc<ServerState>,
    model: String,
    provider: String,
}

impl StreamCost {
    pub(super) fn new(server: &Arc<ServerState>, setup: &StreamSetup) -> Self {
        Self {
            server: Arc::clone(server),
            model: setup.model.clone(),
            provider: setup.custom_llm_provider.clone(),
        }
    }

    // A failed stamp leaves the terminal event as the provider sent it, like the source's except block.
    pub(super) fn stamp(&self, body: &mut IndexMap<String, Json>) {
        let Ok(mut event) = transcode::<_, ResponsesAPIStreamingResponse>(&*body) else {
            return;
        };
        if Terminal::of(&event).is_none() {
            return;
        }
        bill(&mut event, None::<&NoEstimate>, Some(self));
        let Ok(stamped) = transcode::<_, IndexMap<String, Json>>(&event) else {
            return;
        };
        let Some(cost) = stamped_cost(&stamped) else {
            return;
        };
        let Some(Json::Object(response)) = body.get_mut("response") else {
            return;
        };
        let Some(Json::Object(usage)) = response.get_mut("usage") else {
            return;
        };
        usage.insert(String::from("cost"), Json::Number(cost));
    }

    fn price(&self, target: &CostTarget<'_>) -> Option<Decimal> {
        let usage = match target {
            CostTarget::Model(response) => response.usage.clone()?,
            CostTarget::Object(object) => {
                usage_as_model(Some(UsageSource::Value(object.get("usage")?)))?
            }
        };
        let view = ResponseView::Typed(TypedResponse {
            kind: ResponseKind::Responses,
            model: Some(self.model.as_str()),
            usage: BillingUsage::Response(&usage),
            service_tier: None,
            hidden_params: None,
        });
        let args = CompletionArgs {
            billing: billing_input(self, &view),
            charge: charge_inputs(),
        };
        let service = self.server.cost_service.service.as_ref().ok()?;
        let call = Call {
            args: &args,
            counter: &ZeroCounts,
        };
        let mut clock = SystemTime::now;
        let settled = service
            .completion_cost(&call, &mut clock, None::<&mut NoBreakdown>)
            .now_or_never()?;
        settled.ok()
    }
}

impl ResponsesCostCalculator for StreamCost {
    type Error = Infallible;

    fn response_cost(&self, target: &CostTarget<'_>) -> Result<Option<Decimal>, Infallible> {
        Ok(self.price(target))
    }
}

// The proxy's cost service prices from the model name and the reply's own usage, as _response_cost_calculator does.
fn billing_input<'input>(
    cost: &'input StreamCost,
    view: &'input ResponseView<'input>,
) -> CompletionBillingInput<'input> {
    CompletionBillingInput {
        model: Some(cost.model.as_str()),
        prompt: "",
        messages: &[],
        completion: "",
        call_type: Some(CallType::Aresponses),
        custom_llm_provider: Some(cost.provider.as_str()),
        region_name: None,
        router_model_id: None,
        custom_pricing: None,
        base_model: None,
        optional_params: None,
        service_tier: None,
        response: Some(view),
    }
}

// A streamed terminal event bills no tools, images, videos or OCR besides its own usage.
fn charge_inputs() -> ChargeInputs<'static> {
    ChargeInputs {
        passthrough_image: false,
        total_time: None,
        data_residency: None,
        vertex_location: None,
        custom_cost_per_token: None,
        custom_cost_per_second: None,
        logging: LoggingView {
            model: None,
            params: None,
            timing: None,
        },
        response: ResponseParts {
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
        },
        ocr_billing: None,
        vector_response: None,
        search_hidden_params: None,
        server_tool_projection: None,
        tools: ToolInputs {
            response: ToolBillingResponse::Other(OtherView { usage: None }),
            params: BuiltInToolParams::default(),
            google_maps_requests: None,
        },
    }
}

fn stamped_cost(stamped: &IndexMap<String, Json>) -> Option<Number> {
    let Json::Object(response) = stamped.get("response")? else {
        return None;
    };
    let Json::Object(usage) = response.get("usage")? else {
        return None;
    };
    let Json::Number(cost) = usage.get("cost")? else {
        return None;
    };
    Some(cost.clone())
}

// The create stream carries no tokenization port, so a terminal event without usage stays unpriced.
struct NoEstimate;
impl UsageEstimate for NoEstimate {
    fn estimate(&self) -> Option<ResponseApiUsage> {
        None
    }
}

// The existing usage always carries its token counts, so the pricing pipeline never asks for one.
struct ZeroCounts;
#[async_trait]
impl BillingTokenCounter for ZeroCounts {
    async fn count_messages(&self, _model: &str, _messages: &[Json]) -> Result<usize, CountError> {
        Ok(0)
    }

    async fn count_text(&self, _model: &str, _text: &str) -> Result<usize, CountError> {
        Ok(0)
    }
}

struct NoBreakdown;
impl CostBreakdownTarget for NoBreakdown {
    type Failure = Infallible;

    fn set_cost_breakdown(&mut self, _input: &CostBreakdownInput) -> Result<(), Infallible> {
        Ok(())
    }
}

mod tests;
