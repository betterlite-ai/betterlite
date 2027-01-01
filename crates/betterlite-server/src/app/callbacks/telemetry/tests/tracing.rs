use super::super::auth::RequestState;
use super::super::request::{capture_bytes, mount};
use betterlite_core::routes::CallType;

use self::Recording::{Enabled, Unreachable};
use self::mask::Mask;
use super::super::boundary::Source;
use super::{REMOTE, TRACE};
use crate::proxy_logging::state::callbacks::{self, add_proxy_callbacks};
use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_logging::registry::phases::CallbackPhase;
use betterlite_models::decisions::Json;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_openai::openai_base_config::Object as JsonMap;
use futures_util::FutureExt as _;
use http_body::Body as _;
use opentelemetry::context::FutureExt as _;
use opentelemetry::{
    Context,
    trace::{TraceContextExt as _, Tracer as _, TracerProvider as _},
};
use opentelemetry::{global, trace::Span as _};
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::trace::SpanExporter;
use std::collections::BTreeMap;
use std::future::pending;
use std::future::poll_fn;
use std::pin::Pin;
use std::str;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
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

const MODEL: &str = "openai/gpt-4o";
const CHAT: &str = r#"{"model":"tracing-chat","messages":[{"role":"user","content":"greet me"}]}"#;
const REPLY: &str = r#"{"id":"chatcmpl-a","created":101,"object":"chat.completion","model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}}"#;
const ENDPOINT: &str = "http://127.0.0.1:1";
const LANGFUSE: &str = "http://127.0.0.1:1/api/public/otel";

mod denial;
mod mask;
mod queued;
mod shutdown;

struct Boot {
    router: Router,
    state: Arc<ServerState>,
    sinks: Arc<RecordingSinks>,
}

#[derive(Clone, Copy, Debug)]
enum Recording {
    Enabled,
    Unreachable,
    ExcludeChat,
    WithMaster,
    SuccessOnly,
    WithResolver,
}

fn settings(
    model: &str,
    upstream: &str,
    callback: &str,
    capture: &str,
    recording: Recording,
) -> (Config, BTreeMap<String, String>) {
    let mut environment = BTreeMap::from([
        ("LITELLM_OTEL_V2".to_owned(), "true".to_owned()),
        ("LANGFUSE_HOST".to_owned(), ENDPOINT.to_owned()),
        ("LANGFUSE_PUBLIC_KEY".to_owned(), "pk-test".to_owned()),
        ("LANGFUSE_SECRET_KEY".to_owned(), "sk-test".to_owned()),
    ]);
    if callback.is_empty() {
        environment.insert("OTEL_EXPORTER".to_owned(), "otlp_http".to_owned());
        environment.insert("OTEL_ENDPOINT".to_owned(), ENDPOINT.to_owned());
    }
    let list = if matches!(recording, Recording::SuccessOnly) {
        "success_callback"
    } else {
        "callbacks"
    };
    let master = if matches!(recording, Recording::WithResolver) {
        "general_settings:\n  master_key: sk-master\n  database_url: postgresql://127.0.0.1:1/test\n"
    } else if callback.is_empty() && !matches!(recording, Recording::WithMaster) {
        ""
    } else {
        "general_settings:\n  master_key: sk-master\n"
    };
    let yaml = format!(
        "model_list:\n  - model_name: tracing-chat\n    litellm_params:\n      model: {model}\n      api_key: sk-test\n      api_base: http://{upstream}/v1\n{master}litellm_settings:\n  {list}: [{callback}]\ncallback_settings:\n  otel:\n    exporter: otlp_http\n    endpoint: {ENDPOINT}\n    capture_message_content: {capture}\n"
    );
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&yaml)
    .unwrap();
    (config, environment)
}

