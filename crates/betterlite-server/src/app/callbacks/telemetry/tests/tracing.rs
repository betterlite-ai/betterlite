use super::super::request::{Capture, Observed, TelemetryInputs};
use super::{REMOTE, TRACE};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_logging::registry::phases::CallbackPhase;
use betterlite_models::decisions::Json;
use betterlite_models::key_digest::hashing::hash_token;
use futures_util::stream;
use http_body::Body as _;
use opentelemetry::{
    Context,
    trace::{TraceContextExt as _, Tracer as _, TracerProvider as _},
};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::poll_fn;
use std::pin::Pin;
use std::str;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::OnceCell;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::otel::logger_runtime::types::CallbackHooks;
use opentelemetry::trace::{SpanKind, Status};
use opentelemetry_sdk::trace::SpanData;
use rstest::rstest;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::app;
use crate::app::callbacks::telemetry;
use crate::app::callbacks::tenant_destinations::tests::support::{RecordingSinks, lock};
use crate::routes::tests::executor_and_shared;
use crate::server::application;
use crate::state::ServerState;

const CHAT: &str = r#"{"model":"tracing-chat","messages":[{"role":"user","content":"greet me"}]}"#;
const REPLY: &str = r#"{"id":"chatcmpl-a","created":101,"object":"chat.completion","model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#;
const ENDPOINT: &str = "http://127.0.0.1:1";
const LANGFUSE: &str = "http://127.0.0.1:1/api/public/otel";

struct Boot {
    router: Router,
    state: Arc<ServerState>,
    sinks: Arc<RecordingSinks>,
}

async fn launch(model: &str, upstream: &str, callback: &str, capture: &str, record: bool) -> Boot {
    let mut environment = BTreeMap::from([
        ("LITELLM_OTEL_V2".to_owned(), "true".to_owned()),
        ("LANGFUSE_HOST".to_owned(), ENDPOINT.to_owned()),
        ("LANGFUSE_PUBLIC_KEY".to_owned(), "pk-test".to_owned()),
        ("LANGFUSE_SECRET_KEY".to_owned(), "sk-test".to_owned()),
    ]);
    let master = if callback.is_empty() {
        environment.insert("OTEL_EXPORTER".to_owned(), "otlp_http".to_owned());
        environment.insert("OTEL_ENDPOINT".to_owned(), ENDPOINT.to_owned());
        ""
    } else {
        "general_settings:\n  master_key: sk-master\n"
    };
    let yaml = format!(
        "model_list:\n  - model_name: tracing-chat\n    litellm_params:\n      model: {model}\n      api_key: sk-test\n      api_base: http://{upstream}/v1\n{master}litellm_settings:\n  callbacks: [{callback}]\ncallback_settings:\n  otel:\n    exporter: otlp_http\n    endpoint: {ENDPOINT}\n    capture_message_content: {capture}\n"
    );
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&yaml)
    .unwrap();
    let (chat, mut shared) = executor_and_shared(&config, environment, None);
    let sinks = RecordingSinks::new();
    if record {
        shared.trace_exporters = Some(sinks.factories());
    }
    let tasks = TaskTracker::new();
    let (router, state) = temp_env::async_with_vars(
        [("LITELLM_OTEL_V2", Some("true"))],
        application(&config, chat, Arc::new(shared), &tasks),
    )
    .await
    .unwrap();
    app::start(&state).await.unwrap();
    telemetry::start(&state);
    verify_logger(&state, callback, capture);
    Boot {
        router,
        state,
        sinks,
    }
}

