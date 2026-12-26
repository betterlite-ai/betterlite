#![cfg(test)]

mod logging_pipeline;
mod request_root_paths;
mod request_stack;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, read_to_string};
use std::future::pending;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::http::{HeaderMap, Method};
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_http::proxy::StreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::hooks::mcp_semantic_filter::{
    SemanticFilterError, SemanticFilterRuntime, SemanticToolFilterHook, SemanticToolFilterSettings,
    SemanticToolIndex,
};
use betterlite_server_ops::hooks::semantic_filter_proxy::SemanticFilterSlot;
use hyper_util::server::graceful::GracefulShutdown;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use signal_hook::consts::SIGTERM;
use signal_hook::low_level::raise;
use tempfile::TempDir;
use tokio::fs as async_fs;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;
use tracing::subscriber::{DefaultGuard, set_default};
use url::Url;

use super::chat_setup::chat_executor;
use super::component::serve_component;
use super::connections::{Background, Bound, CONNECTION_DRAIN_TIMEOUT, serve_connection};
use super::filter::ComponentRoutes;
use super::inputs::{ServerInputs, StartupOutputs};
use super::listener::{ListenerError, ListenerOptions, Listening, RequestLimit, TlsFiles};
use super::shared_state::{shared_from_process, shared_from_startup};
use super::{OUTBOUND_DRAIN_TIMEOUT, ServerError, application, launch, prepare, run, serve};
use crate::admission_control::in_flight::InFlightRequests;
use crate::proxy_logging::state::callbacks::callbacks;
use crate::proxy_logging::state::install_semantic_filter;
use crate::state::logging_wiring;
use crate::state::shared::Shared;

// Answers with headers and then keeps the response open, so the client holds a lease on it.
async fn hold_open(listener: TcpListener) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    stream
        .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\n\r\n")
        .await
        .unwrap();
    pending::<()>().await;
}

// a full startup takes over 30 s on a loaded CI runner, so this matches the logging pipeline tests' 120 s
const STARTUP_CEILING: Duration = Duration::from_secs(120);

