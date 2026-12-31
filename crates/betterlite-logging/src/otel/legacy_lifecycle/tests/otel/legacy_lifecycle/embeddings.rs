use std::sync::{Arc, RwLock};
use std::time::Duration;

use betterlite_config::sections::logging_privacy::Settings;
use betterlite_error::normalize::Normalizer;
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

fn request(prefer_async_handlers: bool) -> SuccessRequest {
    let response = serde_json::from_str(
        r#"{"model":"provider-model","object":"list",
            "data":[{"index":0,"object":"embedding","embedding":"private-vector"}],
            "usage":{"prompt_tokens":7,"total_tokens":7,"prompt_tokens_details":{"cached_tokens":2}}}"#,
    ).unwrap();
    SuccessRequest {
        result: SuccessResult::Embeddings(response),
        start_time: None,
        end_time: None,
        cache_hit: None,
        prefer_async_handlers,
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
    if call_type == "aembedding" {
        // The individual response and the combined billing totals can differ.
        state.model_call_details.insert(
            "combined_usage_object".to_owned(),
            serde_json::from_str(r#"{"prompt_tokens":19,"total_tokens":19}"#).unwrap(),
        );
    }
    state
}

async fn deliver(rig: &Rig, vendor: &str, call_type: &str, turn_off: bool) -> Json {
    let privacy = Settings {
        turn_off_message_logging: turn_off,
        redact_user_api_key_info: false,
    };
    let redactor = Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap());
    let mut context = CorrelationContext::default();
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
        excluded_fields: &[],
        known_callback: &|_| false,
        privacy,
        cost: None,
    };
    let call = request(call_type == "aembedding");
    Box::pin(dispatch_success_handlers(
        &handler,
        &mut state,
        &mut context,
        &call,
    ))
    .await;
    standard_logging_object(&state)
        .unwrap()
        .unwrap()
        .response
        .unwrap()
}

#[rstest]
#[case::arize("arize", "aembedding", "provider-model")]
#[case::phoenix("arize_phoenix", "aembedding", "provider-model")]
#[case::weave("weave_otel", "aembedding", "provider-model")]
#[case::sync_arize("arize", "embedding", "request-alias")]
#[case::sync_weave("weave_otel", "embedding", "request-alias")]
#[tokio::test]
async fn redacted_embedding_delivery(
    #[case] vendor: &str,
    #[case] call_type: &str,
    #[case] expected_model: &str,
) {
    let rig = Rig::new();
    let stored = deliver(&rig, vendor, call_type, true).await;
    assert_eq!(
        stored,
        serde_json::from_str::<Json>(r#"{"text":"redacted-by-litellm"}"#).unwrap()
    );
    assert_eq!(rig.names(), ["litellm_request"]);
    let span = rig.span("litellm_request");
    assert_eq!(text_attribute(&span, "llm.response.model"), expected_model);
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
    if vendor == "weave_otel" {
        let output = text_attribute(&span, "output.value");
        assert!(output.contains(r#""data":[]"#));
        assert!(output.contains(r#""object":"list""#));
    }
}

#[tokio::test]
async fn visible_embedding_delivery() {
    let rig = Rig::new();
    let stored = deliver(&rig, "weave_otel", "aembedding", false).await;
    assert!(format!("{stored:?}").contains("private-vector"));
    let span = rig.span("litellm_request");
    assert!(text_attribute(&span, "output.value").contains("private-vector"));
    assert_eq!(
        text_attribute(&span, "llm.response.model"),
        "provider-model"
    );
}