fn verify_logger(state: &ServerState, callback: &str, capture: &str) {
    let runtime = state.callback_loggers.runtime.as_ref().unwrap();
    let loggers = lock(&runtime.loggers);
    let [selected] = loggers.as_slice() else {
        panic!("expected only the catalog logger")
    };
    let catalog = state.callback_loggers.catalog.in_memory_loggers();
    assert_eq!(
        catalog
            .iter()
            .any(|logger| Arc::ptr_eq(&selected.callback, logger)),
        !callback.is_empty()
    );
    let registry = state.shared.callbacks.read().unwrap();
    assert!(CallbackPhase::ALL.iter().all(|phase| {
        registry
            .loggers(*phase)
            .iter()
            .filter(|logger| Arc::ptr_eq(&selected.callback, logger))
            .count()
            == 1
    }));
    drop(registry);
    assert_eq!(
        matches!(&selected.hooks, Some(CallbackHooks::LangfuseContent(_))),
        callback == "langfuse_otel" && capture == "SPAN_AND_EVENT"
    );
}
impl Boot {
    async fn request(&self, path: &str, body: &'static str, authenticated: bool) -> Response {
        let mut builder = Request::post(path)
            .header("content-type", "application/json")
            .header("traceparent", REMOTE);
        if authenticated {
            builder = builder.header("authorization", "Bearer sk-master");
        }
        self.router
            .clone()
            .oneshot(builder.body(Body::from(body)).unwrap())
            .await
            .unwrap()
    }
    fn spans(&self, endpoint: &str) -> Vec<SpanData> {
        let runtime = self.state.callback_loggers.runtime.as_ref().unwrap();
        let provider = lock(&runtime.published).clone().unwrap();
        provider.force_flush().unwrap();
        self.sinks.spans(endpoint)
    }
}

fn root(spans: &[SpanData]) -> &SpanData {
    let servers: Vec<_> = spans
        .iter()
        .filter(|span| span.span_kind == SpanKind::Server)
        .collect();
    let [server] = servers.as_slice() else {
        panic!("expected one server span, got {servers:?}")
    };
    assert_eq!(server.span_context.trace_id().to_string(), TRACE);
    assert_eq!(server.parent_span_id.to_string(), "1234567890123456");
    server
}

