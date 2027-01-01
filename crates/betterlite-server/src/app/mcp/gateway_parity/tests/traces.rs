use std::collections::BTreeMap;
use std::future::pending;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use betterlite_logging::otel::config::destination::{
    DestinationFields, OtelDestination, SpanScope,
};
use betterlite_logging::otel::logger::v2::RequestTraceSource as _;
use betterlite_logging::otel::plumbing::context::context_slots::RequestTraceContext;
use betterlite_logging::otel::proxy_runtime::slot::{
    enter_message_slot, request_slot_scope, set_destinations,
};
use betterlite_logging::otel::proxy_runtime::sources::ProxyTraceSources;
use futures_util::FutureExt as _;
use opentelemetry::Context;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::trace::v1::Span;
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::timeout;

use super::support::{
    Booted, INITIALIZE, INITIALIZED, Upstream, alpha, boot, mcp_post, send, serve_upstream,
};

const TENANT: &str = "x-test-destination";
const WAIT: Duration = Duration::from_secs(30);
const SETTINGS: &str = "litellm_settings:\n  callbacks: [otel]\n";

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
struct Collector {
    spans: Mutex<BTreeMap<String, Vec<Span>>>,
    changed: Notify,
}

async fn record(
    State(collector): State<Arc<Collector>>,
    headers: HeaderMap,
    bytes: Bytes,
) -> &'static str {
    let exported: ExportTraceServiceRequest = serde_json::from_slice(&bytes).unwrap();
    let destination = headers
        .get(TENANT)
        .map_or("operator", |value| value.to_str().unwrap());
    let batch = exported
        .resource_spans
        .into_iter()
        .flat_map(|resource| resource.scope_spans)
        .flat_map(|scope| scope.spans);
    collector
        .spans
        .lock()
        .unwrap()
        .entry(destination.to_owned())
        .or_default()
        .extend(batch);
    collector.changed.notify_one();
    "{}"
}

async fn open_session(app: &Router) -> String {
    let opened = send(app, mcp_post("/mcp/").body(Body::from(INITIALIZE)).unwrap()).await;
    assert_eq!(opened.status, StatusCode::OK, "{}", opened.body);
    let id = opened.headers["mcp-session-id"]
        .to_str()
        .unwrap()
        .to_owned();
    let initialized = mcp_post("/mcp/")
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
    endpoint: String,
}

impl Rig {
    pub(super) async fn start() -> Self {
        let collector = Arc::new(Collector::default());
        let routes = Router::new()
            .route("/v1/traces", post(record))
            .with_state(Arc::clone(&collector));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            axum::serve(listener, routes).await.unwrap();
        });
        let upstream = Arc::new(Upstream::default());
        let address = serve_upstream(&upstream, &mut tasks).await;
        let servers = alpha(address, r#","allowed_params":{"echo":["text"]}"#);
        let lookup = BTreeMap::from([
            ("LITELLM_OTEL_V2".to_owned(), "true".to_owned()),
            ("OTEL_EXPORTER".to_owned(), "http/json".to_owned()),
            ("OTEL_ENDPOINT".to_owned(), endpoint.clone()),
        ]);
        let gate = [("LITELLM_OTEL_V2", Some("true"))];
        let booted = temp_env::async_with_vars(gate, boot(&servers, lookup, SETTINGS)).await;
        booted.warmed().await;
        let session = open_session(&booted.app).await;
        Self {
            booted,
            tasks,
            collector,
            upstream,
            session,
            endpoint,
        }
    }

    pub(super) async fn post(&self, id: u8, message: Message<'_>, tenant: Option<&str>) -> String {
        let (body, expected) = message.encode(id, tenant.is_some());
        let request = mcp_post("/mcp/")
            .header("mcp-session-id", &self.session)
            .header("traceparent", format!("00-{id:032x}-{id:016x}-01"))
            .body(Body::from(body))
            .unwrap();
        // Seed the same typed slot as auth admission, before the HTTP layer joins it.
        let (_, reply) = request_slot_scope(async {
            if let Some(name) = tenant {
                set_destinations(vec![OtelDestination::from(DestinationFields {
                    endpoint: self.endpoint.clone(),
                    headers: BTreeMap::from([(TENANT.to_owned(), name.to_owned())]),
                    resource_attributes: BTreeMap::new(),
                    callback_name: None,
                    protocol: Some("http/json".to_owned()),
                    span_scope: SpanScope::Full,
                })]);
            }
            send(&self.booted.app, request).await
        })
        .await;
        assert_eq!(reply.status, expected, "{}", reply.body);
        reply.body
    }

    pub(super) async fn stop(mut self) {
        self.upstream.release.notify_waiters();
        self.booted.stop(&mut self.tasks).await;
    }

    // The operator and tenant processors batch independently, even on a single request.
    pub(super) async fn check_call(&self, id: u8, destination: Option<&str>) {
        let slot = &self.booted.state.callback_loggers;
        let runtime = slot.runtime.as_ref().unwrap().as_ref().unwrap();
        let provider = runtime.published.lock().unwrap().clone().unwrap();
        let mut flushes = JoinSet::new();
        flushes.spawn_blocking(move || provider.force_flush());
        flushes.join_next().await.unwrap().unwrap().unwrap();
        let received = async {
            loop {
                if self.complete(id, destination) {
                    break;
                }
                self.collector.changed.notified().await;
            }
        };
        timeout(WAIT, received).await.unwrap_or_else(|_| {
            panic!(
                "missing spans for {id}: {:?}",
                self.collector.spans.lock().unwrap()
            )
        });
        self.assert_route(id, destination);
    }

    fn assert_route(&self, id: u8, destination: Option<&str>) {
        let spans = self.collector.spans.lock().unwrap();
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
            let copy = one_span(spans.get(tenant).unwrap(), id, "tools/call");
            assert_eq!(copy.span_id, tool.span_id);
        } else {
            assert!(tool.links.is_empty(), "{tool:?}");
        }
        assert!(spans.iter().all(|(name, batch)| {
            name == "operator"
                || Some(name.as_str()) == destination
                || batch.iter().all(|span| span.span_id != tool.span_id)
        }));
    }

    fn complete(&self, id: u8, destination: Option<&str>) -> bool {
        let spans = self.collector.spans.lock().unwrap();
        let has = |sink: &str, name: &'static str| {
            spans
                .get(sink)
                .is_some_and(|batch| matching(batch, id, name).next().is_some())
        };
        has("operator", "POST /mcp/")
            && has("operator", "tools/call")
            && destination.is_none_or(|tenant| has(tenant, "tools/call"))
    }
}

fn matching<'batch>(
    batch: &'batch [Span],
    id: u8,
    name: &'static str,
) -> impl Iterator<Item = &'batch Span> {
    let trace_id = u128::from(id).to_be_bytes();
    batch
        .iter()
        .filter(move |span| span.trace_id == trace_id && span.name.starts_with(name))
}

fn one_span<'batch>(batch: &'batch [Span], id: u8, name: &'static str) -> &'batch Span {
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
