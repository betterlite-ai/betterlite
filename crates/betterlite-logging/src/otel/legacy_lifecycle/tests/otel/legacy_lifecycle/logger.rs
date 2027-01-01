use betterlite_config::sections::logging_privacy::Settings;
use betterlite_logging::logging_privacy::PrivacySource;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::callback_logger::hook_call::LoggingHookCall;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_logging::otel::legacy_lifecycle::lifecycle::LifecycleEvent;
use betterlite_logging::otel::legacy_lifecycle::logger::LegacyOtelLogger;
use betterlite_logging::otel::legacy_metrics::events::SemanticEventEmitter;
use betterlite_logging::otel::plumbing::events::SystemClock;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use opentelemetry::KeyValue;
use opentelemetry::logs::LoggerProvider as _;
use opentelemetry::trace::Status;
use opentelemetry_sdk::logs::{InMemoryLogExporter, SdkLoggerProvider};
use opentelemetry_sdk::trace::SpanData;

use crate::support::{
    END, PROXY, Rig, START, attribute, call, in_memory_config, instant, kwargs, text_attribute,
    with_dynamic,
};

const PAYLOAD: &str = r#"{
    "id": "chatcmpl-1",
    "trace_id": "trace-1",
    "session_id": "session-1",
    "call_type": "completion",
    "response_cost": 0.5,
    "status": "success",
    "status_fields": {"llm_api_status": "success", "guardrail_status": "not_run"},
    "total_tokens": 5,
    "prompt_tokens": 2,
    "completion_tokens": 3,
    "startTime": 1704067200.0,
    "endTime": 1704067201.5,
    "completionStartTime": 1704067200.5,
    "response_time": 1.0,
    "model": "gpt-4o",
    "model_map_information": {},
    "messages": [{"role": "user", "content": "secret request"}],
    "response": {"choices": [{"message": {"role": "assistant", "content": "private reply"}}]},
    "api_base": "https://api.openai.com",
    "metadata": {},
    "saved_cache_cost": 0.0,
    "request_tags": [],
    "model_parameters": {},
    "hidden_params": {}
}"#;

fn event(id: &str) -> LoggerEvent {
    let mut payload: StandardLoggingPayload = serde_json::from_str(PAYLOAD).expect("payload");
    id.clone_into(&mut payload.id);
    LoggerEvent {
        payload: Arc::new(payload),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(IndexMap::new()),
        stream: false,
        guardrail_snapshot: None,
    }
}

fn has_secret(span: &SpanData) -> bool {
    span.attributes
        .iter()
        .any(|attribute| format!("{:?}", attribute.value).contains("secret request"))
}

#[derive(Default)]
struct EventPrivacy(AtomicUsize);

impl PrivacySource for EventPrivacy {
    fn current(&self) -> Settings {
        Settings {
            turn_off_message_logging: self.0.fetch_add(1, Ordering::SeqCst) != 1,
            redact_user_api_key_info: false,
        }
    }
}

#[rstest::rstest]
#[case::generic(None)]
#[case::arize(Some("arize"))]
#[case::phoenix(Some("arize_phoenix"))]
#[case::weave(Some("weave_otel"))]
fn global_turn_off_redacts(#[case] callback: Option<&str>) {
    let rig = Rig::new();
    let reads = Arc::new(EventPrivacy::default());
    let logger = LegacyOtelLogger::new(
        Arc::new(rig.in_memory(callback)),
        Arc::<EventPrivacy>::clone(&reads),
    );
    assert_eq!(reads.0.load(Ordering::SeqCst), 0);
    logger.log_success_event(&event("first")).unwrap();
    assert_eq!(rig.names(), ["litellm_request"]);
    logger.log_success_event(&event("second")).unwrap();
    logger.log_failure_event(&event("third")).unwrap();
    assert_eq!(reads.0.load(Ordering::SeqCst), 3);
    let spans = rig.spans();
    assert_eq!(spans.len(), 4);
    assert_eq!(spans[2].name, "raw_gen_ai_request");
    assert!(!has_secret(&spans[0]));
    assert!(!format!("{:?}", spans[0].attributes).contains("private reply"));
    assert!(has_secret(&spans[1]));
    assert!(format!("{:?}", spans[1].attributes).contains("private reply"));
    assert!(!has_secret(&spans[3]));
    assert!(!format!("{:?}", spans[3].attributes).contains("private reply"));
}