#[rstest]
#[case::configured("otel")]
#[case::fallback_without_master_key("")]
#[tokio::test]
async fn remote_chat_span_graph(#[case] callback: &str) {
    let provider = serve(
        reply("200 OK", &[("Content-Type", "application/json")], REPLY),
        Duration::ZERO,
    )
    .unwrap();
    let boot = launch(
        "openai/gpt-4o",
        &provider.address.to_string(),
        callback,
        "NO_CONTENT",
        true,
    )
    .await;
    let response = boot.request("/v1/chat/completions", CHAT, true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(str::from_utf8(&text).unwrap().contains("hello"));
    assert!(
        provider
            .finish()
            .unwrap()
            .line
            .contains("/chat/completions")
    );
    let spans = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let finished = boot.spans(ENDPOINT);
            if finished
                .iter()
                .any(|span| span.span_kind == SpanKind::Client)
            {
                break finished;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let server = root(&spans);
    if callback.is_empty() {
        let digest = hash_token("sk-master");
        assert!(
            server
                .attributes
                .iter()
                .any(|entry| entry.key.as_str() == "litellm.api_key.hash"
                    && entry.value.to_string() == digest)
        );
        assert!(!format!("{spans:?}").contains("sk-master"));
    }
    let children: Vec<_> = spans
        .iter()
        .filter(|span| span.span_kind == SpanKind::Client)
        .collect();
    let [llm] = children.as_slice() else {
        panic!("expected one client span, got {spans:?}")
    };
    let auth = spans.iter().find(|span| span.name == "auth").unwrap();
    let trace = server.span_context.trace_id();
    let parent = server.span_context.span_id();
    assert_eq!(auth.span_context.trace_id(), trace);
    assert_eq!(auth.parent_span_id, parent);
    assert_eq!(llm.span_context.trace_id(), trace);
    assert_eq!(llm.parent_span_id, parent);
    assert!(auth.end_time <= llm.start_time);
    assert!(
        server
            .attributes
            .iter()
            .any(|entry| entry.key.as_str() == "gen_ai.request.model"
                && entry.value.to_string() == "tracing-chat")
    );
}

#[rstest]
#[case::missing_key(false, CHAT, StatusCode::UNAUTHORIZED)]
#[case::malformed(true, "{", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn rejected_before_provider(
    #[case] authorized: bool,
    #[case] body: &'static str,
    #[case] status: StatusCode,
) {
    let boot = launch("openai/gpt-4o", "127.0.0.1:1", "otel", "NO_CONTENT", true).await;
    let response = boot.request("/v1/chat/completions", body, authorized).await;
    assert_eq!(response.status(), status);
    let _body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let spans = boot.spans(ENDPOINT);
    assert!(!spans.iter().any(|span| span.span_kind == SpanKind::Client));
    assert!(matches!(root(&spans).status, Status::Error { .. }));
}

#[tokio::test]
async fn failed_export_keeps_success() {
    let provider = serve(
        reply("200 OK", &[("Content-Type", "application/json")], REPLY),
        Duration::ZERO,
    )
    .unwrap();
    let boot = launch(
        "openai/gpt-4o",
        &provider.address.to_string(),
        "otel",
        "NO_CONTENT",
        false,
    )
    .await;
    let response = boot.request("/v1/chat/completions", CHAT, true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(str::from_utf8(&text).unwrap().contains("hello"));
    provider.finish().unwrap();
    let runtime = boot.state.callback_loggers.runtime.as_ref().unwrap();
    let _delivery = lock(&runtime.published).clone().unwrap().force_flush();
}
const MESSAGE_START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_trace\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-haiku-4-5-20251001\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":2,\"output_tokens\":0}}}\n\n";
const MESSAGE_TAIL: &str = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\nevent: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
const REQUEST_BODY: &str = "{\"model\":\"tracing-chat\",\"max_tokens\":16,\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}],\"stream\":true}";

#[rstest]
#[case::assembled(MESSAGE_START, "SPAN_AND_EVENT", true)]
#[case::no_start("", "SPAN_AND_EVENT", false)]
#[case::disabled(MESSAGE_START, "NO_CONTENT", false)]
#[tokio::test]
async fn messages_stream_root_output(
    #[case] start: &str,
    #[case] capture: &str,
    #[case] expected: bool,
) {
    let events = format!("{start}{MESSAGE_TAIL}");
    let provider = serve(
        reply("200 OK", &[("Content-Type", "text/event-stream")], &events),
        Duration::ZERO,
    )
    .unwrap();
    let boot = launch(
        "anthropic/claude-haiku-4-5-20251001",
        &provider.address.to_string(),
        "langfuse_otel",
        capture,
        true,
    )
    .await;
    let response = boot.request("/v1/messages", REQUEST_BODY, true).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        !boot
            .spans(LANGFUSE)
            .iter()
            .any(|span| span.span_kind == SpanKind::Server)
    );
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(str::from_utf8(&bytes).unwrap().contains("hello"));
    assert!(provider.finish().unwrap().line.contains("/messages"));
    let spans = boot.spans(LANGFUSE);
    let server = root(&spans);
    let output = server
        .attributes
        .iter()
        .find(|kv| kv.key.as_str() == "langfuse.observation.output");
    assert_eq!(output.is_some(), expected);
    if let Some(value) = output {
        let messages: Vec<BTreeMap<String, Json>> =
            serde_json::from_str(&value.value.to_string()).unwrap();
        let [message] = messages.as_slice() else {
            panic!("expected one assistant message")
        };
        assert_eq!(
            message.get("role"),
            Some(&Json::Text("assistant".to_owned()))
        );
        assert_eq!(
            message.get("content"),
            Some(&Json::Text("hello".to_owned()))
        );
        assert!(
            server
                .attributes
                .iter()
                .any(|entry| entry.key.as_str() == "langfuse.observation.input")
        );
    }
}

#[rstest]
#[case::full(false)]
#[case::stream(true)]
#[tokio::test]
async fn langfuse_chat_io(#[case] streaming: bool) {
    let chunks = concat!(
        "data: {\"id\":\"chatcmpl-a\",\"created\":101,\"model\":\"gpt-4o\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-a\",\"created\":101,\"model\":\"gpt-4o\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (kind, answer, body) = if streaming {
        (
            "text/event-stream",
            chunks,
            r#"{"model":"tracing-chat","messages":[{"role":"user","content":"greet me"}],"stream":true}"#,
        )
    } else {
        ("application/json", REPLY, CHAT)
    };
    let provider = serve(
        reply("200 OK", &[("Content-Type", kind)], answer),
        Duration::ZERO,
    )
    .unwrap();
    let boot = launch(
        "openai/gpt-4o",
        &provider.address.to_string(),
        "langfuse_otel",
        "SPAN_AND_EVENT",
        true,
    )
    .await;
    let response = boot.request("/v1/chat/completions", body, true).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert!(str::from_utf8(&bytes).unwrap().contains("hello"));
    provider.finish().unwrap();
    let spans = boot.spans(LANGFUSE);
    let server = root(&spans);
    let attribute = |key: &str| {
        server
            .attributes
            .iter()
            .find(|entry| entry.key.as_str() == key)
            .unwrap_or_else(|| panic!("missing {key} on the server span"))
            .value
            .to_string()
    };
    assert!(attribute("langfuse.observation.input").contains("greet me"));
    assert!(attribute("langfuse.observation.output").contains("hello"));
    assert_eq!(attribute("gen_ai.request.model"), "tracing-chat");
    let auth = spans.iter().find(|span| span.name == "auth").unwrap();
    assert_eq!(auth.parent_span_id, server.span_context.span_id());
}

#[tokio::test]
async fn startup_rejects_bad_runtime() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("")
    .unwrap();
    let environment = BTreeMap::from([("OTEL_ATTRIBUTE_COUNT_LIMIT".to_owned(), "-1".to_owned())]);
    let (chat, shared) = executor_and_shared(&config, environment, None);
    let Err(error) = application(&config, chat, Arc::new(shared), &TaskTracker::new()).await else {
        panic!("bad limit must stop startup")
    };
    assert!(error.to_string().contains("OTEL_ATTRIBUTE_COUNT_LIMIT"));
}

