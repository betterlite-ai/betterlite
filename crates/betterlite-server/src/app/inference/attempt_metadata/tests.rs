#![cfg(test)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_bedrock::mantle_inputs::records::MantleGlobals;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, ResponseMetadataUpdater as _};
use betterlite_sdk::call_wrapper::ports::CallTimes;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_tokenizer::count::error::CountError;
use chrono::DateTime;
use indexmap::IndexMap;
use rstest::rstest;

use super::AttemptMetadata;
use super::priced::{Priced, Regions};
use crate::cost_estimate_route::testing::service_from;

const CHAT_REQUEST: &str = r#"{"model":"gpt-4o","custom_llm_provider":"openai","litellm_call_id":"call-1","metadata":{"litellm_received_at":1767225600.0}}"#;
const CHAT_ANSWER: &str = r#"{"id":"chatcmpl-1","created":1700000000,"model":"gpt-4o","object":"chat.completion","choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"hi"}}],"usage":{"prompt_tokens":1000,"completion_tokens":500,"total_tokens":1500}}"#;
const IMAGE_REQUEST: &str = r#"{"model":"azure/standard/1024-x-1024/dall-e-3","custom_llm_provider":"azure","litellm_call_id":"call-2"}"#;
const IMAGE_ANSWER: &str = r#"{"created":1700000000,"data":[{"url":"https://example.invalid/1.png"},{"url":"https://example.invalid/2.png"}],"size":"1024x1024","quality":"standard"}"#;

struct NoCounts;

#[async_trait]
impl BillingTokenCounter for NoCounts {
    async fn count_messages(&self, _model: &str, _messages: &[Json]) -> Result<usize, CountError> {
        Ok(0)
    }

    async fn count_text(&self, _model: &str, _text: &str) -> Result<usize, CountError> {
        Ok(0)
    }
}

struct Scenario<'call> {
    call_type: &'call str,
    model: &'call str,
    request: &'call str,
    answer: &'call str,
    hidden: &'call str,
}

const CHAT: Scenario<'static> = Scenario {
    call_type: "acompletion",
    model: "gpt-4o",
    request: CHAT_REQUEST,
    answer: CHAT_ANSWER,
    hidden: r#"{"api_base":"https://api.openai.com","_response_ms":1500.0}"#,
};

fn step() -> AttemptMetadata {
    let asset = (BundledCatalog::default().asset)().expect("the bundled catalog is readable");
    let service = service_from(&asset).expect("the bundled catalog parses");
    AttemptMetadata {
        service: Some(Arc::new(service)),
        counter: Arc::new(NoCounts),
        detailed_timing: false,
        vertex: VertexSettings::default(),
        mantle: MantleGlobals::default(),
    }
}

fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).expect("the fixture is a JSON object")
}

fn times() -> CallTimes {
    CallTimes {
        start: DateTime::parse_from_rfc3339("2026-01-01T00:00:00.500+00:00").unwrap(),
        end: DateTime::parse_from_rfc3339("2026-01-01T00:00:02+00:00").unwrap(),
    }
}

// a logging object whose callbacks took the given time
pub(crate) fn logging(callback_ms: f64) -> LoggingHandle {
    let init = LoggingInit {
        model: "gpt-4o".to_owned(),
        call_type: "acompletion".to_owned(),
        start_time: times().start,
        litellm_call_id: "state-call".to_owned(),
        function_id: String::new(),
        messages: None,
        stream: None,
        litellm_trace_id: None,
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds");
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    let mut state = LoggingState::new(
        init,
        setup,
        &redactor,
        || "trace-1".to_owned(),
        || Duration::ZERO,
    )
    .expect("the logging state builds");
    state.callback_duration_ms = callback_ms;
    LoggingHandle {
        state: Arc::new(Mutex::new(state)),
        correlation: Arc::new(Mutex::new(context)),
        deferred: Arc::new(Mutex::new(None)),
    }
}

async fn stamped(call: &Scenario<'_>, logging: Option<&LoggingHandle>) -> JsonObject {
    let request = object(call.request);
    let answer: Json = serde_json::from_str(call.answer).expect("the answer is JSON");
    let mut hidden = object(call.hidden);
    let update = MetadataUpdate {
        logging,
        call_type: call.call_type,
        model: Some(call.model),
        request: &request,
        times: times(),
        answer: Some(&answer),
    };
    step().update(Some(&mut hidden), update).await;
    hidden
}

#[tokio::test]
async fn chat_answer_gets_its_price_call_id_model_and_receive_anchored_timing() {
    let hidden = stamped(&CHAT, None).await;
    let keys: Vec<&str> = hidden.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "api_base",
            "_response_ms",
            "litellm_overhead_time_ms",
            "callback_duration_ms",
            "litellm_call_id",
            "response_cost",
            "additional_headers",
            "litellm_model_name",
        ]
    );
    let expected = object(
        r#"{"api_base":"https://api.openai.com","_response_ms":2000.0,"litellm_overhead_time_ms":500.0,"callback_duration_ms":0.0,"litellm_call_id":"call-1","response_cost":0.0075,"additional_headers":{},"litellm_model_name":"gpt-4o"}"#,
    );
    assert_eq!(hidden, expected);
}

