use crate::cost_service::Call;
use crate::state::ServerState;
use async_trait::async_trait;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::response_synthetic_events::billing::{UsageSource, usage_as_model};
use betterlite_core::api::response_synthetic_events::stamping::{
    CostTarget, ResponsesCostCalculator,
};
use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_core::api::responses_stream_events::ResponsesStreamBaseState;
use betterlite_core::api::responses_stream_events::deltas;
use betterlite_core::api::responses_stream_events::terminal::{Terminal, bill_terminal};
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
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::error::CountError;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::SystemTime;

use super::estimate::StreamTokenization;
use super::{RequestLog, stream_state};
use crate::api::responses_routes::attempt::Shape;
use crate::spend::estimates::counter::TokenizerCounter;
use betterlite_models::decisions::HiddenParams;
use std::mem::take;

// The terminal stamp LiteLLM runs over a Responses stream: estimated usage and usage.cost from the cost service.
pub(super) struct StreamCost {
    server: Arc<ServerState>,
    model: String,
    pub(super) provider: String,
    tokenization: Option<StreamTokenization>,
}

impl StreamCost {
    // Only the live iterator estimates: LiteLLM's synthetic events arrive already carrying usage.
    pub(super) fn new(
        server: &Arc<ServerState>,
        setup: &StreamSetup,
        counter: Option<Arc<Counter>>,
        tool_calls: Arc<DualLocalCache>,
    ) -> Self {
        let tokenization =
            setup
                .request_data
                .as_ref()
                .zip(counter)
                .map(|(_data, token_counter)| StreamTokenization {
                    counter: TokenizerCounter {
                        counter: token_counter,
                    },
                    cache: tool_calls,
                });
        Self {
            server: Arc::clone(server),
            model: setup.model.clone(),
            provider: setup.custom_llm_provider.clone(),
            tokenization,
        }
    }

    // A fallback after the first client event has its own request, output deltas and cache key.
    pub(super) async fn adopt(
        &mut self,
        log: &mut RequestLog,
        state: &mut ResponsesStreamBaseState,
    ) -> (bool, HiddenParams) {
        let mut selected = log.attempts.state.lock().await;
        if let Some(kept) = selected.kept.take() {
            log.bridged = kept.bridged;
            log.cache = kept.cache.write;
            if let Shape::Stream(setup) = kept.shape {
                *state = stream_state(&setup, self.server.shared.http.tracker.clone());
                self.model.clone_from(&setup.model);
                self.provider.clone_from(&setup.custom_llm_provider);
            }
        }
        (selected.whole, take(&mut selected.hidden))
    }

    // A failed stamp leaves the terminal event as the provider sent it, like the source's except block; a completed or incomplete terminal comes back billed for the success log.
    pub(super) async fn stamp(
        &self,
        body: &mut IndexMap<String, Json>,
        state: &mut ResponsesStreamBaseState,
    ) -> Option<ResponsesAPIStreamingResponse> {
        let mut event = transcode::<_, ResponsesAPIStreamingResponse>(&*body).ok()?;
        deltas::accumulate(&event, state);
        let kind = Terminal::of(&event)?;
        let carried = carried_usage(body);
        bill_terminal(
            &mut event,
            kind,
            state,
            self.tokenization.as_ref(),
            Some(self),
        )
        .await;
        if let Ok(stamped) = transcode::<_, IndexMap<String, Json>>(&event) {
            write_back(body, &stamped, carried);
        }
        matches!(kind, Terminal::Billed).then_some(event)
    }

    async fn price(&self, target: &CostTarget<'_>) -> Option<Decimal> {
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
        service
            .completion_cost(&call, &mut clock, None::<&mut NoBreakdown>)
            .await
            .ok()
    }
}

#[async_trait]
impl ResponsesCostCalculator for StreamCost {
    type Error = Infallible;

    async fn response_cost(&self, target: &CostTarget<'_>) -> Result<Option<Decimal>, Infallible> {
        Ok(self.price(target).await)
    }
}

// The proxy's cost service prices from the model name and the reply's own usage, as _response_cost_calculator does.
const fn billing_input<'input>(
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

// LiteLLM estimates only when the terminal response has no usage; a present usage keeps the provider's fields.
fn carried_usage(body: &IndexMap<String, Json>) -> bool {
    let Some(Json::Object(response)) = body.get("response") else {
        return false;
    };
    matches!(response.get("usage"), Some(Json::Object(_)))
}

// An estimated usage takes the whole object without null fields; a provider usage takes only cost.
fn write_back(body: &mut IndexMap<String, Json>, stamped: &IndexMap<String, Json>, carried: bool) {
    let Some(Json::Object(stamped_response)) = stamped.get("response") else {
        return;
    };
    let Some(Json::Object(stamped_usage)) = stamped_response.get("usage") else {
        return;
    };
    let Some(Json::Object(response)) = body.get_mut("response") else {
        return;
    };
    if carried {
        let Some(Json::Object(usage)) = response.get_mut("usage") else {
            return;
        };
        if let Some(cost) = stamped_usage
            .get("cost")
            .filter(|cost| !matches!(cost, Json::Null))
        {
            usage.insert(String::from("cost"), cost.clone());
        }
        return;
    }
    let usage: IndexMap<String, Json> = stamped_usage
        .iter()
        .filter(|(_key, value)| !matches!(value, Json::Null))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    response.insert(String::from("usage"), Json::Object(usage));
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