#[tokio::test]
async fn observer_preserves_body() {
    let slot = Arc::new(OnceCell::new());
    let json = r#"{"messages":[]}"#;
    let mut body = Observed::wrap(Body::from(json), Capture::Request(Arc::clone(&slot)));
    assert_eq!(body.size_hint().exact(), u64::try_from(json.len()).ok());
    assert!(!body.is_end_stream());
    let frame = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frame.into_data().unwrap(), json);
    assert!(body.is_end_stream());
    assert!(slot.get().unwrap().contains_key("messages"));
}

#[rstest]
#[case::exact(0, true)]
#[case::above(1, false)]
#[tokio::test]
async fn capture_budget(#[case] extra: usize, #[case] captured: bool) {
    let limit = ApiLimits::default().max_json_bytes;
    let mut bytes = br#"{"messages":[]}"#.to_vec();
    bytes.resize(limit.saturating_add(extra), b' ');
    let size = bytes.len();
    let slot = Arc::new(OnceCell::new());
    let body = Body::from_stream(stream::iter([Ok::<_, Infallible>(bytes)]));
    let observed = Body::new(Observed::wrap(body, Capture::Request(Arc::clone(&slot))));
    let relayed = to_bytes(observed, usize::MAX).await.unwrap();
    assert_eq!(relayed.len(), size);
    assert_eq!(slot.get().is_some(), captured);
}

#[tokio::test]
async fn capture_only_on_inference() {
    let boot = launch(
        "openai/gpt-4o",
        "127.0.0.1:1",
        "langfuse_otel",
        "SPAN_AND_EVENT",
        true,
    )
    .await;
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(InMemorySpanExporter::default())
        .build();
    let context = Context::current_with_span(provider.tracer("test").start("request"));
    let active = TelemetryInputs {
        server: &boot.state,
        context,
    };
    assert!(active.content("/v1/models").is_none());
    assert!(active.content("/v1/messages").is_some());
    let no_root = TelemetryInputs {
        server: &boot.state,
        context: Context::new(),
    };
    assert!(no_root.content("/v1/messages").is_none());
}
