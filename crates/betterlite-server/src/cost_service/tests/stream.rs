#![cfg(test)]

use std::array;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::str;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::{HeaderMap, Method, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::genai_chat_input::{TranslationContext, translate_generate_content};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::cost::call_price::error::CallPriceError;
use betterlite_core::cost::call_price::policy::error::PolicyError;
use betterlite_core::cost::call_price::policy::{ProviderPricePolicy as _, TokenPriceRequest};
use betterlite_core::cost::completion::error::CompletionCostError;
use betterlite_core::cost::prepare::ResponseView;
use betterlite_core::routes::CallType;
use betterlite_core::schema::SchemaLimits;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::registry::Registration;
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::cost_usage::CostUsage;
use betterlite_models::decisions::Json;
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::price_fields::decimal_lexeme::DecimalLexemeError;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::tiered_pricing::{Scalar, coerce_cost_per_token};
use betterlite_models::token_cost::error::TokenCostError;
use betterlite_models::token_cost::prompt_overlap::PromptExtras;
use betterlite_models::token_rates::TokenRateError;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::completion_chat_bridge::chat_request;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_openai::text_completion_stream::chat_chunk;
use betterlite_provider::operation::{ChatOperation, OperationResult};
use betterlite_provider::prepared::{PreparedRequest, Upstream};
use betterlite_provider::provider::Adapter as _;
use betterlite_provider::provider::subscription::{
    Subscription, SubscriptionOperation, SubscriptionPrepared,
};
use betterlite_provider::regional_host_dispatch::gateway::RegionalResult;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_streaming::provider_chunk_decode::chunk::ProviderChunk;
use betterlite_streaming::provider_chunk_decode::wrapper::{
    StreamSetup, StreamWrapper, UsageDelivery,
};
use betterlite_streaming::stream_chunk_shaping::creation::system_instant;
use betterlite_streaming::stream_chunk_shaping::records::{JsonValue, StreamOptions};
use betterlite_streaming::stream_usage_assembly::wire::Usage;
use betterlite_streaming::streamed_response_assembly::records::Chunk;
use chrono::DateTime;
use futures_util::StreamExt as _;
use indexmap::IndexMap;
use jiff::tz::TimeZoneDatabase;
use rstest::rstest;
use rust_decimal::Decimal;
use serde::Deserialize;
use tempfile::TempDir;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use uuid::Uuid;

mod parity;

use super::{
    CATALOG, Stored, bill_call, billing_args, chat_usage, clock, hf_response, hf_service,
    hidden_fields, response_cost,
};
use crate::app::inference::chat_stream::assembly::priced_items;
use crate::app::inference::chat_stream::snapshot::ChunkLog;
use crate::app::inference::chat_stream::tests::{
    DONE, FIRST, LAST, USAGE, WITH_USAGE, assert_invalid_content, billed_stream, booted, config,
    final_usage, item_source, sse,
};
use crate::app::inference::success_logging::tests::recording::{SeenSuccesses, record_successes};
use crate::cost_service::deployment::{
    CostInputs, cost_request, deployment_service, registration_key,
};
use crate::cost_service::response::ChargeResult;
use crate::cost_service::xai::XaiPricing;
use crate::routes::chat::call_hooks::tests::{drain_tasks, exchanged, posted};
use crate::routes::tests::executor_and_shared;
use crate::server::application;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::sse_data_generator::types::StreamSnapshot as _;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

#[tokio::test]
async fn deployment_tool_settings() {
    let params = hidden_fields(r#"{"tools":[{"type":"web_search"},{"type":"file_search"}]}"#);
    let expected = hidden_fields(
        r#"{"web_search_options":{"type":"web_search"},"file_search":{"type":"file_search"}}"#,
    );
    let (_app, state) = booted(&config("127.0.0.1:1", RATES)).await;
    let deployment = state.executor.deployments.first().unwrap();
    let inputs = CostInputs::new(params, Json::Null, ResponseView::Other);
    let empty = JsonObject::new();
    let bill = cost_request(deployment, &empty, &inputs, &empty, CallType::Acompletion);
    assert_eq!(bill.standard_built_in_tools_params, &expected);
}

#[test]
fn prefixed_registration_key() {
    let (service, _log) = hf_service(1);
    let map = ModelCostMap::parse(CATALOG.as_bytes()).unwrap();
    let key = registration_key(&service.lookup, &map, "openai/gpt-4o");
    assert_eq!(key, "gpt-4o");
}

#[tokio::test]
async fn deployment_overlay_is_local() {
    let (_app, state) = booted(&config("127.0.0.1:1", RATES)).await;
    let shared = state.cost_service.service.as_ref().unwrap();
    let rates = hidden_fields(r#"{"input_cost_per_token":7}"#);
    let overlay = deployment_service(&state, shared, "openai/gpt-4o", &rates).unwrap();
    let entry = overlay.lookup.raw_cost_map_entry("gpt-4o").unwrap();
    let original = shared.lookup.raw_cost_map_entry("gpt-4o").unwrap();
    let rate = |row: &PriceRecord, field: &str| coerce_cost_per_token(row.get(field)).unwrap();
    let input = "input_cost_per_token";
    let output = "output_cost_per_token";
    assert_eq!(rate(&entry, input), Decimal::from(7_i32));
    assert_ne!(rate(&entry, input), rate(&original, input));
    assert!(rate(&original, output) > Decimal::ZERO);
    assert_eq!(rate(&entry, output), rate(&original, output));
}

struct XaiRates(PriceRecord);

impl PriceLookup for XaiRates {
    fn effective_model_info(&self, _: &str, _: Option<&str>) -> Option<PriceRecord> {
        Some(self.0.clone())
    }

    fn raw_cost_map_entry(&self, _: &str) -> Option<PriceRecord> {
        None
    }

    fn effective_priced_model(&self, _: &str, _: Option<&str>) -> Option<PricedModel> {
        Some(PricedModel {
            record: self.0.clone(),
            tiered_pricing: Vec::new(),
            off_peak_pricing: None,
            off_peak_cache_read_present: false,
        })
    }
}

fn xai_failure(field: &str, rate: &str, prompt_tokens: i64) -> ChargeResult {
    let rates = XaiRates(PriceRecord::from([(
        field.to_owned(),
        Scalar::Text(rate.to_owned()),
    )]));
    let policy = XaiPricing {
        lookup: &rates,
        database: &TimeZoneDatabase::none(),
        moment: DateTime::from(clock()),
        unmapped: Mutex::default(),
    };
    let usage = CostUsage {
        prompt_tokens,
        completion_tokens: 2,
        total_tokens: 0,
        prompt_details: None,
        completion_details: None,
        cache_read_tokens: None,
        numeric_extras: BTreeMap::new(),
    };
    let request = TokenPriceRequest {
        catalog: &ModelCatalog::default(),
        moment: policy.moment,
        database: policy.database,
        provider: "xai",
        model: "grok-3",
        usage: &usage,
        prompt_extras: &PromptExtras::default(),
        service_tier: None,
        vertex_location: None,
    };
    let error = CallPriceError::Policy(policy.token_cost(&request).unwrap_err());
    policy.finish(Err(CompletionCostError::Price(error)))
}

#[rstest]
#[case::counts("input_cost_per_token", Decimal::ONE, i64::MAX)]
#[case::prompt("input_cost_per_token", Decimal::MAX, 2)]
#[case::completion("output_cost_per_token", Decimal::MAX, 1)]
fn xai_overflow(#[case] field: &str, #[case] rate: Decimal, #[case] tokens: i64) {
    assert!(matches!(
        xai_failure(field, &rate.to_string(), tokens),
        Err(CompletionCostError::Price(CallPriceError::Policy(
            PolicyError::Overflow
        )))
    ));
}

#[rstest]
#[case::base("input_cost_per_token")]
#[case::modality("cache_read_input_audio_token_cost")]
fn xai_invalid_rate(#[case] field: &str) {
    assert!(matches!(
        xai_failure(field, "1e1000", 1),
        Err(CompletionCostError::Price(CallPriceError::Policy(
            PolicyError::InvalidPrice(DecimalLexemeError::Decimal(_))
        )))
    ));
}

#[test]
fn xai_retains_invalid_threshold() {
    let field = "input_cost_per_token_above_bad_tokens";
    assert!(matches!(
        xai_failure(field, "1", 1),
        Err(CompletionCostError::Price(CallPriceError::Generic(
            TokenCostError::Rate(TokenRateError::InvalidThreshold { key })
        ))) if key == field
    ));
}

#[tokio::test]
async fn xai_unknown_model() {
    let (service, _log) = hf_service(1);
    let usage = chat_usage();
    let model = "xai/missing";
    let view = hf_response(&usage, None, model);
    let args = billing_args(Some(&view), model, Some("xai"), Some(CallType::Acompletion));
    let call = bill_call(&args);
    let result = response_cost::<_, Stored, _, _>(&service, &call, None, &mut clock, None).await;
    assert!(matches!(
        result,
        Err(CompletionCostError::Price(CallPriceError::Generic(
            TokenCostError::UnknownModel
        )))
    ));
}

#[derive(Deserialize)]
struct Report {
    usage: Usage,
}

const RATES: &str = "      input_cost_per_token: 1\n      output_cost_per_token: 2\n";
const OPT_OUT: &str = "general_settings:\n  always_include_stream_usage: false\n";
const HIDDEN: &str = r#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#;

#[test]
fn translated_usage_defaults() {
    let text =
        CompletionRequest::parse(br#"{"model":"chat","prompt":"hello","stream":true}"#).unwrap();
    let chat = chat_request(&text).unwrap();
    assert!(chat.stream);
    assert!(!chat.retain_stream_usage);
    let (service, _log) = hf_service(1);
    let capabilities = CatalogCapabilities {
        chat_models: BTreeSet::from(["chat".to_owned()]),
        text_models: BTreeSet::new(),
    };
    let snapshot = service.lookup.model_cost.load();
    let context = TranslationContext {
        resolution: &service.lookup.resolution(&snapshot),
        model_capabilities: &capabilities,
        limits: SchemaLimits::default(),
    };
    let body = r#"{"model":"chat","contents":[{"role":"user","parts":[{"text":"hello"}]}]}"#;
    let input = serde_json::from_str(body).unwrap();
    let (genai, _) = translate_generate_content(&input, None, &context).unwrap();
    assert_eq!(genai.messages.len(), 1);
    assert!(!genai.retain_stream_usage);
}

#[test]
fn no_synthetic_usage() {
    let setup = StreamSetup {
        model: "gpt-4o-mini".to_owned(),
        stream_options: Some(StreamOptions {
            include_usage: true,
        }),
        merge_reasoning_in_choices: false,
        is_function_call: false,
        base_hidden_params: BTreeMap::new(),
        repeated_chunk_limit: 100,
        now: system_instant,
        next_id: Uuid::new_v4,
    };
    let mut wrapper = StreamWrapper::new("triton", setup);
    wrapper.usage_delivery = UsageDelivery::AsReported;
    let last = wrapper.finish().unwrap().unwrap();
    assert!(last.usage.is_none());
    assert_eq!(
        last.choices.first().unwrap().finish_reason.as_deref(),
        Some("stop")
    );
    assert!(wrapper.finish().is_none());
}

#[test]
fn metadata_only_chunks_keep_bounded_history() {
    let setup = StreamSetup {
        model: "custom-model".to_owned(),
        stream_options: None,
        merge_reasoning_in_choices: false,
        is_function_call: false,
        base_hidden_params: BTreeMap::new(),
        repeated_chunk_limit: 100,
        now: system_instant,
        next_id: Uuid::new_v4,
    };
    let mut wrapper = StreamWrapper::new("custom", setup);
    wrapper.usage_delivery = UsageDelivery::AsReported;
    let generic = serde_json::from_str(
        r#"{"text":"","is_finished":false,"finish_reason":"","provider_specific_fields":{"trace":"metadata"}}"#,
    )
    .unwrap();
    let input = ProviderChunk::Generic(Box::new(generic));
    let all_silent = (0..128_usize).all(|_| {
        let chunk = wrapper.push(&input).unwrap().unwrap();
        assert!(wrapper.shaper.chunks.len() <= 2);
        chat_chunk(&chunk, "custom-model", true).unwrap().is_none()
    });
    assert!(all_silent);
    assert_eq!(wrapper.shaper.chunks.len(), 2);
}

#[tokio::test]
async fn fireworks_usage_opt_out() {
    let frames = format!("{FIRST}{LAST}{DONE}");
    let fixture = reply("200 OK", &[("content-type", "text/event-stream")], &frames);
    let upstream = serve(fixture, Duration::ZERO).unwrap();
    let yaml = config(&upstream.address.to_string(), RATES).replace(
        "openai/gpt-4o-mini",
        "fireworks_ai/accounts/fireworks/models/llama-v3p1-8b-instruct",
    );
    let (app, state) = booted(&format!("{yaml}{OPT_OUT}")).await;
    let request = posted("/v1/chat/completions", HIDDEN);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    let sent = ChatRequest::parse(exchange.sent.as_bytes()).unwrap();
    assert_eq!(sent.stream_options.unwrap().include_usage, Some(false));
    assert!(!exchange.sent.contains("retain_stream_usage"));
    assert!(!exchange.body.contains("prompt_tokens"));
    drain_tasks(&state).await;
}

fn subscription_request(member: Subscription) -> PreparedRequest {
    let mut request = ChatRequest::parse(HIDDEN.as_bytes()).unwrap();
    request.retain_stream_usage = true;
    let operation = ChatOperation {
        model: "gpt-4o-mini".to_owned(),
        request,
        control: ControlOptions::default(),
    };
    PreparedRequest::Subscription(SubscriptionPrepared {
        member,
        operation: SubscriptionOperation::Chat(Box::new(operation)),
        stream: true,
        body: Vec::new(),
        client_model: None,
    })
}

#[rstest]
#[case::reported(r#","cost":0.07"#, 1, Decimal::new(7, 2))]
#[case::reasoning("", 1, Decimal::from(11_i32))]
#[case::reported_details(
    r#","completion_tokens_details":{"reasoning_tokens":2}"#,
    2,
    Decimal::from(14_i32)
)]
#[tokio::test]
async fn hidden_subscription_usage(
    #[case] fields: &str,
    #[case] reasoning_tokens: i64,
    #[case] expected: Decimal,
) {
    let reported = USAGE.replace(
        r#""total_tokens":5"#,
        &format!(r#""total_tokens":5{fields}"#),
    );
    let reasoning = LAST.replace(r#""content":"bye""#, r#""reasoning_content":"think""#);
    let frames = format!("{FIRST}{reasoning}{reported}{DONE}");
    let fixture = reply("200 OK", &[("content-type", "text/event-stream")], &frames);
    let upstream = serve(fixture, Duration::ZERO).unwrap();
    let (_app, state) = booted(&config(&upstream.address.to_string(), RATES)).await;
    let post = OutboundRequest {
        method: Method::POST,
        url: format!("http://{}/v1/chat/completions", upstream.address)
            .parse()
            .unwrap(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Json(HIDDEN.as_bytes().to_vec()),
        deadline: Duration::from_secs(10),
    };
    let response = state.executor.client.send(post).await.unwrap();
    let member = Subscription::Chatgpt;
    let prepared = subscription_request(member);
    let result = member
        .decode(&prepared, Upstream::Streaming(response))
        .unwrap();
    let OperationResult::Regional(RegionalResult::Stream(events)) = result else {
        panic!("expected a ChatGPT stream");
    };
    let rates = format!("{RATES}      output_cost_per_reasoning_token: 5\n");
    let (_, usage) = relay_with_clock(events.collect().await, false, &rates, SystemTime::now).await;
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (2, 3));
    assert_eq!(
        usage.completion_tokens_details.unwrap().reasoning_tokens,
        Some(reasoning_tokens)
    );
    assert_eq!(usage.cost, Some(expected));
    upstream.finish().unwrap();
}

#[tokio::test]
async fn hidden_anthropic_usage() {
    let events = [
        r#"{"type":"message_start","message":{"id":"msg_a","role":"assistant","model":"claude-3-haiku-20240307","usage":{"input_tokens":120,"output_tokens":1}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#,
        r#"{"type":"content_block_stop","index":0}"#,
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":17}}"#,
        r#"{"type":"message_stop"}"#,
    ];
    let frames = events.map(|event| format!("data: {event}\n\n")).concat();
    let fixture = reply("200 OK", &[("content-type", "text/event-stream")], &frames);
    let upstream = serve(fixture, Duration::ZERO).unwrap();
    let yaml = config(&upstream.address.to_string(), RATES)
        .replace("openai/gpt-4o-mini", "anthropic/claude-3-haiku-20240307")
        .replace("/v1\n", "\n");
    let (app, state) = booted(&format!("{yaml}{OPT_OUT}")).await;
    let seen = Arc::new(parity::BillingEvents::default());
    record_successes(&state, &seen);
    let request = posted("/v1/chat/completions", HIDDEN);
    let exchange = exchanged(app, request, upstream).await;
    assert_eq!(exchange.status, StatusCode::OK, "{}", exchange.body);
    assert!(exchange.body.contains("hello"));
    assert!(!exchange.body.contains("prompt_tokens"));
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    let entry = &logged.first().unwrap().payload;
    assert_eq!(entry.response_cost, Decimal::from(154_i32));
    let breakdown = entry.cost_breakdown.as_ref().unwrap();
    assert_eq!(breakdown.input_cost, Some(Decimal::from(120_i32)));
    assert_eq!(breakdown.output_cost, Some(Decimal::from(34_i32)));
    let report: Report = transcode(&entry.response).unwrap();
    assert_eq!(report.usage.prompt_tokens, 120);
    assert_eq!(report.usage.completion_tokens, 17);
    assert_eq!(report.usage.cost, Some(Decimal::from(154_i32)));
}

#[tokio::test]
async fn triton_estimates_missing_usage() {
    let frames = concat!(
        "{\"text_output\":\"hello\",\"is_finished\":false,\"stop_reason\":\"\",\"index\":0}\n",
        "{\"text_output\":\"\",\"is_finished\":true,\"stop_reason\":\"stop\",\"index\":0}\n",
    );
    let fixture = reply(
        "200 OK",
        &[("content-type", "application/x-ndjson")],
        frames,
    );
    let upstream = serve(fixture, Duration::ZERO).unwrap();
    let yaml = config(&upstream.address.to_string(), RATES)
        .replace("openai/gpt-4o-mini", "triton/gpt-4o-mini")
        .replace("/v1\n", "/generate\n");
    let (app, state) = booted(&yaml).await;
    let request = posted("/v1/chat/completions", WITH_USAGE);
    let exchange = exchanged(app, request, upstream).await;
    assert!(exchange.body.contains("hello"), "{}", exchange.body);
    let usage = final_usage(&exchange.body);
    assert!(usage.prompt_tokens > 0);
    assert_eq!(usage.completion_tokens, 1);
    let expected = Decimal::from(usage.prompt_tokens).checked_add(Decimal::from(2_i32));
    assert_eq!(usage.cost, expected);
    drain_tasks(&state).await;
}

const CUSTOM: &str = r#"class Handler:
    async def astreaming(self, **kwargs):
        usage = {"prompt_tokens": 49, "completion_tokens": 18, "total_tokens": 67, "cost": 0.13}
        yield {"text": "hello", "is_finished": False, "finish_reason": "", "index": 0, "tool_use": None, "usage": usage}
        yield {"text": "", "is_finished": True, "finish_reason": "stop", "index": 0, "tool_use": None, "usage": None}

handler = Handler()
"#;

fn custom_provider(source: &str, pricing: &str) -> (TempDir, PythonHooks, String) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let yaml = config("127.0.0.1:1", pricing).replace("openai/gpt-4o-mini", "custom-bill/my-model");
    let handler = "litellm_settings:\n  custom_provider_map:\n    - {provider: custom-bill, custom_handler: billing_fixture.handler}\n";
    let yaml_source = format!("{yaml}{OPT_OUT}{handler}");
    let path = root.join("config.yaml");
    fs::create_dir_all(root.join("betterlite/types")).unwrap();
    fs::write(root.join("betterlite/__init__.py"), "").unwrap();
    fs::write(root.join("betterlite/types/__init__.py"), "").unwrap();
    fs::write(
        root.join("betterlite/types/utils.py"),
        "class ModelResponse: pass\n",
    )
    .unwrap();
    fs::write(root.join("billing_fixture.py"), source).unwrap();
    fs::write(&path, &yaml_source).unwrap();
    (directory, PythonHooks::new(Some(path)), yaml_source)
}

enum CustomTier {
    ReportedCost,
    WithUsage,
    Separate,
    Leading,
    LeadingWithError,
}

fn custom_request(tier: &CustomTier) -> (String, String) {
    let generic = CUSTOM.replace(r#", "cost": 0.13"#, "");
    let fields = if matches!(tier, CustomTier::LeadingWithError) {
        r#""provider_specific_fields": {"service_tier": "default", "error": False}"#
    } else if matches!(tier, CustomTier::Leading) {
        r#""provider_specific_fields": {"service_tier": "default", "citation": "source"}"#
    } else {
        r#""provider_specific_fields": {"service_tier": "default"}"#
    };
    let billed = match tier {
        CustomTier::ReportedCost => return (CUSTOM.to_owned(), HIDDEN.to_owned()),
        CustomTier::WithUsage => {
            generic.replace(r#""usage": usage"#, &format!(r#""usage": usage, {fields}"#))
        }
        CustomTier::Separate | CustomTier::Leading | CustomTier::LeadingWithError => {
            let next = if matches!(tier, CustomTier::Separate) {
                r#"        yield {"text": "", "is_finished": True"#
            } else {
                r#"        yield {"text": "hello""#
            };
            let marker = format!(
                "        yield {{\"text\": \"\", \"is_finished\": False, \"finish_reason\": \"\", \"index\": 0, \"usage\": None, {fields}}}\n{next}"
            );
            generic.replace(next, &marker)
        }
    };
    let priority = HIDDEN.replace(
        r#""stream":true"#,
        r#""stream":true,"service_tier":"priority""#,
    );
    (billed, priority)
}

#[rstest]
#[case::reported(CustomTier::ReportedCost, Decimal::new(13, 2))]
#[case::served_default(CustomTier::WithUsage, Decimal::from(85_i32))]
#[case::tier_only(CustomTier::Separate, Decimal::from(85_i32))]
#[case::leading_tier(CustomTier::Leading, Decimal::from(85_i32))]
#[case::leading_tier_with_error_field(CustomTier::LeadingWithError, Decimal::from(85_i32))]
#[tokio::test]
async fn hidden_custom_usage(#[case] tier: CustomTier, #[case] charge: Decimal) {
    let (python, request_body) = custom_request(&tier);
    let pricing = format!(
        "{RATES}      input_cost_per_token_priority: 3\n      output_cost_per_token_priority: 4\n"
    );
    let (_directory, hooks, source) = custom_provider(&python, &pricing);
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let loaded = loader.load(&source).unwrap();
    let (chat, mut shared) = executor_and_shared(&loaded, BTreeMap::new(), None);
    let providers = LegacyProviders::load(&loaded, &chat.deployments, &shared.environment, &hooks)
        .await
        .unwrap();
    shared.python_hooks = Arc::new(hooks);
    shared.legacy_providers = Arc::new(providers);
    let (app, state) = application(&loaded, chat, Arc::new(shared), &TaskTracker::new())
        .await
        .unwrap();
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let request = posted("/v1/chat/completions", &request_body);
    let response = app.oneshot(request).await.unwrap();
    let body = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let text = str::from_utf8(&body).unwrap();
    assert!(text.contains("hello"), "{text}");
    assert!(!text.contains("prompt_tokens"));
    assert_custom_tier(text, &tier);
    drain_tasks(&state).await;
    let logged = seen.logged();
    let report: Report = transcode(&logged.first().unwrap().response).unwrap();
    assert_eq!(
        (report.usage.prompt_tokens, report.usage.completion_tokens),
        (49, 18)
    );
    assert_eq!(report.usage.cost, Some(charge));
}

fn assert_custom_tier(text: &str, tier: &CustomTier) {
    let (text_index, tier_index, citation, error) = match tier {
        CustomTier::ReportedCost => return,
        CustomTier::WithUsage => (0_usize, 0_usize, None, None),
        CustomTier::Separate => (0_usize, 1_usize, None, None),
        CustomTier::Leading => (1_usize, 0_usize, Some("source"), None),
        CustomTier::LeadingWithError => (1_usize, 0_usize, None, Some(JsonValue::Bool(false))),
    };
    let mut frames = text.lines().filter_map(|line| line.strip_prefix("data: "));
    let chunks: [Chunk; 2] =
        array::from_fn(|_| serde_json::from_str(frames.next().unwrap()).unwrap());
    let choices = chunks
        .each_ref()
        .map(|chunk| chunk.choices.first().unwrap());
    let deltas = choices.map(|choice| choice.delta.as_ref().unwrap());
    assert_eq!(deltas[0].role.as_deref(), Some("assistant"));
    assert_eq!(deltas[1].role, None);
    assert_eq!(deltas[text_index].content.as_deref(), Some("hello"));
    assert_eq!(chunks[tier_index].service_tier.as_deref(), Some("default"));
    if tier_index != text_index {
        assert_eq!(
            deltas[tier_index].content.as_deref().unwrap_or_default(),
            ""
        );
    }
    let fields = choices[tier_index].provider_fields().unwrap();
    let served_tier = fields.get("service_tier").unwrap();
    assert_eq!(served_tier.as_str(), Some("default"));
    assert_eq!(fields.get("error"), error.as_ref());
    assert_eq!(fields.get("citation").and_then(JsonValue::as_str), citation);
}

#[rstest]
#[case::configured("      aws_region_name: us-gov-west-1\n", "example.com", 1248)]
#[case::endpoint("", "bedrock-mantle.us-gov-west-1.api.aws", 1248)]
#[case::default("", "example.com", 1040)]
#[tokio::test]
async fn mantle_catalog_rate(#[case] region: &str, #[case] host: &str, #[case] nanos: i64) {
    let yaml = config(host, region)
        .replace("http:", "https:")
        .replace("openai/gpt-4o-mini", "bedrock_mantle/openai.gpt-oss-20b");
    let (_app, state) = booted(&yaml).await;
    let usage = billed_stream(&state, 0, &HeaderMap::new(), WITH_USAGE).await;
    assert_eq!(usage.cost, Some(Decimal::new(nanos, 9)));
}

#[tokio::test]
async fn mantle_request_region() {
    let yaml = config("example.com", "      aws_region_name: us-gov-west-1\n")
        .replace("http:", "https:")
        .replace("openai/gpt-4o-mini", "bedrock_mantle/openai.gpt-oss-20b");
    let (_app, state) = booted(&yaml).await;
    let request = WITH_USAGE.replace(
        r#""stream":true"#,
        r#""stream":true,"aws_region_name":"us-east-1""#,
    );
    let usage = billed_stream(&state, 0, &HeaderMap::new(), &request).await;
    assert_eq!(usage.cost, Some(Decimal::new(1040, 9)));
}

#[rstest]
#[case::regional("us-central1", 33)]
#[case::global("global", 30)]
#[tokio::test]
async fn vertex_endpoint_cost(#[case] location: &str, #[case] micros: i64) {
    let options = format!("      vertex_location: {location}\n");
    let yaml = config("example.com", &options)
        .replace("http:", "https:")
        .replace("openai/gpt-4o-mini", "vertex_ai/gemini-3.5-flash");
    let (_app, state) = booted(&yaml).await;
    let usage = billed_stream(&state, 0, &HeaderMap::new(), WITH_USAGE).await;
    assert_eq!(usage.cost, Some(Decimal::new(micros, 6)));
}

async fn relay(
    upstream: Vec<Result<Vec<u8>, HttpError>>,
    include: bool,
) -> (Vec<Option<String>>, Usage) {
    relay_with_clock(upstream, include, RATES, SystemTime::now).await
}

async fn relay_with_clock(
    upstream: Vec<Result<Vec<u8>, HttpError>>,
    include: bool,
    rates: &str,
    now: fn() -> SystemTime,
) -> (Vec<Option<String>>, Usage) {
    let (_app, state) = booted(&config("127.0.0.1:1", rates)).await;
    let log = ChunkLog::default();
    let mut source = item_source(&state, upstream, &log, &TaskTracker::new());
    Arc::get_mut(&mut source.end.logging).unwrap().now = now;
    source.include_usage = include;
    let deployment = state.executor.deployments.first().unwrap();
    let request = ChatRequest::parse(WITH_USAGE.as_bytes()).unwrap();
    let counter = Arc::clone(&state.chat_calls().unwrap().counter);
    let selected = Some((0, counter, UNIX_EPOCH));
    let (mut items, _billing) =
        priced_items(source, deployment, Arc::clone(&state), &request, selected);
    let mut ids = Vec::new();
    let mut emitted = None;
    while let Some(item) = items.next().await {
        match item {
            Ok(StreamItem::Chunk(chunk)) => {
                let frame: Frame = transcode(&chunk.body).unwrap();
                ids.push(Some(frame.id));
                if frame.usage.is_some() {
                    assert_eq!(frame.model, "chat");
                    assert!(emitted.is_none());
                    emitted = frame.usage;
                }
            }
            Ok(StreamItem::Bytes(_) | StreamItem::Text(_)) => panic!("expected a model chunk"),
            Err(failure) => {
                assert_eq!(failure.status_code, Some(500));
                ids.push(None);
            }
        }
    }
    let stored = log.collected();
    let report: Report = transcode(stored.chunks.last().unwrap()).unwrap();
    assert_eq!(emitted, include.then(|| report.usage.clone()));
    (ids, report.usage)
}

#[derive(Deserialize)]
struct Frame {
    id: String,
    model: String,
    usage: Option<Usage>,
}

#[derive(Default)]
struct FailureCharges(Mutex<Vec<(i64, i64, Decimal)>>, Mutex<Vec<Usage>>);

#[async_trait]
impl CallbackLogger for FailureCharges {
    fn callback_name(&self) -> &'static str {
        "failure_charges"
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let payload = &event.payload;
        if let Some(record) = &payload.metadata.usage_object {
            self.1.lock().unwrap().push(transcode(record).unwrap());
        }
        self.0.lock().unwrap().push((
            payload.prompt_tokens,
            payload.completion_tokens,
            payload.response_cost,
        ));
        Ok(())
    }
}

fn failure_charges(state: &ServerState) -> Arc<FailureCharges> {
    let charges = Arc::new(FailureCharges::default());
    let sink = CallbackSink::Logger(Arc::<FailureCharges>::clone(&charges));
    let identity = CallbackIdentity {
        class_name: charges.callback_name().to_owned(),
        attributes: IndexMap::new(),
    };
    let registered =
        state
            .shared
            .callbacks
            .write()
            .unwrap()
            .register(identity, sink, CallbackList::Failure);
    assert_eq!(registered, Registration::Registered);
    charges
}

#[rstest]
#[case::deployment("", Decimal::from(8_i32))]
#[case::provider(r#","cost":0.07"#, Decimal::new(7, 2))]
#[case::free(r#","cost":0"#, Decimal::ZERO)]
#[tokio::test]
async fn failure_callback_cost(#[case] price: &str, #[case] expected: Decimal) {
    let reported = USAGE.replace(
        r#""total_tokens":5"#,
        &format!(r#""total_tokens":5{price}"#),
    );
    let error = r#"data: {"error":{"message":"cut","type":"server_error","code":500}}"#;
    let frames = format!("{FIRST}{reported}{error}\n\n");
    let fixture = reply("200 OK", &[("content-type", "text/event-stream")], &frames);
    let upstream = serve(fixture, Duration::ZERO).unwrap();
    let (app, state) = booted(&config(&upstream.address.to_string(), RATES)).await;
    let charges = failure_charges(&state);
    let request = posted("/v1/chat/completions", WITH_USAGE);
    let exchange = exchanged(app, request, upstream).await;
    assert!(exchange.body.contains("good"), "{}", exchange.body);
    drain_tasks(&state).await;
    assert_eq!(*charges.0.lock().unwrap(), [(2, 3, expected)]);
}

#[rstest]
#[case::percentage("", Decimal::new(42, 2), "0.5", Decimal::new(63, 2))]
#[case::fixed("", Decimal::ZERO, "{fixed_amount: 0.1}", Decimal::new(1, 1))]
#[case::deployment(RATES, Decimal::new(42, 2), "0", Decimal::from(8_i32))]
#[tokio::test]
async fn interrupted_xai_margin(
    #[case] rates: &str,
    #[case] quote: Decimal,
    #[case] margin: &str,
    #[case] charge: Decimal,
) {
    let reported = USAGE.replace(
        r#""total_tokens":5"#,
        &format!(r#""total_tokens":5,"cost":{quote}"#),
    );
    let frames = format!("{FIRST}{reported}data: broken\n\n").replace("gpt-4o-mini", "grok-3");
    let fixture = reply("200 OK", &[("content-type", "text/event-stream")], &frames);
    let upstream = serve(fixture, Duration::ZERO).unwrap();
    let yaml =
        config(&upstream.address.to_string(), rates).replace("openai/gpt-4o-mini", "xai/grok-3");
    let settings = format!("litellm_settings:\n  cost_margin_config:\n    xai: {margin}\n");
    let (app, state) = booted(&format!("{yaml}{settings}")).await;
    let charges = failure_charges(&state);
    let request = posted("/v1/chat/completions", WITH_USAGE);
    let exchange = exchanged(app, request, upstream).await;
    assert!(exchange.body.contains("good"), "{}", exchange.body);
    drain_tasks(&state).await;
    assert_eq!(*charges.0.lock().unwrap(), [(2, 3, charge)]);
    let logged = charges.1.lock().unwrap();
    assert_eq!(logged.first().unwrap().cost, Some(quote));
}

#[tokio::test]
async fn interrupted_anthropic_cache() {
    let events = [
        r#"{"type":"message_start","message":{"id":"msg_a","role":"assistant","model":"claude-3-haiku-20240307","usage":{"input_tokens":120,"output_tokens":1,"cache_read_input_tokens":40}}}"#,
        r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"one two three four"}}"#,
        r#"{"type":"error","error":{"type":"overloaded_error","message":"cut"}}"#,
    ];
    let frames = events.map(|event| format!("data: {event}\n\n")).concat();
    let fixture = reply("200 OK", &[("content-type", "text/event-stream")], &frames);
    let upstream = serve(fixture, Duration::ZERO).unwrap();
    let rates = format!("{RATES}      cache_read_input_token_cost: 0.25\n");
    let yaml = config(&upstream.address.to_string(), &rates)
        .replace("openai/gpt-4o-mini", "anthropic/claude-3-haiku-20240307")
        .replace("/v1\n", "\n");
    let (app, state) = booted(&format!("{yaml}{OPT_OUT}")).await;
    let charges = failure_charges(&state);
    let request = posted("/v1/chat/completions", HIDDEN);
    let exchange = exchanged(app, request, upstream).await;
    assert!(
        exchange.body.contains("one two three four"),
        "{}",
        exchange.body
    );
    assert!(!exchange.body.contains("prompt_tokens"));
    drain_tasks(&state).await;
    assert_eq!(
        *charges.0.lock().unwrap(),
        [(160, 4, Decimal::from(138_i32))]
    );
    let logged = charges.1.lock().unwrap();
    let usage = logged.first().unwrap();
    assert_eq!(
        usage.prompt_tokens_details.as_ref().unwrap().cached_tokens,
        Some(40)
    );
}

#[tokio::test]
async fn reuses_hidden_params() {
    let (_app, state) = booted(&config("127.0.0.1:1", RATES)).await;
    let counter = Arc::clone(&state.chat_calls().unwrap().counter);
    let source = item_source(
        &state,
        Vec::new(),
        &ChunkLog::default(),
        &TaskTracker::new(),
    );
    let deployment = state.executor.deployments.first().unwrap();
    let request = ChatRequest::parse(HIDDEN.as_bytes()).unwrap();
    let (_items, billing) = priced_items(
        source,
        deployment,
        Arc::clone(&state),
        &request,
        Some((0, counter, UNIX_EPOCH)),
    );
    let active = billing.unwrap();
    let _hidden_only = active
        .retain(br#"{"_hidden_params":{"custom_llm_provider":"old","region_name":"west"}}"#)
        .unwrap();
    let records = active.records.lock().unwrap();
    let hidden = records.first().unwrap().hidden_object().unwrap();
    assert_eq!(hidden.get("region_name").unwrap().as_str(), Some("west"));
    assert_eq!(
        hidden.get("custom_llm_provider").unwrap().as_str(),
        Some("openai")
    );
}

#[tokio::test]
async fn explicit_zero_usage() {
    let reported = USAGE
        .replace("tokens\":2", "tokens\":0")
        .replace("tokens\":3", "tokens\":0")
        .replace("tokens\":5", "tokens\":0");
    let (_, usage) = relay(sse(&[FIRST, &reported, DONE]), true).await;
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (0, 0));
    assert_eq!(usage.cost, None);
}
#[tokio::test]
async fn partial_usage_on_error() {
    let mut upstream = sse(&[FIRST, USAGE]);
    upstream.push(Err(HttpError::Timeout));
    let (ids, usage) = relay(upstream, false).await;
    assert_eq!(ids, [Some("c1".to_owned()), None]);
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (2, 3));
    assert_eq!(usage.cost, Some(Decimal::from(8_i32)));
}

#[tokio::test]
async fn model_aware_tokens() {
    let first = FIRST
        .replace("good", "\u{4f60}\u{597d}")
        .replace("gpt-4o-mini", "gpt-4o");
    let (_, usage) = relay(sse(&[&first, DONE]), true).await;
    assert_eq!(usage.completion_tokens, 1);
    let expected = Decimal::from(usage.prompt_tokens).checked_add(Decimal::from(2_i32));
    assert_eq!(usage.cost, expected);
}

#[rstest]
#[case::empty("{}", false)]
#[case::text(r#"{"content":""}"#, false)]
#[case::tools(r#"{"tool_calls":[]}"#, false)]
#[case::space(r#"{"content":" "}"#, true)]
#[case::content(r#"{"content":"more","tool_calls":[]}"#, true)]
#[tokio::test]
async fn empty_usage_delta(#[case] delta: &str, #[case] visible: bool) {
    let choices = format!(r#"[{{"index":0,"delta":{delta},"finish_reason":null}}]"#);
    let reported = USAGE.replace("[]", &choices);
    let (ids, usage) = relay(sse(&[FIRST, &reported, LAST, DONE]), true).await;
    let expected = if visible {
        ["c1", "c3", "c2", "c2"]
            .map(|id| Some(id.to_owned()))
            .to_vec()
    } else {
        ["c1", "c2", "c2"].map(|id| Some(id.to_owned())).to_vec()
    };
    assert_eq!(ids, expected);
    assert_eq!(usage.cost, Some(Decimal::from(8_i32)));
}

#[tokio::test]
async fn broken_content_keeps_usage() {
    let broken = LAST.replace(
        r#""content":"bye""#,
        r#""audio":{"data":"A","transcript":"bye"}"#,
    );
    assert_invalid_content(&broken).await;
    let reported = USAGE.replace(r#""total_tokens":5"#, r#""total_tokens":5,"cost":0.07"#);
    let (_, usage) = relay(sse(&[FIRST, &reported, &broken, DONE]), true).await;
    assert_eq!(usage.total_tokens, 5);
    assert_eq!(usage.cost, Some(Decimal::new(7, 2)));
}

#[rstest]
#[case::exact_limit(0, true)]
#[case::over_limit(1, false)]
#[tokio::test]
async fn bounded_usage_events(#[case] extra: usize, #[case] finished: bool) {
    let (_app, state) = booted(&config("127.0.0.1:1", RATES)).await;
    let limit = state.executor.client.limits.body_bytes;
    let event = USAGE.strip_prefix("data: ").unwrap().trim_end();
    let mut frames = Vec::new();
    let mut remaining = limit.checked_add(extra).unwrap();
    // Individually valid usage events are smaller than the SSE parser's buffer.
    while remaining > 0 {
        let size = if remaining < 0x0002_0000 {
            remaining
        } else {
            0x0001_0000
        };
        let width = size.checked_sub(event.len()).unwrap();
        let data = "x".repeat(width);
        let frame = event.replace("c3", &format!("c3{data}"));
        frames.push(Ok(format!("data: {frame}\n\n").into_bytes()));
        remaining = remaining.checked_sub(size).unwrap();
    }
    frames.extend(sse(&[DONE]));
    let (ids, usage) = relay(frames, finished).await;
    assert_eq!(ids.len(), 1);
    assert_eq!(ids.first().unwrap().is_some(), finished);
    assert_eq!(usage.cost, Some(Decimal::from(8_i32)));
}