#[rstest::rstest]
#[case::flag(r#"{"turn_off_message_logging":false}"#, "{}")]
#[case::header("{}", r#"{"headers":{"litellm-disable-message-redaction":true}}"#)]
fn global_off_blocks_capture_despite_request_opt_in(#[case] params: &str, #[case] metadata: &str) {
    let rig = Rig::new();
    let exporter = InMemoryLogExporter::default();
    let provider = SdkLoggerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let mut lifecycle = rig.in_memory(None);
    lifecycle.events = Some(SemanticEventEmitter {
        event_logger: provider.logger("privacy"),
        clock: Box::new(SystemClock),
        enable_events: true,
        semconv_latest: false,
    });
    let logger = LegacyOtelLogger::new(Arc::new(lifecycle), Arc::new(EventPrivacy::default()));
    let mut request = event("blocked");
    request.dynamic_params = Arc::new(serde_json::from_str(params).unwrap());
    request.litellm_metadata = Arc::new(serde_json::from_str(metadata).unwrap());
    logger.log_success_event(&request).unwrap();
    assert_eq!(rig.names(), ["litellm_request"]);
    let span = rig.span("litellm_request");
    assert!(!has_secret(&span));
    assert!(!format!("{:?}", span.attributes).contains("private reply"));
    let logs = exporter.get_emitted_logs().unwrap();
    assert_eq!(logs.len(), 2);
    assert!(!format!("{logs:?}").contains("secret request"));
    assert!(!format!("{logs:?}").contains("private reply"));

    logger.log_success_event(&event("visible")).unwrap();
    let visible = exporter.get_emitted_logs().unwrap();
    assert_eq!(visible.len(), 4);
    assert!(format!("{visible:?}").contains("secret request"));
    assert!(format!("{visible:?}").contains("private reply"));
}

#[rstest::rstest]
#[case::request_only(r#"{"turn_off_message_logging":true}"#, (false, false))]
#[case::global_only("{}", (true, false))]
#[case::vendor_override(r#"{"turn_off_message_logging":false}"#, (true, true))]
fn direct_arize_passthrough_redaction(#[case] params: &str, #[case] visible: (bool, bool)) {
    let details = with_dynamic(
        kwargs(
            r#"{
        "litellm_params":{"custom_llm_provider":"anthropic"},
        "additional_args":{"complete_input_dict":{"messages":[{"role":"user","content":"secret request"}]}},
        "standard_logging_object":{"call_type":"anthropic_passthrough"}
    }"#,
        ),
        params,
    );
    for (global, expected) in [(false, visible.0), (true, visible.1)] {
        let rig = Rig::new();
        let lifecycle = rig.in_memory(Some("arize"));
        let mut request = call(&details);
        request.flags.turn_off_message_logging = global;
        lifecycle.handle(&request, LifecycleEvent::Success).unwrap();
        let span = rig.span("litellm_request");
        assert!(attribute(&span, "openinference.span.kind").is_some());
        assert_eq!(has_secret(&span), expected);
        assert_eq!(rig.spans().len(), if global || !expected { 1 } else { 2 });
    }
}

#[test]
fn callback_logger_exposes_its_name_and_logging_flags() {
    let rig = Rig::new();
    let logger =
        LegacyOtelLogger::new(Arc::new(rig.in_memory(None)), Arc::new(Settings::default()));
    assert_eq!(logger.callback_name(), "opentelemetry");
    assert!(logger.message_logging());
    assert!(!logger.turn_off_message_logging());
    assert!(!logger.redacts_messages_itself());
    assert!(!logger.reads_call_details());

    let named = LegacyOtelLogger::new(
        Arc::new(rig.in_memory(Some("arize"))),
        Arc::new(Settings::default()),
    );
    assert_eq!(named.callback_name(), "arize");
    assert!(named.reads_call_details());
}

