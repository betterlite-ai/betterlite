use std::collections::BTreeMap;
use std::future::pending;
use std::slice;
use std::sync::{Arc, Mutex};

use crate::state::auth_key_lookup::Slot;
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_logging::otel::logger::v2::RequestTraceSource as _;
use betterlite_logging::otel::logger_runtime::types::V2Logger;
use betterlite_logging::otel::plumbing::context::context_slots::RequestTraceContext;
use betterlite_logging::otel::proxy_runtime::slot::{enter_message_slot, request_slot_scope};
use betterlite_logging::otel::proxy_runtime::sources::ProxyTraceSources;
use betterlite_server_management::team_callbacks::cipher::CallbackVarsCipher as _;
use betterlite_server_ops::cache_settings_read::route::stored_cipher;
use futures_util::FutureExt as _;
use opentelemetry::Context;
use opentelemetry::trace::{Span as _, Tracer as _, TracerProvider as _};
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::any_value::Value as AttributeValue;
use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, Span};
use opentelemetry_sdk::error::OTelSdkError;
use prost::Message as _;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::support::{
    Booted, INITIALIZE, INITIALIZED, Upstream, alpha, boot, mcp_post, send, serve_upstream,
};

const VIRTUAL_KEY: &str = "sk-parity-traced-key";
// The proxy installs its identity store for a configured database. The test supplies every row in that store's cache.
const SETTINGS: &str = "  database_url: postgresql://betterlite@127.0.0.1:1/parity\nlitellm_settings:\n  callbacks: [otel]\n";

#[tokio::test]
async fn restores_outer_slot_on_failure_and_drop() {
    let sources = ProxyTraceSources::new(&BTreeMap::<String, String>::new());
    let carrier = BTreeMap::from([("tracestate".to_owned(), "test=message".to_owned())]);
    let message = RequestTraceContext {
        root: None,
        mcp_carrier: Some(carrier),
        mcp_transport: None,
        destinations: Vec::new(),
    };
    let live = Context::new().with_value("message");
    request_slot_scope(async {
        let before = sources.trace_context().mcp_carrier;
        let failed = enter_message_slot(message.clone(), live.clone(), async {
            assert_eq!(Context::current().get::<&str>().copied(), Some("message"));
            assert_eq!(sources.trace_context().mcp_carrier, message.mcp_carrier);
            Err::<(), _>("failed")
        })
        .await;
        assert_eq!(failed, Err("failed"));
        assert_eq!(sources.trace_context().mcp_carrier, before);
        let cancelled = enter_message_slot(message.clone(), live, async {
            assert_eq!(sources.trace_context().mcp_carrier, message.mcp_carrier);
            pending::<()>().await;
        });
        assert!(cancelled.now_or_never().is_none());
        assert_eq!(sources.trace_context().mcp_carrier, before);
        assert!(Context::current().get::<&str>().is_none());
    })
    .await;
}

#[derive(Default)]
pub(super) struct Collector {
    spans: Mutex<BTreeMap<String, Vec<ResourceSpans>>>,
}