#[tokio::test]
async fn state_callback_duration_and_call_id_win_over_the_fresh_defaults() {
    let handle = logging(12.345_678_f64);
    let hidden = stamped(&CHAT, Some(&handle)).await;
    assert_eq!(
        hidden.get("callback_duration_ms"),
        object(r#"{"ms":12.3457}"#).get("ms")
    );
    assert_eq!(
        hidden.get("litellm_call_id"),
        Some(&Json::Text("state-call".to_owned()))
    );
    // the state's litellm_params carry no receive stamp, so the window starts at the call
    assert_eq!(
        hidden.get("_response_ms"),
        object(r#"{"ms":1500.0}"#).get("ms")
    );
}

#[tokio::test]
async fn result_without_hidden_params_puts_the_timing_on_the_state_only() {
    let handle = logging(0.0_f64);
    let request = object(CHAT_REQUEST);
    let update = MetadataUpdate {
        logging: Some(&handle),
        call_type: "acompletion",
        model: Some("gpt-4o"),
        request: &request,
        times: times(),
        answer: None,
    };
    step().update(None, update).await;
    let state = handle.state.lock().unwrap();
    let expected = IndexMap::from([("_response_ms".to_owned(), 1500.0_f64)]);
    assert_eq!(state.response_timing_metrics, expected);
}

#[rstest]
#[case::priced_by_the_service("{}", "0.0799998476288")]
#[case::stamped_cost_kept(r#"{"response_cost":0.5}"#, "0.5")]
#[tokio::test]
async fn image_answer_cost(#[case] hidden: &str, #[case] cost: &str) {
    let call = Scenario {
        call_type: "image_generation",
        model: "azure/standard/1024-x-1024/dall-e-3",
        request: IMAGE_REQUEST,
        answer: IMAGE_ANSWER,
        hidden,
    };
    let answered = stamped(&call, None).await;
    let expected = object(&format!(r#"{{"cost":{cost}}}"#));
    assert_eq!(answered.get("response_cost"), expected.get("cost"));
}

#[tokio::test]
async fn unbilled_get_responses_answer_costs_zero() {
    let call = Scenario {
        call_type: "aget_responses",
        model: "gpt-4o",
        request: r#"{"model":"gpt-4o","litellm_call_id":"call-3"}"#,
        answer: r#"{"id":"resp_1","object":"response","status":"completed","model":"gpt-4o"}"#,
        hidden: r#"{"response_cost":0.5}"#,
    };
    let hidden = stamped(&call, None).await;
    assert_eq!(
        hidden.get("response_cost"),
        object(r#"{"cost":0.0}"#).get("cost")
    );
}

#[tokio::test]
async fn stream_seed_is_priced_as_an_answer_without_usage() {
    let request = object(CHAT_REQUEST);
    let mut hidden = object(r#"{"model_id":"dep-1","api_base":"https://api.openai.com"}"#);
    let update = MetadataUpdate {
        logging: None,
        call_type: "acompletion",
        model: Some("gpt-4o"),
        request: &request,
        times: times(),
        answer: None,
    };
    step().update(Some(&mut hidden), update).await;
    let Some(Json::Number(cost)) = hidden.get("response_cost") else {
        panic!("the seed's cost is not a number");
    };
    assert_eq!(cost.as_f64(), Some(0.0_f64));
}

#[tokio::test]
async fn additional_headers_come_back_prefixed_with_the_internal_ones_kept() {
    let call = Scenario {
        hidden: r#"{"additional_headers":{"x-request-id":"req-1","x-litellm-model-group":"group-1","llm_provider-date":"today"}}"#,
        ..CHAT
    };
    let hidden = stamped(&call, None).await;
    let expected = object(
        r#"{"x-litellm-model-group":"group-1","llm_provider-date":"today","llm_provider-x-request-id":"req-1"}"#,
    );
    assert_eq!(
        hidden.get("additional_headers"),
        Some(&Json::Object(expected))
    );
}

// the attempt's request stands in for the logging object's optional_params and litellm_params
#[rstest]
#[case::declared_vertex_location(
    r#"{"custom_llm_provider":"vertex_ai","vertex_location":"europe-west4"}"#,
    "vertex_ai/gemini-2.5-pro",
    Some("europe-west4"),
    None
)]
#[case::provider_from_the_model_prefix(
    r#"{"vertex_ai_location":"asia-northeast1"}"#,
    "vertex_ai/gemini-2.5-pro",
    Some("asia-northeast1"),
    None
)]
#[case::vertex_default_location(
    r#"{"custom_llm_provider":"vertex_ai"}"#,
    "vertex_ai/gemini-2.5-pro",
    Some("us-central1"),
    None
)]
#[case::mantle_region(
    r#"{"custom_llm_provider":"bedrock_mantle","aws_region_name":"eu-west-1"}"#,
    "bedrock_mantle/openai.gpt-oss-120b",
    None,
    Some("eu-west-1")
)]
#[case::other_provider(r#"{"custom_llm_provider":"openai"}"#, "gpt-4o", None, None)]
fn cost_request_carries_the_attempt_regions(
    #[case] params: &str,
    #[case] model: &str,
    #[case] location: Option<&str>,
    #[case] region: Option<&str>,
) {
    let metadata = step();
    let service = metadata
        .service
        .as_deref()
        .expect("the step holds a service");
    let request = object(params);
    let answer: Json = serde_json::from_str(CHAT_ANSWER).expect("the answer is JSON");
    let hidden = JsonObject::new();
    let update = MetadataUpdate {
        logging: None,
        call_type: "acompletion",
        model: Some(model),
        request: &request,
        times: times(),
        answer: Some(&answer),
    };
    let regions = Regions {
        service,
        vertex: &metadata.vertex,
        mantle: &metadata.mantle,
    };
    let priced = Priced::read(&answer, &hidden, &update, &regions).expect("the answer reads");
    let cost = priced.request(&answer, &update, None);
    assert_eq!((cost.vertex_location, cost.region_name), (location, region));
}