async fn launch(
    model: &str,
    upstream: &str,
    callback: &str,
    capture: &str,
    recording: Recording,
) -> Boot {
    let (config, environment) = settings(model, upstream, callback, capture, recording);
    let (chat, mut shared) = executor_and_shared(&config, environment, None);
    let sinks = RecordingSinks::new();
    if !matches!(recording, Unreachable) {
        shared.trace_exporters = Some(sinks.factories());
    }
    let tasks = TaskTracker::new();
    let (router, state) = temp_env::async_with_vars(
        [
            ("LITELLM_OTEL_V2", Some("true")),
            (
                "OTEL_PYTHON_FASTAPI_EXCLUDED_URLS",
                matches!(recording, Recording::ExcludeChat).then_some("^/v1/chat/completions$"),
            ),
        ],
        application(&config, chat, Arc::new(shared), &tasks),
    )
    .await
    .unwrap();
    app::start(&state).await.unwrap();
    telemetry::published::start(&state);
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
        MODEL,
        &provider.address.to_string(),
        callback,
        "NO_CONTENT",
        Enabled,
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
    let identity = if callback.is_empty() {
        hash_token("sk-master")
    } else {
        "litellm_proxy_master_key".to_owned()
    };
    assert!(
        server
            .attributes
            .iter()
            .any(|entry| entry.key.as_str() == "litellm.api_key.hash"
                && entry.value.to_string() == identity)
    );
    assert!(!format!("{spans:?}").contains("sk-master"));
    let children: Vec<_> = spans
        .iter()
        .filter(|span| span.span_kind == SpanKind::Client)
        .collect();
    let [llm] = children.as_slice() else {
        panic!("expected one client span, got {spans:?}")
    };
    let auth = spans
        .iter()
        .find(|span| span.name == "auth /v1/chat/completions")
        .unwrap();
    let trace = server.span_context.trace_id();
    let parent = server.span_context.span_id();
    assert_eq!(auth.span_context.trace_id(), trace);
    assert_eq!(auth.parent_span_id, parent);
    assert_eq!(llm.span_context.trace_id(), trace);
    if callback.is_empty() {
        assert!(
            llm.attributes
                .iter()
                .any(|entry| entry.key.as_str() == "litellm.api_key.hash"
                    && entry.value.to_string() == hash_token("sk-master"))
        );
    }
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

#[derive(Clone, Copy, Debug)]
enum Credential {
    Missing,
    Present,
    Transformed,
}

#[rstest]
#[case::fallback_deferred(Credential::Missing, "{", StatusCode::BAD_REQUEST, "")]
#[case::fallback_missing(Credential::Missing, CHAT, StatusCode::UNAUTHORIZED, "")]
#[case::fallback_transformed(Credential::Transformed, CHAT, StatusCode::FORBIDDEN, "")]
#[case::missing_key(Credential::Missing, CHAT, StatusCode::UNAUTHORIZED, "otel")]
#[case::transformed(Credential::Transformed, CHAT, StatusCode::FORBIDDEN, "otel")]
#[case::malformed(Credential::Present, "{", StatusCode::BAD_REQUEST, "otel")]
#[case::deferred(Credential::Missing, "{", StatusCode::BAD_REQUEST, "otel")]
#[case::deferred_after_hook(Credential::Transformed, "{", StatusCode::BAD_REQUEST, "otel")]
#[case::wrapped_deferred(Credential::Missing, "{", StatusCode::BAD_REQUEST, "langfuse_otel")]
#[case::wrapped_missing(Credential::Missing, CHAT, StatusCode::UNAUTHORIZED, "langfuse_otel")]
#[case::wrapped_malformed(Credential::Present, "{", StatusCode::BAD_REQUEST, "langfuse_otel")]
#[case::wrapped_transformed(Credential::Transformed, CHAT, StatusCode::FORBIDDEN, "langfuse_otel")]
#[tokio::test]
async fn rejected_before_provider(
    #[case] key: Credential,
    #[case] body: &'static str,
    #[case] status: StatusCode,
    #[case] callback: &str,
) {
    let authorized = matches!(key, Credential::Present);
    let boot = launch(
        MODEL,
        "127.0.0.1:1",
        callback,
        "NO_CONTENT",
        Recording::WithMaster,
    )
    .await;
    if matches!(key, Credential::Transformed) {
        add_proxy_callbacks(
            &boot.state.shared.proxy_logging,
            Arc::new(Source(Arc::new(Mask))),
        );
    }
    let response = boot.request("/v1/chat/completions", body, authorized).await;
    assert_eq!(response.status(), status);
    let _body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let spans = boot.spans(if callback == "langfuse_otel" {
        LANGFUSE
    } else {
        ENDPOINT
    });
    assert!(!spans.iter().any(|span| span.span_kind == SpanKind::Client));
    let server = root(&spans);
    let original = if authorized || callback.is_empty() {
        "ProxyException"
    } else {
        "Exception"
    };
    assert_rejection(server, "ProxyException", original, status);
    let auth = spans
        .iter()
        .find(|span| span.name == "auth /v1/chat/completions")
        .unwrap();
    if authorized {
        assert!(!matches!(auth.status, Status::Error { .. }));
        assert!(!auth.events.iter().any(|event| event.name == "exception"));
    } else {
        assert_rejection(auth, "ProxyException", "ProxyException", status);
        assert!(auth.end_time <= server.end_time);
    }
}

fn assert_rejection(span: &SpanData, class: &str, event_class: &str, status: StatusCode) {
    assert!(matches!(span.status, Status::Error { .. }));
    let mut exceptions = span.events.iter().filter(|event| event.name == "exception");
    let event = exceptions.next().unwrap();
    assert!(exceptions.next().is_none());
    assert!(event.attributes.iter().any(|entry| {
        entry.key.as_str() == "exception.type" && entry.value.to_string() == event_class
    }));
    assert!(event.attributes.iter().any(|entry| {
        entry.key.as_str() == "exception.message" && entry.value.to_string() == "request rejected"
    }));
    let values = |name: &str| {
        span.attributes
            .iter()
            .filter(|entry| entry.key.as_str() == name)
            .map(|entry| entry.value.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(values("error.type"), [class]);
    assert_eq!(values("error.message"), ["request rejected"]);
    assert_eq!(values("litellm.provider.error.code"), [status.as_str()]);
}

#[tokio::test]
async fn failed_export_keeps_success() {
    let provider = serve(
        reply("200 OK", &[("Content-Type", "application/json")], REPLY),
        Duration::ZERO,
    )
    .unwrap();
    let boot = launch(
        MODEL,
        &provider.address.to_string(),
        "otel",
        "NO_CONTENT",
        Unreachable,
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
        Enabled,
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
    use crate::cache_settings_update::manager::CacheParams;
    let chunks = concat!(
        "data: {\"id\":\"chatcmpl-a\",\"created\":101,\"model\":\"gpt-4o\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-a\",\"created\":101,\"model\":\"gpt-4o\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n"
    );
    let (kind, answer, body) = if streaming {
        (
            "text/event-stream",
            chunks,
            r#"{"model":"tracing-chat","messages":[{"role":"user","content":"greet me"}],"stream":true,"caching":true}"#,
        )
    } else {
        (
            "application/json",
            REPLY,
            r#"{"model":"tracing-chat","messages":[{"role":"user","content":"greet me"}],"caching":true}"#,
        )
    };
    let provider = serve(
        reply("200 OK", &[("Content-Type", kind)], answer),
        Duration::ZERO,
    )
    .unwrap();
    let boot = launch(
        MODEL,
        &provider.address.to_string(),
        "langfuse_otel",
        "SPAN_AND_EVENT",
        Enabled,
    )
    .await;
    let params: CacheParams = serde_json::from_str(r#"{"type":"local"}"#).unwrap();
    assert!(
        boot.state
            .shared
            .cache_reinit
            .init_cache_usage(&params)
            .unwrap()
            .is_none()
    );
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
    let auth = spans
        .iter()
        .find(|span| span.name == "auth /v1/chat/completions")
        .unwrap();
    assert_eq!(auth.parent_span_id, server.span_context.span_id());
    boot.state.shared.cache_writes.wait_idle().await;
    let hit = boot.request("/v1/chat/completions", body, true).await;
    assert_eq!(hit.status(), StatusCode::OK);
    assert!(hit.headers().contains_key("x-litellm-cache-key"));
    let cached = to_bytes(hit.into_body(), usize::MAX).await.unwrap();
    assert!(str::from_utf8(&cached).unwrap().contains("hello"));
    let replayed = boot.spans(LANGFUSE);
    let replay = replayed
        .iter()
        .find(|span| span.span_kind == SpanKind::Server && span.span_context != server.span_context)
        .unwrap();
    assert!(
        replay
            .attributes
            .iter()
            .any(|entry| entry.key.as_str() == "langfuse.observation.input"
                && entry.value.to_string().contains("greet me"))
    );
    assert!(
        replay
            .attributes
            .iter()
            .any(|entry| entry.key.as_str() == "langfuse.observation.output"
                && entry.value.to_string().contains("hello"))
    );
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
    let json = r#"{"messages":[]}"#;
    let boot = launch(MODEL, "127.0.0.1:1", "otel", "NO_CONTENT", Enabled).await;
    let request = Request::get("/v1/models")
        .extension(Arc::clone(&boot.state))
        .body(Body::empty())
        .unwrap();
    let mut body = mount(request, |_| async { Response::new(Body::from(json)) })
        .await
        .into_body();
    assert_eq!(body.size_hint().exact(), u64::try_from(json.len()).ok());
    assert!(!body.is_end_stream());
    let frame = poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(frame.into_data().unwrap(), json);
    assert!(body.is_end_stream());
}

#[rstest]
#[case::exact(0, true)]
#[case::above(1, false)]
fn capture_budget(#[case] extra: usize, #[case] captured: bool) {
    let mut capture = Some(Vec::new());
    capture_bytes(&mut capture, &vec![0; ApiLimits::default().max_json_bytes]);
    capture_bytes(&mut capture, &vec![0; extra]);
    assert_eq!(capture.is_some(), captured);
}

#[rstest]
#[case::azure("/openai/deployments/tracing-chat/chat/completions")]
#[case::engine("/engines/tracing-chat/chat/completions")]
#[case::short("/chat/completions")]
#[tokio::test]
async fn masked_alias_and_trace_controls(#[case] path: &str) {
    let provider = serve(
        reply("200 OK", &[("Content-Type", "application/json")], REPLY),
        Duration::ZERO,
    )
    .unwrap();
    let boot = launch(
        MODEL,
        &provider.address.to_string(),
        "langfuse_otel",
        "SPAN_AND_EVENT",
        Enabled,
    )
    .await;
    add_proxy_callbacks(
        &boot.state.shared.proxy_logging,
        Arc::new(Source(Arc::new(Mask))),
    );
    let body = r#"{"model":"tracing-chat","messages":[{"role":"user","content":"do not export"}],"metadata":{"trace_name":"order-help","trace_user_id":"body-user","session_id":"body-session"}}"#;
    let response = if path.starts_with("/openai/") {
        let request = Request::post(path)
            .header("content-type", "application/json")
            .header("authorization", "Bearer sk-master")
            .header("traceparent", REMOTE)
            .header("langfuse_trace_name", "header-name")
            .header("langfuse_trace_user_id", "header-user")
            .header("langfuse_session_id", "header-session")
            .body(Body::from(body))
            .unwrap();
        boot.router.clone().oneshot(request).await.unwrap()
    } else {
        boot.request(path, body, true).await
    };
    assert_eq!(response.status(), StatusCode::OK);
    let _bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let received = provider.finish().unwrap();
    assert!(received.body.contains("masked"));
    let spans = boot.spans(LANGFUSE);
    let server = root(&spans);
    assert!(!format!("{spans:?}").contains("do not export"));
    assert!(
        server
            .attributes
            .iter()
            .any(|entry| entry.key.as_str() == "langfuse.observation.input"
                && entry.value.to_string().contains("masked"))
    );
    assert!(
        server
            .attributes
            .iter()
            .any(|entry| entry.key.as_str() == "langfuse.observation.output"
                && entry.value.to_string().contains("hello"))
    );
    let present = |name: &str, value: &str| {
        server
            .attributes
            .iter()
            .any(|entry| entry.key.as_str() == name && entry.value.to_string() == value)
    };
    if path.starts_with("/openai/") {
        assert!(present("langfuse.trace.name", "header-name"));
        assert!(present("user.id", "header-user"));
        assert!(present("session.id", "header-session"));
    } else {
        assert!(present("langfuse.trace.name", "order-help"));
    }
}

#[tokio::test]
async fn cancelled_server_before_headers() {
    let boot = launch(MODEL, "127.0.0.1:1", "otel", "NO_CONTENT", Enabled).await;
    let runtime = boot.state.callback_loggers.runtime.as_ref().unwrap();
    let callback = runtime.registered.registered_v2_logger().unwrap();
    let tracer = global::tracer("test");
    let server = tracer
        .span_builder("cancelled")
        .with_kind(SpanKind::Server)
        .start(&tracer);
    let id = server.span_context().span_id();
    let registered = callback.roots.get(id).unwrap();
    let context = Context::current_with_span(server);
    let request = Request::get("/v1/models")
        .extension(Arc::clone(&boot.state))
        .body(Body::empty())
        .unwrap();
    let serving = mount(request, |_| pending::<Response>()).with_context(context.clone());
    assert!(serving.now_or_never().is_none());
    assert!(!context.span().is_recording());
    assert!(!registered.lock().is_recording());
    assert!(callback.roots.get(id).is_none());
    assert_eq!(boot.spans(ENDPOINT).len(), 1);
}

#[derive(Clone, Debug, Default)]
struct Records(Arc<Mutex<Vec<SpanData>>>);
impl SpanExporter for Records {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        lock(&self.0).extend(batch);
        Ok(())
    }
}

#[tokio::test]
async fn shutdown_drains_batch() {
    let boot = launch(MODEL, "127.0.0.1:1", "otel", "NO_CONTENT", Enabled).await;
    let runtime = boot.state.callback_loggers.runtime.as_ref().unwrap();
    let records = Records::default();
    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(records.clone())
        .build();
    *lock(&runtime.published) = Some(provider.clone());
    provider.tracer("test").start("queued").end();
    telemetry::published::stop(&boot.state).await;
    assert!(lock(&runtime.published).is_none());
    assert_eq!(lock(&records.0).len(), 1);
    assert!(!provider.tracer("test").start("late").is_recording());
}

#[tokio::test]
async fn phase_and_stream_context() {
    use crate::app::callbacks::tenant_destinations::tests::support::build_auth;
    use futures_util::stream;
    use opentelemetry::baggage::BaggageExt as _;
    use std::convert::Infallible;
    let boot = launch(MODEL, "127.0.0.1:1", "otel", "NO_CONTENT", Enabled).await;
    let request = Request::post("/v1/messages")
        .extension(Arc::clone(&boot.state))
        .body(Body::empty())
        .unwrap();
    let tracer = global::tracer("test");
    let server = tracer
        .span_builder("request")
        .with_kind(SpanKind::Server)
        .start(&tracer);
    let id = server.span_context().span_id();
    let context = Context::current_with_span(server);
    let response = mount(request, |_| async {
        let slot = &boot.state.virtual_key_auth;
        let scope = slot.scopes.enter();
        tokio::task::yield_now().await;
        tracer.start("lookup").end();
        drop(scope);
        assert_eq!(Context::current().span().span_context().span_id(), id);
        slot.identity_seal
            .seal(&build_auth(r#"{"team_id":"ops"}"#), Some("tracing-chat"));
        tokio::task::yield_now().await;
        tracer.start("messages child").end();
        Response::new(Body::from_stream(stream::once(async {
            let current = Context::current();
            assert!(current.baggage().get("litellm.team.id").is_some());
            global::tracer("test").start("stream child").end();
            Ok::<_, Infallible>("hello")
        })))
    })
    .with_context(context.clone())
    .await;
    assert!(
        Context::current()
            .baggage()
            .get("litellm.team.id")
            .is_none()
    );
    let _body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    context.span().end();
    let spans = boot.spans(ENDPOINT);
    let named = |name: &str| spans.iter().find(|span| span.name == name).unwrap();
    let phase = named("auth /v1/messages");
    assert_eq!(named("lookup").parent_span_id, phase.span_context.span_id());
    assert_eq!(phase.parent_span_id, id);
    assert!(["messages child", "stream child"].iter().all(|name| {
        let child = named(name);
        child.parent_span_id == id
            && child
                .attributes
                .iter()
                .any(|kv| kv.key.as_str() == "litellm.team.id" && kv.value.to_string() == "ops")
    }));
}

#[rstest]
#[case::unrelated(CallType::Aembedding, true, false)]
#[case::unrecorded(CallType::Acompletion, false, false)]
#[case::chat(CallType::Acompletion, true, true)]
#[tokio::test]
async fn capture_only_on_inference(
    #[case] call: CallType,
    #[case] recording: bool,
    #[case] expected: bool,
) {
    let boot = launch(
        MODEL,
        "127.0.0.1:1",
        "langfuse_otel",
        "SPAN_AND_EVENT",
        Enabled,
    )
    .await;
    let active = Arc::new(RequestState::default());
    let context = if recording {
        Context::current_with_span(global::tracer("test").start("active"))
    } else {
        Context::new()
    };
    let callbacks = callbacks::callbacks(&boot.state.shared.proxy_logging).await;
    let hook = callbacks
        .iter()
        .find(|hook| hook.class_name() == "OpenTelemetryV2")
        .unwrap();
    assert!(hook.overrides().request.moderation);
    assert!(!hook.is_base_logger());
    assert!(!hook.enforces_request_content());
    assert!(!hook.use_native_lifecycle_hooks());
    assert!(hook.guardrail().is_none());
    let mut data = serde_json::from_str(CHAT).unwrap();
    hook.moderation(&mut data, None, HookCallType::Known(call))
        .with_context(context.with_value(Arc::downgrade(&active)))
        .await
        .unwrap();
    assert_eq!(active.observation.get().is_some(), expected);
}

#[tokio::test]
async fn abandoned_registered_root() {
    let boot = launch(MODEL, "127.0.0.1:1", "otel", "NO_CONTENT", Enabled).await;
    let runtime = boot.state.callback_loggers.runtime.as_ref().unwrap();
    let callback = runtime.registered.registered_v2_logger().unwrap();
    let tracer = global::tracer("test");
    let span = tracer
        .span_builder("before admission")
        .with_kind(SpanKind::Server)
        .start(&tracer);
    let id = span.span_context().span_id();
    assert!(callback.roots.get(id).is_some());
    drop(span);
    assert!(callback.roots.get(id).is_none());
}

struct VirtualKey {
    models: &'static [&'static str],
}
#[async_trait]
impl MasterKeyResolver for VirtualKey {
    async fn resolve(&self, hashed_token: &str) -> Result<UserAPIKeyAuth, AuthFailure> {
        use crate::app::callbacks::tenant_destinations::tests::support::build_auth;
        assert_eq!(hashed_token, hash_token("sk-virtual"));
        let key =
            serde_json::json!({"token":hashed_token, "user_id":"user-1", "models":self.models});
        Ok(build_auth(&key.to_string()))
    }
}

#[rstest]
#[case::master("/v1/access_group", "sk-master", "litellm_proxy_master_key".to_owned())]
#[case::virtual_key("/v1/models", "sk-virtual", hash_token("sk-virtual"))]
#[tokio::test]
async fn authenticated_routes(#[case] path: &str, #[case] key: &str, #[case] identity: String) {
    let boot = launch(
        MODEL,
        "127.0.0.1:1",
        "otel",
        "NO_CONTENT",
        Recording::WithResolver,
    )
    .await;
    *lock(&boot.state.master_database_auth.resolver) = Some(Arc::new(VirtualKey { models: &[] }));
    let request = Request::get(path)
        .header("traceparent", REMOTE)
        .header("authorization", format!("Bearer {key}"))
        .body(Body::empty())
        .unwrap();
    let response = boot.router.clone().oneshot(request).await.unwrap();
    assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
    let _body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let spans = boot.spans(ENDPOINT);
    let server = root(&spans);
    let name = format!("auth {path}");
    assert!(
        spans.iter().any(|span| span.name.as_ref() == name
            && span.parent_span_id == server.span_context.span_id())
    );
    assert!(
        server
            .attributes
            .iter()
            .any(|entry| entry.key.as_str() == "litellm.api_key.hash"
                && entry.value.to_string() == identity)
    );
    assert!(!format!("{spans:?}").contains(key));
}

#[tokio::test]
async fn cancel_after_boundary() {
    use tokio::sync::OnceCell;
    let boot = launch(
        MODEL,
        "127.0.0.1:1",
        "langfuse_otel",
        "SPAN_AND_EVENT",
        Enabled,
    )
    .await;
    let runtime = boot.state.callback_loggers.runtime.as_ref().unwrap();
    let content = {
        let loggers = lock(&runtime.loggers);
        let Some(CallbackHooks::LangfuseContent(logger)) = &loggers.first().unwrap().hooks else {
            panic!("missing content logger")
        };
        Arc::downgrade(logger)
    };
    let request = Request::post("/v1/chat/completions")
        .extension(Arc::clone(&boot.state))
        .body(Body::empty())
        .unwrap();
    let context = Context::current_with_span(global::tracer("test").start("server"));
    let retained = OnceCell::new();
    let hooks = callbacks::callbacks(&boot.state.shared.proxy_logging).await;
    let boundary = hooks
        .iter()
        .find(|hook| hook.class_name() == "OpenTelemetryV2")
        .unwrap();
    let owners = content.strong_count();
    let serving = mount(request, |_| async {
        let active = RequestState::current().unwrap();
        let mut data: JsonMap = serde_json::from_str(CHAT).unwrap();
        data.insert(
            "litellm_call_id".to_owned(),
            JsonValue::String("cancelled-call".to_owned()),
        );
        boundary
            .moderation(&mut data, None, HookCallType::Known(CallType::Acompletion))
            .await
            .unwrap();
        assert!(active.observation.get().is_some());
        assert!(content.strong_count() > owners);
        retained.set(Arc::downgrade(&active)).unwrap();
        pending::<Response>().await
    })
    .with_context(context);
    assert!(serving.now_or_never().is_none());
    assert!(retained.get().unwrap().upgrade().is_none());
    assert_eq!(content.strong_count(), owners);
}