async fn record(
    State(collector): State<Arc<Collector>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> StatusCode {
    let exported = ExportTraceServiceRequest::decode(bytes).unwrap();
    let destination = headers
        .get("arize-space-id")
        .or_else(|| headers.get("space_id"))
        .map_or("operator", |value| value.to_str().unwrap());
    if destination != "operator" {
        assert_eq!(headers["api_key"], "test-key");
    }
    collector
        .spans
        .lock()
        .unwrap()
        .entry(destination.to_owned())
        .or_default()
        .extend(exported.resource_spans);
    StatusCode::OK
}

fn batch_spans(batch: &[ResourceSpans]) -> impl Iterator<Item = &Span> {
    batch
        .iter()
        .flat_map(|group| &group.scope_spans)
        .flat_map(|scope| &scope.spans)
}

fn service_name(group: &ResourceSpans) -> Option<&str> {
    let attribute = group
        .resource
        .as_ref()?
        .attributes
        .iter()
        .find(|attribute| attribute.key == "service.name")?;
    let AttributeValue::StringValue(name) = attribute.value.as_ref()?.value.as_ref()? else {
        return None;
    };
    Some(name)
}

async fn serve_collector(tasks: &mut JoinSet<()>) -> (Arc<Collector>, BTreeMap<String, String>) {
    let collector = Arc::new(Collector::default());
    let routes = Router::new()
        .route("/v1/traces", post(record))
        .route("/v1/logs", post(|| async { StatusCode::OK }))
        .route("/v1/metrics", post(|| async { StatusCode::OK }))
        .with_state(Arc::clone(&collector));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tasks.spawn(async move {
        axum::serve(listener, routes).await.unwrap();
    });
    let lookup = BTreeMap::from([
        ("LITELLM_OTEL_V2".to_owned(), "true".to_owned()),
        ("OTEL_EXPORTER".to_owned(), "otlp_http".to_owned()),
        ("OTEL_ENDPOINT".to_owned(), endpoint.clone()),
        ("ARIZE_HTTP_ENDPOINT".to_owned(), endpoint),
    ]);
    (collector, lookup)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_delivers_both_configured_providers_and_stops_recorders() {
    let mut tasks = JoinSet::new();
    let (collector, mut lookup) = serve_collector(&mut tasks).await;
    lookup.extend(
        [
            ("ARIZE_SPACE_ID", "arize"),
            ("ARIZE_API_KEY", "test-key"),
            ("LITELLM_OTEL_INTEGRATION_ENABLE_METRICS", "true"),
            ("LITELLM_OTEL_INTEGRATION_ENABLE_EVENTS", "true"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned())),
    );
    let settings = "litellm_settings:\n  callbacks: [otel, arize]\n";
    let booted = boot("", lookup, settings).await;
    let slot = &booted.state.callback_loggers;
    let runtime = slot.runtime.as_ref().unwrap().as_ref().unwrap();
    let fallback = runtime.sdk_provider.tracer("test");
    let loggers = runtime.loggers.lock().unwrap().clone();
    assert_eq!(loggers.len(), 2);
    let emit = |name: &'static str| {
        let logger = loggers
            .iter()
            .find(|logger| logger.callback.callback_name() == name)
            .unwrap();
        logger.provider.tracer("test").start(name).end();
    };
    emit("otel");
    emit("arize");
    booted.stop(&mut tasks).await;
    assert!(!fallback.start("closed").is_recording());
    assert_providers_stopped(loggers).await;
    let batches = collector.spans.lock().unwrap();
    assert!(batch_spans(&batches["operator"]).any(|span| span.name == "otel"));
    assert!(batch_spans(&batches["arize"]).any(|span| span.name == "arize"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_exports_mcp_span_with_key_service_name() {
    let rig = Rig::start(Some("payments")).await;
    // Keep the logger cache alive so dropping the application cannot flush the provider for us.
    let callback = rig.booted.otel_callback();
    let reply = rig.post(2, Message::Echo("orchid"), None).await;
    assert!(reply.contains(r#""text":"orchid""#), "{reply}");
    let exported = rig.stop().await;
    assert!(callback.logger.drain_tenant_providers().is_empty());
    exported.check_call(2, None);
    let batches = exported.spans.lock().unwrap();
    let operator = &batches["operator"];
    let tool = one_span(operator, 2, "tools/call");
    let routed = operator
        .iter()
        .find(|&group| batch_spans(slice::from_ref(group)).any(|span| span.span_id == tool.span_id))
        .unwrap();
    assert_eq!(service_name(routed), Some("payments"));
}

async fn assert_providers_stopped(loggers: Vec<Arc<V2Logger>>) {
    let mut checks = JoinSet::new();
    for logger in loggers {
        let tracer = logger.provider.tracer("test");
        assert!(!tracer.start("closed").is_recording());
        checks.spawn_blocking(move || {
            let (metrics, logs) = &logger.recorder_providers;
            assert!(matches!(
                metrics.as_ref().unwrap().shutdown(),
                Err(OTelSdkError::AlreadyShutdown)
            ));
            assert!(matches!(
                logs.as_ref().unwrap().shutdown(),
                Err(OTelSdkError::AlreadyShutdown)
            ));
        });
    }
    while let Some(checked) = checks.join_next().await {
        checked.unwrap();
    }
}

// The same key owns the session while its configured logging destinations change between messages.
async fn configure_key(booted: &Booted, tenant: Option<&str>, service: Option<&str>) {
    let logging = tenant.map_or_else(String::new, |name| {
        format!(r#"{{"callback_name":"arize","callback_vars":{{"arize_space_id":"{name}","arize_api_key":"test-key"}}}}"#)
    });
    let cipher = stored_cipher(booted.state.config.general_settings.cipher.clone());
    let extra = service.map_or_else(String::new, |name| {
        format!(r#","otel_service_name":"{name}""#)
    });
    let plain = serde_json::from_str(&format!(r#"{{"logging":[{logging}]{extra}}}"#)).unwrap();
    let metadata = serde_json::to_string(&cipher.encrypt(&plain).unwrap()).unwrap();
    assert!(!metadata.contains("test-key"));
    let row = format!(r#"{{"api_key":"{VIRTUAL_KEY}","metadata":{metadata}}}"#);
    let mut auth =
        UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(&row).unwrap())).unwrap();
    let keys = Slot::composed(&booted.state.auth_key_lookup).unwrap();
    keys.invalidation
        .cache_key_object(&hash_token(VIRTUAL_KEY), &mut auth)
        .await
        .unwrap();
}

async fn open_session(app: &Router) -> String {
    let opened = send(
        app,
        mcp_post("/mcp/", VIRTUAL_KEY)
            .body(Body::from(INITIALIZE))
            .unwrap(),
    )
    .await;
    assert_eq!(opened.status, StatusCode::OK, "{}", opened.body);
    let id = opened.headers["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let initialized = mcp_post("/mcp/", VIRTUAL_KEY)
        .header("mcp-session-id", &id)
        .body(Body::from(INITIALIZED))
        .unwrap();
    let answer = send(app, initialized).await;
    assert_eq!(answer.status, StatusCode::ACCEPTED, "{}", answer.body);
    id
}

pub(super) struct Rig {
    booted: Booted,
    tasks: JoinSet<()>,
    collector: Arc<Collector>,
    pub(super) upstream: Arc<Upstream>,
    session: String,
    service: Option<&'static str>,
}

impl Rig {
    pub(super) async fn start(service: Option<&'static str>) -> Self {
        let mut tasks = JoinSet::new();
        let (collector, lookup) = serve_collector(&mut tasks).await;
        let upstream = Arc::new(Upstream::default());
        let address = serve_upstream(&upstream, &mut tasks).await;
        let servers = alpha(address, r#","allowed_params":{"echo":["text"]}"#);
        let booted = boot(&servers, lookup, SETTINGS).await;
        booted.warmed().await;
        configure_key(&booted, None, service).await;
        let session = open_session(&booted.app).await;
        Self {
            booted,
            tasks,
            collector,
            upstream,
            session,
            service,
        }
    }

    pub(super) async fn post(&self, id: u8, message: Message<'_>, tenant: Option<&str>) -> String {
        let (body, expected) = message.encode(id, tenant.is_some());
        let request = mcp_post("/mcp/", VIRTUAL_KEY)
            .header("mcp-session-id", &self.session)
            .header("traceparent", format!("00-{id:032x}-{id:016x}-01"))
            .body(Body::from(body))
            .unwrap();
        configure_key(&self.booted, tenant, self.service).await;
        let reply = send(&self.booted.app, request).await;
        assert_eq!(reply.status, expected, "{}", reply.body);
        reply.body
    }

    pub(super) async fn stop(mut self) -> Arc<Collector> {
        self.upstream.release.notify_waiters();
        self.booted.stop(&mut self.tasks).await;
        self.collector
    }
}

impl Collector {
    pub(super) fn assert_missing(&self, id: u8) {
        let spans = self.spans.lock().unwrap();
        assert!(
            spans
                .values()
                .all(|batch| matching(batch, id, "").next().is_none())
        );
    }

    pub(super) fn check_call(&self, id: u8, destination: Option<&str>) {
        let spans = self.spans.lock().unwrap();
        let operator = spans.get("operator").unwrap();
        let root = one_span(operator, id, "POST /mcp/");
        assert_eq!(hex::encode(&root.parent_span_id), format!("{id:016x}"));
        let tool = one_span(operator, id, "tools/call");
        assert_eq!(tool.parent_span_id, root.span_id);
        if let Some(tenant) = destination {
            let [link] = tool.links.as_slice() else {
                panic!("expected one remote link on {tool:?}")
            };
            assert_eq!(hex::encode(&link.trace_id), format!("a{id:031x}"));
            assert_eq!(hex::encode(&link.span_id), format!("b{id:015x}"));
            let batch = spans.get(tenant).unwrap();
            let tenant_root = one_span(batch, id, "POST /mcp/");
            assert_eq!(tenant_root.span_id, root.span_id);
            assert_eq!(tenant_root.parent_span_id, root.parent_span_id);
            let copy = one_span(batch, id, "tools/call");
            assert_eq!(copy.span_id, tool.span_id);
            assert_eq!(copy.parent_span_id, tenant_root.span_id);
        } else {
            assert!(tool.links.is_empty(), "{tool:?}");
        }
        assert!(spans.iter().all(|(name, batch)| {
            name == "operator"
                || Some(name.as_str()) == destination
                || batch_spans(batch)
                    .all(|span| span.span_id != tool.span_id && span.span_id != root.span_id)
        }));
    }
}

fn matching<'batch>(
    batch: &'batch [ResourceSpans],
    id: u8,
    name: &'static str,
) -> impl Iterator<Item = &'batch Span> {
    let trace_id = u128::from(id).to_be_bytes();
    batch_spans(batch).filter(move |span| span.trace_id == trace_id && span.name.starts_with(name))
}

fn one_span<'batch>(batch: &'batch [ResourceSpans], id: u8, name: &'static str) -> &'batch Span {
    let mut selected = matching(batch, id, name);
    let found = selected.next().unwrap();
    assert!(selected.next().is_none(), "{batch:?}");
    found
}

pub(super) enum Message<'text> {
    Echo(&'text str),
    Denied,
    Response,
    Cancel(u8),
}

impl Message<'_> {
    fn encode(self, id: u8, linked: bool) -> (String, StatusCode) {
        let arguments = match self {
            Self::Echo(text) => format!(r#"{{"text":"{text}"}}"#),
            Self::Denied => r#"{"text":"orchid","times":2}"#.to_owned(),
            Self::Response => {
                let response = r#"{"jsonrpc":"2.0","id":"response","result":{}}"#;
                return (response.to_owned(), StatusCode::ACCEPTED);
            }
            Self::Cancel(target) => {
                let cancel = format!(
                    r#"{{"jsonrpc":"2.0","method":"notifications/cancelled","params":{{"requestId":{target}}}}}"#
                );
                return (cancel, StatusCode::ACCEPTED);
            }
        };
        let meta = if linked {
            format!(
                r#","_meta":{{"traceparent":"00-a{id:031x}-b{id:015x}-01","baggage":"litellm.team.id=untrusted"}}"#
            )
        } else {
            String::new()
        };
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"alpha-echo","arguments":{arguments}{meta}}}}}"#
        );
        (body, StatusCode::OK)
    }
}
