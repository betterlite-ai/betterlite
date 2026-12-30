#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::sync::atomic::AtomicUsize;

use betterlite_bedrock::mantle_inputs::records::MantleGlobals;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::api::media_relay_logging::deepgram::DeepgramListenRequest;
use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_core::cost::call_price::policy::{
    ProviderPricePolicy, TokenPriceRequest, VertexRoute,
};
use betterlite_core::cost::prepare::TypedResponse;
use betterlite_core::cost::recording::success::success_response;
use betterlite_core::cost::recording::{RecordInput, RecordResponse};
use betterlite_core::cost::usage::{BillingUsage, ResponseKind};
use betterlite_core::openai_pricing::{
    CompletionCost as OpenAiCompletionCost, CompletionCostRequest as OpenAiCostRequest,
    CostedResponse,
};
use betterlite_core::routes::CallType;
use betterlite_core::shadow_evidence::cost::PriceMap;
use betterlite_logging::fields::usage::Usage;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_logging::passthrough_logging_state::dispatch::PassThroughLoggingKwargs;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::decisions::Json;
use betterlite_models::token_cost::GenericCostResult;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::response_events::{ReplyBody, ResponsesReply};
use betterlite_openai::videos::reply::VideoObject;
use betterlite_vertex::vertex_relay_metadata::types::{
    CompletionCost as VertexCompletionCost, CompletionCostRequest as VertexCostRequest,
    CompletionResponse, CustomLlmProvider,
};
use indexmap::IndexMap;
use rust_decimal::Decimal;

use super::{CountingBilling, RecordingDispatch};
use crate::cost_estimate_route::testing::service_from;
use crate::pass_through_logging::gemini_passthrough_logging::cost::{
    CostRequest, CostResponse, PassthroughCompletionCost,
};
use crate::pass_through_logging::provider_dispatch::deepgram::DeepgramListenLogger as _;
use crate::pass_through_logging::response_costing::{ResponseCostRequest, ResponseCostService};
use crate::pass_through_logging::vertex_batch_logging::testing::logging_state;
use crate::passthrough_runtime::cost::B068Costs;
use crate::passthrough_runtime::cost::recorder::ServiceRecorder;
use crate::stream_usage_cost::{StreamCostCalculator, StreamCostRecorder as _};

// B068's cost port over the bundled catalog, the same service the runtime prices a pass-through reply with.
fn costs() -> B068Costs {
    let asset = (BundledCatalog::default().asset)().expect("the bundled catalog asset loads");
    B068Costs {
        service: Arc::new(service_from(&asset).expect("the cost service builds")),
        counter: Arc::new(CountingBilling(AtomicUsize::new(0))),
    }
}

fn responses_reply(response: ReplyBody) -> ResponsesReply {
    ResponsesReply {
        response,
        headers: IndexMap::new(),
        additional_headers: IndexMap::new(),
    }
}

fn video_request(video: &VideoObject) -> CostRequest<'_> {
    CostRequest {
        response: CostResponse::Video(video),
        model: "sora-2",
        custom_llm_provider: "openai",
        vertex_location: None,
        call_type: CallType::CreateVideo,
    }
}

// The native service with one policy in place of the provider formulas: the vertex formula is a later provider task, so the port test records the operation that reaches the seam.
fn costs_with(records: Arc<VertexRecords>) -> B068Costs {
    let asset = (BundledCatalog::default().asset)().expect("the bundled catalog asset loads");
    let mut service = service_from(&asset).expect("the cost service builds");
    service.policies.price = Box::new(RecordedPolicy(records));
    B068Costs {
        service: Arc::new(service),
        counter: Arc::new(CountingBilling(AtomicUsize::new(0))),
    }
}

// Every vertex operation the port dispatches, kept for the test to read.
#[derive(Default)]
struct VertexRecords {
    routes: Mutex<Vec<RecordedRoute>>,
    tokens: Mutex<Vec<RecordedTokens>>,
}

#[derive(Clone)]
struct RecordedRoute {
    model: String,
    call_type: CallType,
}

#[derive(Clone)]
struct RecordedTokens {
    provider: String,
    model: String,
    vertex_location: Option<String>,
    prompt_tokens: i64,
    completion_tokens: i64,
}

// The installed policy: it records the vertex operation and answers a fixed per-token charge.
struct RecordedPolicy(Arc<VertexRecords>);