// a server that never logs the listening line fails the test instead of waiting for nextest's slow-timeout
async fn wait_until_listening(log: &Path) {
    timeout(STARTUP_CEILING, async {
        while !async_fs::read_to_string(log)
            .await
            .unwrap()
            .contains("betterlite server listening")
        {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}

// the listener is bound before the signal handler, so only the listening line says SIGTERM is handled
async fn shut_down(
    log: &Path,
    held: StreamResponse,
    release: Option<Duration>,
) -> Option<StreamResponse> {
    wait_until_listening(log).await;
    raise(SIGTERM).unwrap();
    match release {
        Some(after) => {
            sleep(after).await;
            None
        }
        None => Some(held),
    }
}

#[rstest]
#[case::run_waits_for_outbound_work_that_finishes(Some(Duration::from_millis(300)), false)]
#[case::run_gives_up_on_outbound_work_at_the_deadline(None, true)]
#[tokio::test]
async fn http_pool_tests_behavior(#[case] release: Option<Duration>, #[case] warned: bool) {
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = Url::parse(&format!("http://{}/", provider.local_addr().unwrap())).unwrap();
    let mut origin = JoinSet::new();
    origin.spawn(hold_open(provider));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let environment = BTreeMap::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list:\n  - {model_name: g, litellm_params: {model: openai/m, api_key: k}}\n")
    .unwrap();
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let outbound = chat.client.clone();
    let request = || OutboundRequest {
        method: Method::POST,
        url: upstream.clone(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Json(b"{}".to_vec()),
        deadline: Duration::from_secs(60),
    };
    let held = outbound.send(request()).await.unwrap();
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Arc::new(File::create(&path).unwrap()))
        .finish();
    let _guard = set_default(subscriber);
    // startup alone takes seconds on a loaded runner, so the ceiling only turns a hung shutdown into a failure
    let limit = CONNECTION_DRAIN_TIMEOUT
        .saturating_add(OUTBOUND_DRAIN_TIMEOUT)
        .saturating_add(STARTUP_CEILING);
    let (served, _kept) = tokio::join!(
        timeout(limit, run_with_listener(inputs(config, chat, 0), listener)),
        shut_down(&path, held, release)
    );
    served.unwrap().unwrap();
    let refused = outbound.send(request()).await.err().unwrap();
    assert_eq!(format!("{refused:?}"), "Closed");
    let written = read_to_string(&path).unwrap();
    // the warning is the drain's outcome: it fires only when a request is still open at the deadline
    assert_eq!(
        written.contains("outbound requests did not finish before shutdown"),
        warned,
        "{written}"
    );
}

pub(crate) async fn serve_once(router: Router, stream: TcpStream, remote: SocketAddr) {
    let shutdown = GracefulShutdown::new();
    let in_flight = Arc::new(InFlightRequests::new(Arc::default()));
    let listening = Listening::prepare(&ListenerOptions::default(), in_flight)
        .await
        .unwrap();
    serve_connection(listening, router, stream, remote, shutdown.watcher()).await;
}

// HTTP/1.1 callers can still opt out of the default keep-alive
#[tokio::test]
async fn a_client_can_close_after_its_first_response() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().route("/", get(|| async { "ok" }));
    let mut serving = JoinSet::new();
    serving.spawn(async move {
        let (stream, remote) = listener.accept().await.unwrap();
        serve_once(router, stream, remote).await;
    });
    let mut client = TcpStream::connect(address).await.unwrap();
    client
        .write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut raw = String::new();
    timeout(Duration::from_secs(5), client.read_to_string(&mut raw))
        .await
        .unwrap()
        .unwrap();
    assert!(raw.starts_with("HTTP/1.1 200 OK\r\n"), "{raw}");
    assert!(raw.ends_with("\r\n\r\nok"), "{raw}");
    serving.join_next().await.unwrap().unwrap();
}

static NO_ROUTES: phf::Set<&'static str> = phf::phf_set! { "/unrouted" };

// no database backs these servers, so a reservation would have nothing to settle against
fn inputs(mut config: Config, chat: ChatExecutor, port: u16) -> ServerInputs {
    config
        .sections
        .budget_admission_handoff
        .disable_budget_reservation = true;
    let startup = StartupOutputs::in_memory(&chat.model_cost).unwrap();
    ServerInputs {
        config,
        chat,
        host: "127.0.0.1".to_owned(),
        port,
        listener: ListenerOptions::default(),
        startup,
    }
}

// a test binds the listener first, so it knows the port before the server starts
pub(crate) async fn run_with_listener(
    inputs: ServerInputs,
    listener: TcpListener,
) -> Result<(), ServerError> {
    let prepared = prepare(inputs).await?;
    Box::pin(launch(prepared, Some(listener), None)).await
}

// a taken port stops a component before it serves, so its binary exits with the startup failure status
#[tokio::test]
async fn a_component_on_a_taken_port_stops_with_bind() {
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let routes = ComponentRoutes {
        prefixes: &[],
        exact: &NO_ROUTES,
        mounts: &NO_ROUTES,
    };
    let config = empty_config();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let error = serve_component(inputs(config, chat, port), routes)
        .await
        .unwrap_err();
    assert!(matches!(error, ServerError::Bind { .. }), "{error:?}");
}

fn empty_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("{}")
    .unwrap()
}

pub(super) fn log_file() -> (TempDir, PathBuf, DefaultGuard) {
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(Arc::new(File::create(&path).unwrap()))
        .finish();
    (folder, path, set_default(subscriber))
}

fn shared_for(config: &Config) -> Arc<Shared> {
    let environment = BTreeMap::new();
    let chat = chat_executor(config, &environment, StdRng::seed_from_u64(1)).unwrap();
    shared_from_process(config, &chat, Arc::new(PythonHooks::new(None))).unwrap()
}

async fn bound_server(listener: TcpListener, shared: &Shared) -> Bound<'static> {
    Bound {
        host: "127.0.0.1",
        socket: listener,
        listening: Listening::prepare(&ListenerOptions::default(), Arc::clone(&shared.in_flight))
            .await
            .unwrap(),
    }
}

