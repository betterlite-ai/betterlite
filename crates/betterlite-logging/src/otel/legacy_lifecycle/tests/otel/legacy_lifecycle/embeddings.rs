use std::sync::{Arc, RwLock};
use std::time::Duration;

use betterlite_config::sections::logging_privacy::Settings;
use betterlite_error::normalize::Normalizer;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::logging_metadata::base64::Base64Truncator;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_streams::assembler::ChatStreamAssembler;
use betterlite_logging::logging_success::dispatch::dispatch_success_handlers;
use betterlite_logging::logging_success::handler::SuccessHandler;
use betterlite_logging::logging_success::payload_state::standard_logging_object;
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_logging::otel::legacy_lifecycle::logger::LegacyOtelLogger;
use betterlite_logging::payload::builder::{PayloadBuilder, PayloadBuilderConfig};
use betterlite_logging::payload::deps::{PayloadSettings, PayloadSources};
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_logging::registry::{CallbackRegistry, Registration};
use betterlite_models::decisions::Json;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use opentelemetry::Value;
use rstest::rstest;

use crate::support::{Rig, attribute, text_attribute};

struct FixedClock;

impl SuccessClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2024-01-01T00:00:01Z").unwrap()
    }
}

fn registry(rig: &Rig, vendor: &str, privacy: Settings) -> RwLock<CallbackRegistry> {
    let logger = LegacyOtelLogger::new(Arc::new(rig.in_memory(Some(vendor))), Arc::new(privacy));
    let mut registry = CallbackRegistry::new(4);
    let registered = registry.register(
        CallbackIdentity {
            class_name: vendor.to_owned(),
            attributes: IndexMap::new(),
        },
        CallbackSink::Logger(Arc::new(logger)),
        CallbackList::Success,
    );
    assert_eq!(registered, Registration::Registered);
    RwLock::new(registry)
}

fn request(call_type: &str, model: Option<&str>) -> SuccessRequest {
    let mut response: IndexMap<String, Json> = serde_json::from_str(
        r#"{"object":"list",
            "data":[{"index":0,"object":"embedding","embedding":"private-vector"}],
            "usage":{"prompt_tokens":7,"total_tokens":7,"prompt_tokens_details":{"cached_tokens":2}}}"#,
    ).unwrap();
    response.insert(
        "model".to_owned(),
        model.map_or(Json::Null, |name| Json::Text(name.to_owned())),
    );
    SuccessRequest {
        result: SuccessResult::Embeddings(Json::Object(response)),
        start_time: None,
        end_time: None,
        cache_hit: None,
        prefer_async_handlers: call_type == "aembedding",
        standard_logging_object: None,
        guardrail_snapshot: None,
    }
}

fn logging_state(
    call_type: &str,
    context: &mut CorrelationContext,
    redactor: &Redactor,
) -> LoggingState {
    let init = serde_json::from_str(&format!(
        r#"{{"model":"request-alias","call_type":"{call_type}","messages":"private-input",
            "start_time":"2024-01-01T00:00:00Z","litellm_call_id":"embedding-1","function_id":"fn"}}"#
    )).unwrap();
    let mut state = LoggingState::new(
        init,
        CorrelationSetup {
            context,
            settings: CorrelationSettings::default(),
        },
        redactor,
        || "trace-1".to_owned(),
        || Duration::ZERO,
    )
    .unwrap();
    // Both delivery modes must distinguish the provider response from combined billing totals.
    state.model_call_details.insert(
        "combined_usage_object".to_owned(),
        serde_json::from_str(r#"{"prompt_tokens":19,"total_tokens":19}"#).unwrap(),
    );
    state
}

async fn deliver(
    rig: &Rig,
    vendor: &str,
    call: &SuccessRequest,
    turn_off: bool,
    excluded_fields: &[String],
) -> StandardLoggingPayload {
    let privacy = Settings {
        turn_off_message_logging: turn_off,
        redact_user_api_key_info: false,
    };
    let redactor = Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap());
    let mut context = CorrelationContext::default();
    let call_type = if call.prefer_async_handlers {
        "aembedding"
    } else {
        "embedding"
    };
    let mut state = logging_state(call_type, &mut context, &redactor);
    let handler = SuccessHandler {
        registry: &registry(rig, vendor, privacy),
        payload_builder: &PayloadBuilder::new(PayloadBuilderConfig {
            sources: Arc::new(PayloadSources::default()),
            settings: PayloadSettings::default(),
            redactor,
            normalizer: Arc::new(Normalizer::new().unwrap()),
            truncator: Base64Truncator::new(4_096).unwrap(),
            privacy: Arc::new(privacy),
        }),
        stream_assembler: &ChatStreamAssembler,
        clock: &FixedClock,
        excluded_fields,
        known_callback: &|_| false,
        privacy,
        cost: None,
    };
    Box::pin(dispatch_success_handlers(
        &handler,
        &mut state,
        &mut context,
        call,
    ))
    .await;
    standard_logging_object(&state).unwrap().unwrap()
}