impl ProviderPricePolicy for RecordedPolicy {
    fn vertex_route(
        &self,
        model: &str,
        call_type: CallType,
        _catalog: &ModelCatalog,
    ) -> Result<VertexRoute, PolicyError> {
        self.0
            .routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedRoute {
                model: model.to_owned(),
                call_type,
            });
        Ok(VertexRoute::Token)
    }

    fn token_cost(
        &self,
        request: &TokenPriceRequest<'_>,
    ) -> Result<GenericCostResult, PolicyError> {
        self.0
            .tokens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedTokens {
                provider: request.provider.to_owned(),
                model: request.model.to_owned(),
                vertex_location: request.vertex_location.map(str::to_owned),
                prompt_tokens: request.usage.prompt_tokens,
                completion_tokens: request.usage.completion_tokens,
            });
        Ok(GenericCostResult {
            prompt_cost: Decimal::new(6, 0),
            completion_cost: Decimal::new(2, 0),
        })
    }
}

// The OpenAI chat shape the payload builder prices: usage, model and provider come from the reply.
fn chat_cost(costs: &B068Costs) -> Decimal {
    let body: Json = serde_json::from_str(
        r#"{"id":"chat-1","model":"gpt-4o","usage":{"prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500}}"#,
    )
    .expect("the chat fixture decodes");
    let request = ResponseCostRequest {
        response: &body,
        model: "gpt-4o",
        custom_llm_provider: Some("openai"),
        custom_pricing: Some(false),
        router_model_id: None,
    };
    ResponseCostService::completion_cost(costs, &request).expect("a chat reply prices")
}

#[test]
fn a_chat_reply_with_tokens_is_priced_through_the_response_cost_service() {
    let cost = chat_cost(&costs());
    assert!(cost > Decimal::ZERO, "charged: {cost}");
}

// B3637's Gemini completion shape: the reply's usage read off its logged body.
#[test]
fn a_gemini_completion_reply_with_tokens_is_priced() {
    let body: Json = serde_json::from_str(
        r#"{"model":"gpt-4o","usage":{"prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500}}"#,
    )
    .expect("the completion fixture decodes");
    let request = CostRequest {
        response: CostResponse::Completion(&body),
        model: "gpt-4o",
        custom_llm_provider: "openai",
        vertex_location: None,
        call_type: CallType::Completion,
    };
    let cost = PassthroughCompletionCost::completion_cost(&costs(), &request)
        .expect("a completion prices");
    assert!(cost > Decimal::ZERO, "charged: {cost}");
}

fn predict_response() -> CompletionResponse {
    CompletionResponse {
        id: None,
        model: None,
        usage: Some(CostUsage {
            prompt_tokens: 1000,
            completion_tokens: 500,
            total_tokens: 1500,
            prompt_details: None,
            completion_details: None,
            cache_read_tokens: None,
            numeric_extras: BTreeMap::new(),
        }),
    }
}

// The port asked the vertex policy for the reply's model and call type, and the token request carried its provider, model, location and usage.
fn assert_vertex_records(records: &VertexRecords) {
    let route = records
        .routes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .last()
        .cloned()
        .expect("the port asks the vertex policy");
    assert_eq!(route.model, "gemini-3-flash-preview");
    assert_eq!(route.call_type, CallType::Completion);
    let token = records
        .tokens
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .last()
        .cloned()
        .expect("the port asks the vertex token policy");
    assert_eq!(token.provider, "vertex_ai");
    assert_eq!(token.model, "gemini-3-flash-preview");
    assert_eq!(token.vertex_location.as_deref(), Some("us-central1"));
    assert_eq!((token.prompt_tokens, token.completion_tokens), (1000, 500));
}

// B3639's port over the same service: the reply's model, provider, call type, location and usage reach the calculator and its charge comes back.
#[test]
fn a_vertex_predict_reply_with_tokens_is_priced() {
    let records = Arc::new(VertexRecords::default());
    let response = predict_response();
    let request = VertexCostRequest {
        response: &response,
        model: "gemini-3-flash-preview",
        custom_llm_provider: CustomLlmProvider::VertexAi,
        vertex_location: Some("us-central1"),
    };
    let cost = VertexCompletionCost::completion_cost(&costs_with(Arc::clone(&records)), &request)
        .expect("a predict reply prices");
    assert!(
        cost > Decimal::ZERO,
        "the calculator's charge comes back: {cost}"
    );
    assert_vertex_records(&records);
}

#[rstest::rstest]
#[case::typed(true)]
#[case::lax(false)]
fn a_responses_reply_with_tokens_is_priced(#[case] typed: bool) {
    let costs = costs();
    let text = r#"{"id":"resp-1","created_at":0,"output":[],"usage":{"input_tokens":1000,"output_tokens":500,"total_tokens":1500}}"#;
    let reply = if typed {
        let body: ResponsesApiResponse =
            serde_json::from_str(text).expect("the typed responses fixture decodes");
        responses_reply(ReplyBody::Typed(Box::new(body)))
    } else {
        let body: IndexMap<String, Json> =
            serde_json::from_str(text).expect("the lax responses fixture decodes");
        responses_reply(ReplyBody::Lax(body))
    };
    let request = OpenAiCostRequest {
        response: CostedResponse::Responses(&reply),
        model: "gpt-4o",
        custom_llm_provider: "openai",
        call_type: CallType::Responses,
    };
    let cost = OpenAiCompletionCost::completion_cost(&costs, &request)
        .expect("a Responses reply with usage prices");
    assert!(
        cost > Decimal::ZERO,
        "the reply's input and output tokens are charged, not an empty default: {cost}"
    );
}