#[tokio::test]
async fn shared_values_signal_starts_the_shared_shutdown() {
    let config = empty_config();
    let shared = shared_for(&config);
    assert!(!shared.shutdown.is_shutting_down());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let router = Router::new().route("/", get(|| async { "ok" }));
    let serving_shared = Arc::clone(&shared);
    let background = Background {
        outbound: shared.http.clone(),
        tasks: TaskTracker::new(),
    };
    let bound = bound_server(listener, &shared).await;
    let (_folder, path, _guard) = log_file();
    let (served, ()) = tokio::join!(
        timeout(
            Duration::from_secs(30),
            serve(router, serving_shared, background, bound),
        ),
        async {
            wait_until_listening(&path).await;
            assert!(!shared.shutdown.is_shutting_down());
            raise(SIGTERM).unwrap();
        }
    );
    served.unwrap().unwrap();
    assert!(shared.shutdown.is_shutting_down());
}

#[tokio::test]
async fn shared_values_accept_loop_keeps_serving_after_shutdown_starts() {
    let config = empty_config();
    let shared = shared_for(&config);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new().route("/", get(|| async { "ok" }));
    let serving_shared = Arc::clone(&shared);
    let background = Background {
        outbound: shared.http.clone(),
        tasks: TaskTracker::new(),
    };
    let bound = bound_server(listener, &shared).await;
    let (_folder, path, _guard) = log_file();
    let (served, ()) = tokio::join!(
        timeout(
            Duration::from_secs(30),
            serve(router, serving_shared, background, bound),
        ),
        async {
            wait_until_listening(&path).await;
            shared.shutdown.start_shutdown();
            assert!(shared.shutdown.is_shutting_down());
            for _ in 0_i32..2_i32 {
                let mut client = TcpStream::connect(address).await.unwrap();
                client
                    .write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
                    .await
                    .unwrap();
                let mut raw = String::new();
                timeout(Duration::from_secs(5), client.read_to_string(&mut raw))
                    .await
                    .unwrap()
                    .unwrap();
                assert!(raw.starts_with("HTTP/1.1 200 OK\r\n"), "{raw}");
                assert!(raw.ends_with("\r\n\r\nok"), "{raw}");
            }
            raise(SIGTERM).unwrap();
        }
    );
    served.unwrap().unwrap();
}

struct NoTools;

#[async_trait]
impl SemanticFilterRuntime for NoTools {
    async fn build_index(
        &self,
        _settings: &SemanticToolFilterSettings,
    ) -> Result<Arc<dyn SemanticToolIndex>, SemanticFilterError> {
        let index: Arc<dyn SemanticToolIndex> = Arc::new(Self);
        Ok(index)
    }

    async fn expand_mcp_tools(
        &self,
        tools: &[JsonValue],
        _user_api_key_dict: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonValue>, SemanticFilterError> {
        Ok(tools.to_vec())
    }

    async fn served_mcp_names(&self, names: BTreeSet<String>) -> BTreeSet<String> {
        names
    }
}

#[async_trait]
impl SemanticToolIndex for NoTools {
    fn extract_user_query(&self, _messages: &[JsonValue]) -> String {
        String::new()
    }

    async fn filter_tool_names(
        &self,
        _query: &str,
        _available: &[JsonValue],
    ) -> Result<Vec<String>, SemanticFilterError> {
        Ok(Vec::new())
    }

    async fn indexes_tool(&self, _name: &str) -> bool {
        false
    }