#[rstest]
#[case::arize("arize", "aembedding", Vec::new())]
#[case::phoenix("arize_phoenix", "aembedding", Vec::new())]
#[case::weave("weave_otel", "aembedding", Vec::new())]
#[case::sync_arize("arize", "embedding", Vec::new())]
#[case::sync_weave("weave_otel", "embedding", Vec::new())]
#[case::excluded_arize("arize", "aembedding", vec!["response".to_owned()])]
#[case::excluded_weave("weave_otel", "aembedding", vec!["response".to_owned()])]
#[tokio::test]
async fn redacted_embedding_delivery(
    #[case] vendor: &str,
    #[case] call_type: &str,
    #[case] excluded: Vec<String>,
) {
    let rig = Rig::new();
    let call = request(call_type, Some("provider-model"));
    let stored = deliver(&rig, vendor, &call, true, &excluded).await;
    assert_eq!(stored.model, "request-alias");
    assert_eq!(stored.total_tokens, 19);
    assert_eq!(
        stored.response.unwrap(),
        serde_json::from_str::<Json>(r#"{"text":"redacted-by-litellm"}"#).unwrap()
    );
    assert_eq!(rig.names(), ["litellm_request"]);
    let span = rig.span("litellm_request");
    assert_eq!(
        text_attribute(&span, "llm.response.model"),
        "provider-model"
    );
    assert_eq!(
        attribute(&span, "llm.token_count.prompt"),
        Some(&Value::I64(7))
    );
    assert_eq!(
        attribute(&span, "llm.token_count.total"),
        Some(&Value::I64(7))
    );
    assert_eq!(
        attribute(&span, "llm.token_count.prompt_details.cache_read"),
        Some(&Value::I64(2))
    );
    assert!(!format!("{:?}", span.attributes).contains("private-"));
    assert!(attribute(&span, "embedding.vector.0").is_none());
    if vendor == "weave_otel" {
        let output = text_attribute(&span, "output.value");
        assert!(output.contains(r#""data":[]"#));
        assert!(output.contains(r#""object":"list""#));
    }
}

#[rstest]
#[case::sync("embedding")]
#[case::async_call("aembedding")]
#[tokio::test]
async fn null_embedding_model(#[case] call_type: &str) {
    let rig = Rig::new();
    let call = request(call_type, None);
    let stored = deliver(&rig, "weave_otel", &call, true, &[]).await;
    assert_eq!(stored.model, "request-alias");
    let span = rig.span("litellm_request");
    assert!(attribute(&span, "llm.response.model").is_none());
    assert_eq!(
        attribute(&span, "llm.token_count.prompt"),
        Some(&Value::I64(7))
    );
    let output = text_attribute(&span, "output.value");
    assert!(output.contains(r#""model":null"#));
    assert!(output.contains(r#""data":[]"#));
    assert!(!output.contains("private-vector"));
}

#[rstest]
#[case::weave("weave_otel", Vec::new())]
#[case::excluded_arize("arize", vec!["response".to_owned()])]
#[case::excluded_phoenix("arize_phoenix", vec!["response".to_owned()])]
#[case::excluded_weave("weave_otel", vec!["response".to_owned()])]
#[tokio::test]
async fn visible_embedding_delivery(#[case] vendor: &str, #[case] excluded: Vec<String>) {
    let rig = Rig::new();
    let call = request("aembedding", Some("provider-model"));
    let stored = deliver(&rig, vendor, &call, false, &excluded).await;
    assert!(format!("{:?}", stored.response).contains("private-vector"));
    let span = rig.span("litellm_request");
    if vendor == "weave_otel" {
        let output = text_attribute(&span, "output.value");
        assert!(output.contains(r#""embedding":"private-vector""#));
    } else {
        assert_eq!(
            text_attribute(&span, "embedding.vector.0"),
            "private-vector"
        );
    }
    assert_eq!(
        text_attribute(&span, "llm.response.model"),
        "provider-model"
    );
    assert_eq!(
        attribute(&span, "llm.token_count.total"),
        Some(&Value::I64(7))
    );
}