#[test]
fn a_video_reply_with_a_duration_is_priced() {
    let costs = costs();
    let video: VideoObject = serde_json::from_str(
        r#"{"id":"video-1","object":"video","status":"completed","model":"sora-2","seconds":"4","usage":{"duration_seconds":4}}"#,
    )
    .expect("the video fixture decodes");
    let cost = PassthroughCompletionCost::completion_cost(&costs, &video_request(&video))
        .expect("a video reply with a duration prices");
    assert_eq!(
        cost,
        Decimal::new(4, 1),
        "four seconds at sora-2's 0.1 per second: {cost}"
    );
    let fallback: VideoObject = serde_json::from_str(
        r#"{"id":"video-2","object":"video","status":"completed","model":"sora-2","seconds":"4","usage":{"video_resolution":"720p"}}"#,
    )
    .expect("the fallback video fixture decodes");
    let fallback_cost =
        PassthroughCompletionCost::completion_cost(&costs, &video_request(&fallback))
            .expect("a video reply whose usage lacks a duration prices from its seconds");
    assert_eq!(
        fallback_cost,
        Decimal::new(4, 1),
        "duration_usage(video) supplies the four seconds: {fallback_cost}"
    );
}

fn stored(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the stored row is JSON")
}

// Two seconds of nova-3 streaming at the bundled 0.00008 per second, priced by the Deepgram listen leaf.
async fn listen_reply(costs: &B068Costs) -> Json {
    let logging_obj = StreamLoggingObject {
        slot: Mutex::new(None),
        dispatch: Arc::new(RecordingDispatch::default()),
    };
    let frames: Vec<Json> =
        serde_json::from_str(r#"[{"type": "Metadata", "duration": 2, "channels": 1}]"#)
            .expect("the listen frames decode");
    let kwargs = PassThroughLoggingKwargs {
        entries: IndexMap::new(),
    };
    let cost_snapshot = costs.service.lookup.model_cost.load();
    let resolution = costs.service.lookup.resolution(&cost_snapshot);
    let request = DeepgramListenRequest {
        upstream_url: "https://api.deepgram.com/v1/listen?model=nova-3",
        messages: &frames,
        kwargs: &kwargs,
        catalog: resolution.catalog,
    };
    let outcome = costs
        .listen_outcome(&logging_obj, &request)
        .await
        .expect("the listen leaf runs");
    outcome.result.expect("a transcription result").into_json()
}

fn listen_cost(cost: &str) -> Json {
    serde_json::from_str(&format!(
        r#"{{"text": "", "_hidden_params": {{"audio_transcription_duration": 2, "response_cost": {cost}}}}}"#
    ))
    .expect("the expected reply decodes")
}

#[test]
fn db_override_cost_discount_config_completion() {
    let costs = costs();
    let configured = chat_cost(&costs);
    costs
        .service
        .overrides
        .set("cost_discount_config", stored(r#"{"openai": 0.5}"#));
    assert_eq!(
        chat_cost(&costs),
        configured.checked_mul(Decimal::new(5, 1)).unwrap(),
        "the next completion charge takes the stored discount"
    );
}

#[test]
fn db_override_cost_margin_config_completion() {
    let costs = costs();
    let configured = chat_cost(&costs);
    costs
        .service
        .overrides
        .set("cost_margin_config", stored(r#"{"openai": 0.1}"#));
    assert_eq!(
        chat_cost(&costs),
        configured.checked_mul(Decimal::new(11, 1)).unwrap(),
        "the next completion charge adds the stored margin"
    );
}

#[tokio::test]
async fn db_override_cost_discount_config_media() {
    let costs = costs();
    assert_eq!(listen_reply(&costs).await, listen_cost("0.00016"));
    costs
        .service
        .overrides
        .set("cost_discount_config", stored(r#"{"deepgram": 0.25}"#));
    assert_eq!(
        listen_reply(&costs).await,
        listen_cost("0.00012"),
        "the next listen session takes the stored discount"
    );
}

#[tokio::test]
async fn db_override_cost_margin_config_media() {
    let costs = costs();
    costs
        .service
        .overrides
        .set("cost_margin_config", stored(r#"{"global": 0.1}"#));
    assert_eq!(
        listen_reply(&costs).await,
        listen_cost("0.000176"),
        "the next listen session adds the stored global margin"
    );
    costs
        .service
        .overrides
        .set("cost_margin_config", stored("{}"));
    assert_eq!(
        listen_reply(&costs).await,
        listen_cost("0.00016"),
        "a stored empty map replaces the margin, it is not merged"
    );
}

// LiteLLM's _price_map_cost over the bundled map: gpt-4o's 2.5e-06 and 1e-05 per token, an unmapped model unpriced.
#[rstest::rstest]
#[case::mapped("gpt-4o", Some(Decimal::new(125, 4)))]
#[case::unmapped("no-such-priced-model-b10408", None)]
fn the_price_map_prices_a_shadow_reply_from_the_bundled_map(
    #[case] model: &str,
    #[case] expected: Option<Decimal>,
) {
    let text = format!(
        r#"{{"id":"chat-1","model":"{model}","usage":{{"prompt_tokens":1000,"completion_tokens":1000,"total_tokens":2000}},"_hidden_params":{{"custom_llm_provider":"openai"}}}}"#
    );
    let body: Json = serde_json::from_str(&text).expect("the chat fixture decodes");
    assert_eq!(PriceMap::completion_cost(&costs(), &body), expected);
}

// B8930's stream frame usage: 1000 tokens each way at gpt-4o's 2.5e-06 and 1e-05 per token, an unmapped model unpriced.
fn frame_usage() -> Usage {
    Usage {
        prompt_tokens: 1000,
        completion_tokens: 1000,
        total_tokens: 2000,
        prompt_tokens_details: None,
        completion_tokens_details: None,
        server_tool_use: None,
        cost: None,
        extras: IndexMap::new(),
    }
}

#[rstest::rstest]
#[case::mapped("gpt-4o", Some(Decimal::new(125, 4)))]
#[case::unmapped("no-such-priced-model-b8640", None)]
fn the_stream_fallback_prices_a_frame_by_its_model_name(
    #[case] model: &str,
    #[case] expected: Option<Decimal>,
) {
    let usage = frame_usage();
    assert_eq!(
        StreamCostCalculator::completion_cost(&costs(), &usage, model, None),
        expected
    );
}

// B1717's recorder over the same service, with no Vertex, Mantle or PTU settings.
fn service_recorder() -> ServiceRecorder {
    let B068Costs { service, counter } = costs();
    ServiceRecorder {
        service,
        counter,
        vertex: VertexSettings::default(),
        mantle: MantleGlobals::default(),
        ptu_cost_attribution: false,
    }
}

// B1717's recorder over the same service prices a frame's chat record under the logged model.
#[test]
fn the_service_recorder_prices_a_chat_record_under_the_logged_model() {
    let recorder = service_recorder();
    let mut log = logging_state().expect("the logging state builds");
    log.model = "gpt-4o".to_owned();
    let usage = frame_usage();
    let input = RecordInput {
        response: RecordResponse::Typed {
            response: TypedResponse {
                kind: ResponseKind::Chat,
                model: None,
                usage: BillingUsage::Chat(&usage),
                service_tier: None,
                hidden_params: None,
            },
            background: false,
        },
        cache_hit: None,
        litellm_model_name: None,
        router_model_id: None,
    };
    let cost = recorder
        .response_cost(&mut log, input)
        .expect("a chat record with tokens prices");
    assert!(cost > Decimal::ZERO, "charged: {cost}");
}

const TYPED_IMAGE_MODEL: &str = "azure/standard/1024-x-1024/dall-e-3";
const TYPED_IMAGE_ANSWER: &str = r#"{"created":1700000000,"data":[{"url":"https://example.invalid/1.png"}],"size":"1024x1024","quality":"standard","_hidden_params":{}}"#;

// The success bodies' _response_cost_calculator(result=...) over the server's recorder, for an aimage_generation log.
fn typed_image_cost(result: &SuccessResult) -> Option<Decimal> {
    let mut log = logging_state()?;
    log.model = TYPED_IMAGE_MODEL.to_owned();
    log.call_type = "aimage_generation".to_owned();
    log.model_call_details.insert(
        "custom_llm_provider".to_owned(),
        Json::Text("azure".to_owned()),
    );
    let input = RecordInput {
        response: success_response(&log.call_type, result),
        cache_hit: None,
        litellm_model_name: None,
        router_model_id: None,
    };
    service_recorder().response_cost(&mut log, input)
}

// B10578: a Typed image answer is priced by the log's call type through the image branch; as Other it reads as a mapping.
#[test]
fn typed_image_answer_is_priced_by_the_image_branch_and_other_is_not() {
    let answer: Json = serde_json::from_str(TYPED_IMAGE_ANSWER).expect("the answer is JSON");
    let typed = typed_image_cost(&SuccessResult::Typed(answer.clone()));
    let other = typed_image_cost(&SuccessResult::Other(answer));
    let charged = typed.expect("the typed image answer is priced");
    assert!(charged > Decimal::ZERO, "charged: {charged}");
    assert_ne!(other, typed);
}