    async fn is_ready(&self) -> bool {
        true
    }
}

#[tokio::test]
async fn shared_lists_the_semantic_filter_slot_the_lifespan_installed() {
    let config = empty_config();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let startup = StartupOutputs::in_memory(&chat.model_cost).unwrap();
    let slot = Arc::new(SemanticFilterSlot::default());
    install_semantic_filter(&startup.proxy_logging, Arc::clone(&slot)).unwrap();
    let shared = shared_from_startup(&config, &chat, startup, &TaskTracker::new(), false)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&shared.semantic_filter, &slot));
    let empty = callbacks(&shared.proxy_logging).await.len();
    let tools = Arc::new(NoTools);
    let hook = SemanticToolFilterHook {
        settings: SemanticToolFilterSettings {
            enabled: true,
            embedding_model: "embed".to_owned(),
            top_k: 10,
            similarity_threshold: 0.3_f64,
        },
        index: Arc::<NoTools>::clone(&tools),
        runtime: tools,
    };
    assert!(slot.add(Arc::new(hook)));
    let held = callbacks(&shared.proxy_logging).await.len();
    assert_eq!(held, empty.saturating_add(1));
}

#[tokio::test]
async fn shared_legacy_providers() {
    let config = empty_config();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(2)).unwrap();
    let startup = StartupOutputs::in_memory(&chat.model_cost).unwrap();
    let loaded = Arc::clone(&startup.legacy_providers);
    let shared = shared_from_startup(&config, &chat, startup, &TaskTracker::new(), false)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&shared.legacy_providers, &loaded));
}

#[tokio::test]
async fn shared_values_success_handler_uses_the_shared_assembler() {
    let config = empty_config();
    let environment = BTreeMap::new();
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_process(&config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    let tasks = TaskTracker::new();
    let (_router, state) = application(&config, chat, Arc::clone(&shared), &tasks)
        .await
        .unwrap();
    let installed_clones = Arc::strong_count(&shared.stream_assembler);
    assert!(installed_clones > 1);
    let wiring = logging_wiring::Slot::wiring(&state).unwrap();
    assert!(Arc::ptr_eq(
        &wiring.success.stream_assembler,
        &shared.stream_assembler,
    ));
    assert_eq!(
        Arc::strong_count(&shared.stream_assembler),
        installed_clones
    );
    wiring.pipeline.stop().await;
    tasks.close();
    tasks.wait().await;
}

#[tokio::test]
async fn tls_errors_precede_binding_the_port() {
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let folder = tempfile::tempdir().unwrap();
    let config = empty_config();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut configured = inputs(config, chat, taken.local_addr().unwrap().port());
    let certfile = folder.path().join("missing.pem");
    configured.listener.tls = Some(TlsFiles {
        certfile: certfile.clone(),
        keyfile: folder.path().join("key.pem"),
    });
    let error = run(configured).await.unwrap_err();
    assert!(
        matches!(error, ServerError::Listener(ListenerError::Certificate{path,..}) if path == certfile)
    );
}

#[tokio::test]
async fn plain_http_reserves_the_port_before_app_start() {
    let config = empty_config();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let prepared = prepare(inputs(config, chat, 0)).await.unwrap();
    let listener = prepared.bind_plain().await.unwrap().unwrap();
    assert!(listener.local_addr().unwrap().ip().is_loopback());
}

#[tokio::test]
async fn recycling_returns_success_without_a_signal() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let config = empty_config();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut configured = inputs(config, chat, address.port());
    let shutdown = Arc::clone(&configured.startup.shutdown);
    configured.listener.max_requests = Some(RequestLimit {
        limit: 2,
        jitter: 0,
    });
    let mut server = JoinSet::new();
    server.spawn(run_with_listener(configured, listener));
    let probe = || async {
        let mut client = TcpStream::connect(address).await.unwrap();
        client
            .write_all(
                b"GET /health/liveliness HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        let mut raw = String::new();
        client.read_to_string(&mut raw).await.unwrap();
        assert!(raw.starts_with("HTTP/1.1 200 OK"), "{raw}");
    };
    timeout(Duration::from_secs(30), probe()).await.unwrap();
    assert!(!shutdown.is_shutting_down());
    timeout(Duration::from_secs(5), probe()).await.unwrap();
    timeout(Duration::from_secs(30), server.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(shutdown.is_shutting_down());
}