#[rstest::rstest]
#[case::embedding("embedding", LifecycleEvent::Success, true)]
#[case::image("image_generation", LifecycleEvent::Success, false)]
#[case::failure("embedding", LifecycleEvent::Failure, false)]
fn marker_without_usage_details(
    #[case] call_type: &str,
    #[case] kind: LifecycleEvent,
    #[case] has_usage: bool,
) {
    let rig = Rig::new();
    let logger = LegacyOtelLogger::new(
        Arc::new(rig.in_memory(Some("weave_otel"))),
        Arc::new(EventPrivacy::default()),
    );
    let mut request = event("stored");
    let payload = Arc::make_mut(&mut request.payload);
    call_type.clone_into(&mut payload.call_type);
    payload.response = Some(serde_json::from_str(r#"{"text":"redacted-by-litellm"}"#).unwrap());
    match kind {
        LifecycleEvent::Success => logger.log_success_event(&request).unwrap(),
        LifecycleEvent::Failure => logger.log_failure_event(&request).unwrap(),
    }
    let span = rig.span("litellm_request");
    if has_usage {
        assert_eq!(text_attribute(&span, "llm.response.model"), "gpt-4o");
        assert_eq!(
            attribute(&span, "llm.token_count.prompt"),
            Some(&opentelemetry::Value::I64(2))
        );
        assert_eq!(
            attribute(&span, "llm.token_count.total"),
            Some(&opentelemetry::Value::I64(5))
        );
        assert_eq!(
            attribute(&span, "llm.token_count.completion"),
            Some(&opentelemetry::Value::I64(3))
        );
    } else {
        assert!(attribute(&span, "llm.response.model").is_none());
        assert!(attribute(&span, "llm.token_count.total").is_none());
    }
}

fn sync_embedding(logger: &LegacyOtelLogger, id: &str, model: &str) -> LoggerEvent {
    let mut request = event(id);
    let payload = Arc::make_mut(&mut request.payload);
    payload.call_type = "embedding".to_owned();
    payload.response = Some(serde_json::from_str(r#"{"text":"redacted-by-litellm"}"#).unwrap());
    let mut details = IndexMap::from([(
        "standard_logging_object".to_owned(),
        serde_json::from_str(&serde_json::to_string(payload).unwrap()).unwrap(),
    )]);
    let mut result = serde_json::from_str(&format!(
        r#"{{"model":"{model}","data":[],"usage":{{"total_tokens":8}}}}"#
    ))
    .unwrap();
    logger
        .logging_hook(LoggingHookCall {
            kwargs: &mut details,
            result: &mut result,
            call_type: "embedding",
        })
        .unwrap();
    request
}

#[test]
fn sync_results_follow_their_call() {
    let rig = Rig::new();
    let logger = LegacyOtelLogger::new(
        Arc::new(rig.in_memory(Some("weave_otel"))),
        Arc::new(Settings {
            turn_off_message_logging: true,
            redact_user_api_key_info: false,
        }),
    );
    let first = sync_embedding(&logger, "first", "provider-a");
    let second = sync_embedding(&logger, "second", "provider-b");
    logger.log_success_event(&second).unwrap();
    logger.log_success_event(&first).unwrap();
    let spans = rig.spans();
    assert_eq!(
        text_attribute(&spans[0], "llm.response.model"),
        "provider-b"
    );
    assert_eq!(
        text_attribute(&spans[1], "llm.response.model"),
        "provider-a"
    );
}

#[rstest::rstest]
#[case::visible(false)]
#[case::redacted(true)]
#[tokio::test]
async fn excluded_embedding_privacy(#[case] redacted: bool) {
    let rig = Rig::new();
    let logger = LegacyOtelLogger::new(
        Arc::new(rig.in_memory(Some("weave_otel"))),
        Arc::new(Settings::default()),
    );
    let mut request = event("excluded");
    let payload = Arc::make_mut(&mut request.payload);
    payload.call_type = "aembedding".to_owned();
    payload.response = None;
    payload
        .model_parameters
        .insert("query".to_owned(), Json::Text("private query".to_owned()));
    let details = SuccessCall {
        call_details: IndexMap::new(),
        response: serde_json::from_str(
            r#"{"model":"provider","object":"list","data":[{"embedding":"vector-one"},{"embedding":"vector-two"}],
                "usage":{"total_tokens":8},"_hidden_params":{"extra":"hidden-value"}}"#,
        )
        .unwrap(),
        message_logging_redacted: redacted,
        upstream: None,
    };
    logger
        .async_log_success_call(Arc::new(request), Arc::new(details))
        .await
        .unwrap();
    let span = rig.span("litellm_request");
    let output = text_attribute(&span, "output.value");
    assert!(!output.contains("hidden-value"));
    assert_eq!(output.contains("vector-one"), !redacted);
    assert_eq!(output.contains("vector-two"), !redacted);
    assert_eq!(output.contains(r#""data":"#), !redacted);
    assert_eq!(
        format!("{:?}", span.attributes).contains("private query"),
        !redacted
    );
}

#[test]
fn callback_logger_success_event_writes_primary_and_raw_spans() {
    let rig = Rig::new();
    let logger =
        LegacyOtelLogger::new(Arc::new(rig.in_memory(None)), Arc::new(Settings::default()));
    logger.log_success_event(&event("call-1")).expect("success");
    assert_eq!(rig.names(), vec!["litellm_request", "raw_gen_ai_request"]);
    let primary = rig.span("litellm_request");
    assert_eq!(primary.status, Status::Ok);
    assert_eq!(primary.start_time, instant(START));
    assert_eq!(primary.end_time, instant(END));
}

#[test]
fn callback_logger_failure_event_writes_error_span() {
    let rig = Rig::new();
    let logger =
        LegacyOtelLogger::new(Arc::new(rig.in_memory(None)), Arc::new(Settings::default()));
    let mut request = event("call-1");
    Arc::make_mut(&mut request.payload).response = None;
    logger.log_failure_event(&request).expect("failure");
    let spans = rig.spans();
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].name, "litellm_request");
    assert!(matches!(spans[0].status, Status::Error { .. }));
    assert!(spans[0].events.is_empty());
}

#[rstest::rstest]
#[case::recorded(r#"{"error_class":"ProviderError","error_message":"request failed","traceback":"provider stack"}"#, "ProviderError", "request failed", "provider stack")]
#[case::absent_fields("{}", "", "", ": \n")]
#[case::null_fields(
    r#"{"error_class":null,"error_message":null,"traceback":null}"#,
    "",
    "",
    ": \n"
)]
fn callback_logger_failure_records_exception_event(
    #[case] information: &str,
    #[case] type_name: &str,
    #[case] message: &str,
    #[case] stacktrace: &str,
) {
    let rig = Rig::new();
    let logger =
        LegacyOtelLogger::new(Arc::new(rig.in_memory(None)), Arc::new(Settings::default()));
    let mut request = event("failed-call");
    Arc::make_mut(&mut request.payload).error_information =
        Some(serde_json::from_str(information).expect("error information"));

    logger.log_failure_event(&request).expect("failure");

    let span = rig.span("litellm_request");
    assert!(matches!(span.status, Status::Error { .. }));
    assert_eq!(span.events.len(), 1);
    let exception = &span.events[0];
    assert_eq!(exception.name, "exception");
    assert_eq!(
        exception.attributes,
        vec![
            KeyValue::new("exception.type", type_name.to_owned()),
            KeyValue::new("exception.message", message.to_owned()),
            KeyValue::new("exception.stacktrace", stacktrace.to_owned()),
            KeyValue::new("exception.escaped", "False"),
        ]
    );
}

#[test]
fn callback_logger_preserves_generation_and_proxy_metadata() {
    let rig = Rig::new();
    let lifecycle = rig.in_memory(None);
    let proxy = rig.parent(&lifecycle, PROXY);
    let logger = LegacyOtelLogger::new(Arc::new(lifecycle), Arc::new(Settings::default()));
    let mut request = event("metadata-call");
    request.litellm_metadata = Arc::new(
        serde_json::from_str(&format!(
            r#"{{"generation_name":"custom-generation","litellm_parent_otel_span":"00-{}-{}-01"}}"#,
            proxy.context.trace_id(),
            proxy.context.span_id()
        ))
        .expect("request metadata"),
    );
    let payload = Arc::make_mut(&mut request.payload);
    payload.metadata.user_api_key_team_id = Some("team-1".to_owned());
    payload.metadata.user_api_key_team_alias = Some("team-alias".to_owned());

    logger.log_success_event(&request).expect("success");

    let named: Vec<SpanData> = rig
        .spans()
        .into_iter()
        .filter(|span| span.name == "custom-generation")
        .collect();
    assert_eq!(named.len(), 2, "both the primary and raw span use the name");
    assert_eq!(named[0].parent_span_id, proxy.context.span_id());
    assert_eq!(named[1].parent_span_id, named[0].span_context.span_id());
    let closed_proxy = rig.span(PROXY);
    assert_eq!(closed_proxy.status, Status::Ok);
    assert_eq!(
        text_attribute(&closed_proxy, "metadata.user_api_key_team_id"),
        "team-1"
    );
    assert_eq!(
        text_attribute(&closed_proxy, "metadata.user_api_key_team_alias"),
        "team-alias"
    );
}

#[tokio::test]
async fn callback_logger_async_events_use_the_lifecycle_handlers() {
    let rig = Rig::new();
    let logger =
        LegacyOtelLogger::new(Arc::new(rig.in_memory(None)), Arc::new(Settings::default()));
    logger
        .async_log_success_event(Arc::new(event("call-1")))
        .await
        .expect("async success");
    logger
        .async_log_failure_event(Arc::new(event("call-2")))
        .await
        .expect("async failure");
    assert_eq!(rig.names().len(), 3);
}

#[test]
fn callback_logger_sync_success_dedupes_repeat() {
    let rig = Rig::new();
    let logger =
        LegacyOtelLogger::new(Arc::new(rig.in_memory(None)), Arc::new(Settings::default()));
    let request = event("call-1");
    logger.log_success_event(&request).expect("first");
    logger.log_success_event(&request).expect("repeat");
    assert_eq!(rig.names().len(), 2);
}

#[test]
fn callback_logger_sync_failure_dedupes_repeat() {
    let rig = Rig::new();
    let logger =
        LegacyOtelLogger::new(Arc::new(rig.in_memory(None)), Arc::new(Settings::default()));
    let request = event("call-1");
    logger.log_failure_event(&request).expect("first");
    logger.log_failure_event(&request).expect("repeat");
    assert_eq!(rig.names(), vec!["litellm_request"]);
}

fn success_redacts(value: Json) {
    let rig = Rig::new();
    let logger =
        LegacyOtelLogger::new(Arc::new(rig.in_memory(None)), Arc::new(Settings::default()));
    let mut request = event("call-redacted");
    request.dynamic_params = Arc::new(Json::Object(IndexMap::from([(
        "turn_off_message_logging".to_owned(),
        value,
    )])));
    logger.log_success_event(&request).expect("success");
    assert!(!has_secret(&rig.span("litellm_request")));
}

#[test]
fn callback_logger_bool_turn_off_redacts_span_content() {
    let rig = Rig::new();
    let logger =
        LegacyOtelLogger::new(Arc::new(rig.in_memory(None)), Arc::new(Settings::default()));
    logger
        .log_success_event(&event("call-visible"))
        .expect("success");
    assert!(has_secret(&rig.span("litellm_request")));
    success_redacts(Json::Bool(true));
}

#[rstest::rstest]
#[case::streaming(true, "True")]
#[case::non_streaming(false, "False")]
fn callback_logger_preserves_request_attributes(#[case] stream: bool, #[case] expected: &str) {
    let rig = Rig::new();
    let logger =
        LegacyOtelLogger::new(Arc::new(rig.in_memory(None)), Arc::new(Settings::default()));
    let mut request = event("request-attributes");
    request.stream = stream;
    let payload = Arc::make_mut(&mut request.payload);
    payload.custom_llm_provider = Some("openai".to_owned());
    payload.model_parameters = serde_json::from_str(
        r#"{"max_tokens":128,"temperature":0.5,"top_p":0.75,"user":"user-1","stream":null}"#,
    )
    .expect("model parameters");

    logger.log_success_event(&request).expect("success");

    let primary = rig.span("litellm_request");
    assert_eq!(text_attribute(&primary, "gen_ai.system"), "openai");
    assert_eq!(text_attribute(&primary, "llm.is_streaming"), expected);
    assert_eq!(
        attribute(&primary, "gen_ai.request.max_tokens"),
        Some(&opentelemetry::Value::I64(128))
    );
    assert_eq!(
        attribute(&primary, "gen_ai.request.temperature"),
        Some(&opentelemetry::Value::F64(0.5))
    );
    assert_eq!(
        attribute(&primary, "gen_ai.request.top_p"),
        Some(&opentelemetry::Value::F64(0.75))
    );
    assert_eq!(text_attribute(&primary, "llm.user"), "user-1");
}

#[test]
fn callback_logger_preserves_semconv_provider() {
    use betterlite_logging::otel::vocabulary::semconv::OTELSemconvCategory;

    let rig = Rig::new();
    let mut config = in_memory_config();
    config
        .semconv_stability_opt_in
        .insert(OTELSemconvCategory::GenAiLatestExperimental);
    let logger = LegacyOtelLogger::new(
        Arc::new(rig.with_options(config, None, None, false)),
        Arc::new(Settings::default()),
    );
    let mut request = event("semconv-provider");
    request.stream = true;
    Arc::make_mut(&mut request.payload).custom_llm_provider = Some("openai".to_owned());

    logger.log_success_event(&request).expect("success");

    let spans = rig.spans();
    assert_eq!(spans.len(), 1);
    assert_eq!(text_attribute(&spans[0], "gen_ai.provider.name"), "openai");
    assert_eq!(
        attribute(&spans[0], "gen_ai.request.stream"),
        Some(&opentelemetry::Value::Bool(true))
    );
}
