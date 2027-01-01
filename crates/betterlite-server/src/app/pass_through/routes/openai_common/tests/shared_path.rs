use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::{MatchedPath, Path, Request};
use axum::http::{Method, Request as HttpRequest, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::passthrough_websocket::Settings;
use betterlite_server_passthrough::passthrough_common_routes::router::{
    CommonRoutesDeps, common_routes_router,
};
use betterlite_server_passthrough::passthrough_deepgram_ws::{ModelAuth, ModelSocketAuth as _};
use betterlite_server_passthrough::passthrough_nvidia_relay::nvidia_nim_router;
use betterlite_server_passthrough::passthrough_openai_routes::DISABLED_WS_CLOSE_REASON;
use betterlite_server_passthrough::passthrough_openai_routes::router::OpenAiRouterDeps;
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    RouteSocket, SocketAuth, SocketRoute, SocketServePort,
};
use betterlite_server_passthrough::passthrough_openai_routes::testing::{
    ScriptedSocket, SocketEvent,
};
use rstest::rstest;

use super::super::deps::{common_deps, nvidia_deps, openai_deps};
use super::super::factory::FactoryRoutes;
use super::super::keyed_routes;
use super::super::sockets::{ServedKey, SocketRoutes, openai_fallthrough, socket_router};
use super::{RecordingRoutes, built, error_message, master_state, send};
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::routes::guarded;

const DEEPGRAM_MISSING_KEY: &str =
    "Required 'DEEPGRAM_API_KEY' in environment to make pass-through calls to Deepgram.";
const UPGRADE: [(&str, &str); 2] = [("connection", "upgrade"), ("upgrade", "websocket")];

// stands in for SocketPorts: it records how the socket was authenticated and runs the route on a scripted socket
struct RecordingServe {
    socket: Arc<ScriptedSocket>,
    keyed: Mutex<Vec<bool>>,
}

#[async_trait]
impl SocketServePort for RecordingServe {
    async fn serve(&self, _request: Request, auth: SocketAuth, route: SocketRoute) -> Response {
        let key = match auth {
            SocketAuth::Key(key) => Some(*key),
            SocketAuth::Route => None,
        };
        self.keyed.lock().unwrap().push(key.is_some());
        let socket: Arc<dyn RouteSocket> = Arc::<ScriptedSocket>::clone(&self.socket);
        route(socket, key).await
    }
}

fn recording(path: &str, query: &str) -> Arc<RecordingServe> {
    Arc::new(RecordingServe {
        socket: Arc::new(ScriptedSocket::new(path, query, None)),
        keyed: Mutex::new(Vec::new()),
    })
}

struct RecordedDeps {
    ps: PassThroughState,
    common: Arc<CommonRoutesDeps>,
    openai: OpenAiRouterDeps,
}

// the provider keys are set and the route factory records each call, so an HTTP request answers 200 with its endpoint recorded
fn recorded_deps(serve: &Arc<RecordingServe>, recorded: &Arc<RecordingRoutes>) -> RecordedDeps {
    let state = master_state(
        "",
        &[
            ("OPENAI_API_KEY", "sk-openai-upstream"),
            ("COHERE_API_KEY", "cohere-upstream"),
            ("ANTHROPIC_API_KEY", "anthropic-upstream"),
        ],
    );
    let ps = PassThroughState::new(&state).unwrap();
    let mut deps = common_deps(&ps);
    deps.handler = Arc::new(FactoryRoutes {
        routes: Arc::<RecordingRoutes>::clone(recorded),
    });
    let common = Arc::new(deps);
    let mut openai = openai_deps(&ps, &common);
    openai.sockets = Arc::<RecordingServe>::clone(serve);
    openai.settings = Settings::default();
    RecordedDeps { ps, common, openai }
}

fn shared_routes(
    serve: &Arc<RecordingServe>,
    recorded: &Arc<RecordingRoutes>,
) -> Arc<SocketRoutes> {
    let deps = recorded_deps(serve, recorded);
    let routes = SocketRoutes {
        common: deps.common,
        openai: deps.openai,
        catalog: Arc::clone(&deps.ps.model_cost),
    };
    Arc::new(routes)
}

fn user_key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

// the key stands for the identity the key auth stage leaves on the request
fn sent(
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    key: Option<UserAPIKeyAuth>,
) -> HttpRequest<Body> {
    let mut request = built(method, path, headers);
    if let Some(found) = key {
        request.extensions_mut().insert(found);
    }
    request
}

#[rstest]
#[case::lowercase("/openai_passthrough/v1/realtime", &UPGRADE)]
#[case::mixed_case("/openai_passthrough/v1/realtime", &[("Connection", "Upgrade"), ("Upgrade", "WebSocket")])]
#[case::token_list("/openai_passthrough/v1/realtime", &[("connection", "keep-alive, Upgrade"), ("upgrade", "websocket")])]
#[case::native_responses("/openai/v1/responses", &UPGRADE)]
#[case::native_deployment("/openai/deployments/m-1/chat/completions", &UPGRADE)]
#[tokio::test]
async fn an_upgrade_reaches_the_openai_websocket_route_with_its_key(
    #[case] path: &str,
    #[case] headers: &[(&str, &str)],
) {
    let serve = recording(path, "");
    let recorded = Arc::new(RecordingRoutes::default());
    let request = sent(Method::GET, path, headers, Some(user_key()));
    send(socket_router(shared_routes(&serve, &recorded)), request).await;
    assert_eq!(*serve.keyed.lock().unwrap(), vec![true]);
    let events = serve.socket.events();
    assert_eq!(events.first(), Some(&SocketEvent::Accepted(None)));
    assert_eq!(
        events.last(),
        Some(&SocketEvent::Closed {
            code: 1008,
            reason: DISABLED_WS_CLOSE_REASON.to_owned(),
        })
    );
    assert!(recorded.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::plain(Method::GET, "/openai_passthrough/v1/models", &[], "v1/models")]
#[case::connection_only(Method::GET, "/openai_passthrough/v1/models", &[("connection", "upgrade")], "v1/models")]
#[case::upgrade_only(Method::GET, "/openai_passthrough/v1/models", &[("upgrade", "websocket")], "v1/models")]
#[case::other_protocol(Method::GET, "/openai_passthrough/v1/models", &[("connection", "upgrade"), ("upgrade", "h2c")], "v1/models")]
#[case::native_get(Method::GET, "/openai/v1/responses", &[], "v1/responses")]
#[case::native_upgrade_post(Method::POST, "/openai/v1/responses/resp-1/input_items", &UPGRADE, "v1/responses/resp-1/input_items")]
#[case::native_decoded(Method::PATCH, "/openai/v1/responses/resp%201", &[], "v1/responses/resp 1")]
#[case::native_cancel(Method::PUT, "/openai/v1/responses/resp-1/cancel", &[], "v1/responses/resp-1/cancel")]
#[case::native_compact(Method::PUT, "/openai/v1/responses/compact", &[], "v1/responses/compact")]
#[case::native_tokens(Method::PATCH, "/openai/v1/responses/input_tokens", &[], "v1/responses/input_tokens")]
#[case::native_realtime(Method::POST, "/openai/v1/realtime", &[], "v1/realtime")]
#[case::native_calls(Method::DELETE, "/openai/v1/realtime/calls", &[], "v1/realtime/calls")]
#[case::native_secrets(Method::GET, "/openai/v1/realtime/client_secrets", &[], "v1/realtime/client_secrets")]
#[case::native_transcriptions(Method::PUT, "/openai/v1/realtime/transcription_sessions", &[], "v1/realtime/transcription_sessions")]
#[case::native_completions(Method::DELETE, "/openai/deployments/m-1/completions", &[], "deployments/m-1/completions")]
#[case::native_embeddings(Method::PATCH, "/openai/deployments/m-1/embeddings", &[], "deployments/m-1/embeddings")]
#[case::native_images(Method::GET, "/openai/deployments/m-1/images/generations", &[], "deployments/m-1/images/generations")]
#[tokio::test]
async fn every_other_request_reaches_the_openai_pass_through_with_its_endpoint(
    #[case] method: Method,
    #[case] path: &str,
    #[case] headers: &[(&str, &str)],
    #[case] endpoint: &str,
) {
    let serve = recording(path, "");
    let recorded = Arc::new(RecordingRoutes::default());
    let request = sent(method, path, headers, Some(user_key()));
    let reply = send(socket_router(shared_routes(&serve, &recorded)), request).await;
    assert_eq!(reply.status, StatusCode::OK);
    let calls = recorded.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].endpoint, endpoint);
    assert_eq!(
        calls[0].custom_llm_provider.as_deref(),
        Some("openai"),
        "{path}"
    );
    assert!(serve.keyed.lock().unwrap().is_empty());
}

#[rstest]
#[case::openai_upgrade("/openai_passthrough/v1/realtime", &UPGRADE)]
#[case::openai_plain("/openai_passthrough/v1/models", &[])]
#[case::native_upgrade("/openai/v1/responses", &UPGRADE)]
#[case::deepgram("/deepgram/listen", &UPGRADE)]
#[tokio::test]
async fn a_request_without_a_key_never_reaches_a_socket(
    #[case] path: &str,
    #[case] headers: &[(&str, &str)],
) {
    let serve = recording(path, "");
    let recorded = Arc::new(RecordingRoutes::default());
    let request = sent(Method::GET, path, headers, None);
    let reply = send(socket_router(shared_routes(&serve, &recorded)), request).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_message(&reply), "the request was not authenticated");
    assert!(serve.keyed.lock().unwrap().is_empty());
    assert!(recorded.calls.lock().unwrap().is_empty());
}

// RawPathParams answers a path parameter that is not UTF-8 before the route reads its endpoint
#[tokio::test]
async fn a_path_parameter_that_is_not_utf8_is_refused() {
    let serve = recording("/openai/v1/responses/x", "");
    let recorded = Arc::new(RecordingRoutes::default());
    let request = sent(
        Method::POST,
        "/openai/v1/responses/%FF",
        &[],
        Some(user_key()),
    );
    let reply = send(socket_router(shared_routes(&serve, &recorded)), request).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(recorded.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::listen("/deepgram/listen")]
#[case::v1_listen("/deepgram/v1/listen")]
#[tokio::test]
async fn a_deepgram_socket_runs_the_listen_route_with_its_key(#[case] path: &str) {
    let serve = recording(path, "model=nova-3");
    let recorded = Arc::new(RecordingRoutes::default());
    let request = sent(
        Method::GET,
        &format!("{path}?model=nova-3"),
        &UPGRADE,
        Some(user_key()),
    );
    send(socket_router(shared_routes(&serve, &recorded)), request).await;
    assert_eq!(*serve.keyed.lock().unwrap(), vec![true]);
    assert_eq!(
        serve.socket.events(),
        vec![SocketEvent::Closed {
            code: 1011,
            reason: DEEPGRAM_MISSING_KEY.to_owned(),
        }]
    );
}

#[rstest]
#[case::served(Some(user_key()), true)]
#[case::missing(None, false)]
#[tokio::test]
async fn the_served_key_authenticates_the_deepgram_socket(
    #[case] served: Option<UserAPIKeyAuth>,
    #[case] authenticated: bool,
) {
    let socket = ScriptedSocket::new("/deepgram/listen", "model=nova-3", None);
    let answer = ServedKey(served).authenticate(&socket, "nova-3").await;
    assert_eq!(matches!(answer, ModelAuth::Key(_)), authenticated);
}

async fn native_echo(
    matched: MatchedPath,
    uri: Uri,
    Path(params): Path<BTreeMap<String, String>>,
) -> String {
    let query = uri
        .query()
        .map_or_else(String::new, |value| format!("?{value}"));
    format!("{}{query} {params:?}", matched.as_str())
}

fn echo_router() -> Router {
    Router::new()
        .route("/{provider}/v1/files", any(native_echo))
        .route("/{provider}/v1/files/{*rest}", any(native_echo))
        .route("/{provider}/v1/batches", any(native_echo))
        .route("/{provider}/v1/batches/{*batch_id}", any(native_echo))
}

// the echo router stands in for the application's router on LiteLLM's files and batches paths, so its answer names the template and parameters it matched; the rest is what mount merges, without the key auth and with the /openai socket route standing in for the /openai relay
fn native_app(serve: &Arc<RecordingServe>, recorded: &Arc<RecordingRoutes>) -> Router {
    let sockets = shared_routes(serve, recorded);
    let ps = PassThroughState::new(&master_state("", &[])).unwrap();
    let nvidia = Arc::new(nvidia_deps(&ps));
    let relays = common_routes_router(Arc::clone(&sockets.common))
        .merge(openai_fallthrough(Arc::clone(&sockets)))
        .merge(nvidia_nim_router(Arc::clone(&nvidia)));
    keyed_routes(&Arc::new(echo_router()), relays, sockets, nvidia)
}

#[rstest]
#[case::file_list(
    Method::GET,
    "/openai/v1/files",
    r#"/{provider}/v1/files {"provider": "openai"}"#
)]
#[case::file_upload(
    Method::POST,
    "/anthropic/v1/files",
    r#"/{provider}/v1/files {"provider": "anthropic"}"#
)]
#[case::file_content(Method::GET, "/openai/v1/files/file-1/content", r#"/{provider}/v1/files/{*rest} {"openai_file": "file-1/content", "provider": "openai", "rest": "file-1/content"}"#)]
#[case::file_delete(Method::DELETE, "/cohere/v1/files/file-1", r#"/{provider}/v1/files/{*rest} {"cohere_file": "file-1", "provider": "cohere", "rest": "file-1"}"#)]
#[case::openai_file_delete(Method::DELETE, "/openai/v1/files/file-1", r#"/{provider}/v1/files/{*rest} {"openai_file": "file-1", "provider": "openai", "rest": "file-1"}"#)]
#[case::openai_upload(
    Method::POST,
    "/openai/v1/files",
    r#"/{provider}/v1/files {"provider": "openai"}"#
)]
#[case::batch_list(
    Method::GET,
    "/mistral/v1/batches",
    r#"/{provider}/v1/batches {"provider": "mistral"}"#
)]
#[case::batch_create(
    Method::POST,
    "/anthropic/v1/batches",
    r#"/{provider}/v1/batches {"provider": "anthropic"}"#
)]
#[case::batch_read(Method::GET, "/openai/v1/batches/batch-1", r#"/{provider}/v1/batches/{*batch_id} {"batch_id": "batch-1", "openai_batch": "batch-1", "provider": "openai"}"#)]
#[case::batch_cancel(Method::POST, "/anthropic/v1/batches/batch-1/cancel", r#"/{provider}/v1/batches/{*batch_id} {"anthropic_batch": "batch-1/cancel", "batch_id": "batch-1/cancel", "provider": "anthropic"}"#)]
#[case::encoded_cancel(Method::POST, "/openai/v1/batches/batch-1/cance%6C", r#"/{provider}/v1/batches/{*batch_id} {"batch_id": "batch-1/cancel", "openai_batch": "batch-1/cancel", "provider": "openai"}"#)]
#[case::encoded_file(Method::DELETE, "/openai/v1/files/file%2D1", r#"/{provider}/v1/files/{*rest} {"openai_file": "file-1", "provider": "openai", "rest": "file-1"}"#)]
#[case::openai_cancel(Method::POST, "/openai/v1/batches/batch-1/cancel", r#"/{provider}/v1/batches/{*batch_id} {"batch_id": "batch-1/cancel", "openai_batch": "batch-1/cancel", "provider": "openai"}"#)]
#[case::openai_batch_create(
    Method::POST,
    "/openai/v1/batches",
    r#"/{provider}/v1/batches {"provider": "openai"}"#
)]
#[case::gemini_upload(
    Method::POST,
    "/gemini/v1/files",
    r#"/{provider}/v1/files {"provider": "gemini"}"#
)]
#[case::gemini_delete(Method::DELETE, "/gemini/v1/files/file-1", r#"/{provider}/v1/files/{*rest} {"gemini_file": "file-1", "provider": "gemini", "rest": "file-1"}"#)]
#[case::gemini_cancel(Method::POST, "/gemini/v1/batches/batch-1/cancel", r#"/{provider}/v1/batches/{*batch_id} {"batch_id": "batch-1/cancel", "gemini_batch": "batch-1/cancel", "provider": "gemini"}"#)]
#[case::plain_get_beside_an_upgrade(Method::GET, "/openai/v1/files/file-1", r#"/{provider}/v1/files/{*rest} {"openai_file": "file-1", "provider": "openai", "rest": "file-1"}"#)]
#[tokio::test]
async fn native_file_and_batch_methods_reach_the_native_router(
    #[case] method: Method,
    #[case] path: &str,
    #[case] answer: &str,
) {
    let serve = recording(path, "");
    let recorded = Arc::new(RecordingRoutes::default());
    let request = sent(method, path, &[], Some(user_key()));
    let reply = send(native_app(&serve, &recorded), request).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(String::from_utf8(reply.body).unwrap(), answer);
    assert!(recorded.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::file_put(Method::PUT, "/openai/v1/files", "v1/files", Some("openai"))]
#[case::files_patch(Method::PATCH, "/anthropic/v1/files", "v1/files", None)]
#[case::file_patch(
    Method::PATCH,
    "/openai/v1/files/file-1",
    "v1/files/file-1",
    Some("openai")
)]
#[case::file_post(
    Method::POST,
    "/openai/v1/files/file-1",
    "v1/files/file-1",
    Some("openai")
)]
#[case::batches_delete(Method::DELETE, "/openai/v1/batches", "v1/batches", Some("openai"))]
#[case::cohere_batches_put(Method::PUT, "/cohere/v1/batches", "v1/batches", None)]
#[case::batch_delete(
    Method::DELETE,
    "/openai/v1/batches/batch-1",
    "v1/batches/batch-1",
    Some("openai")
)]
#[case::batch_post(
    Method::POST,
    "/openai/v1/batches/batch-1",
    "v1/batches/batch-1",
    Some("openai")
)]
#[case::bare_cancel(
    Method::POST,
    "/openai/v1/batches/cancel",
    "v1/batches/cancel",
    Some("openai")
)]
#[case::cancel_put(
    Method::PUT,
    "/openai/v1/batches/batch-1/cancel",
    "v1/batches/batch-1/cancel",
    Some("openai")
)]
#[case::other_resource(Method::GET, "/cohere/v1/models", "v1/models", None)]
#[case::other_top_post(Method::POST, "/anthropic/v1/messages", "v1/messages", None)]
#[case::nested_prefix(
    Method::GET,
    "/openai/deployments/m-1/v1/files",
    "deployments/m-1/v1/files",
    Some("openai")
)]
#[tokio::test]
async fn other_methods_on_the_native_paths_reach_the_pass_through(
    #[case] method: Method,
    #[case] path: &str,
    #[case] endpoint: &str,
    #[case] provider: Option<&str>,
) {
    let serve = recording(path, "");
    let recorded = Arc::new(RecordingRoutes::default());
    let request = sent(method, path, &[], Some(user_key()));
    let reply = send(native_app(&serve, &recorded), request).await;
    assert_eq!(reply.status, StatusCode::OK);
    let calls = recorded.calls.lock().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].endpoint, endpoint);
    assert_eq!(calls[0].custom_llm_provider.as_deref(), provider);
}

// guarded writes escaped unreserved characters plain before routing, so an escaped prefix or fixed segment reaches the native router with only the parameters of its decoded form, query and reserved escapes kept
fn normalized(app: Router) -> Router {
    let state = master_state("", &[]);
    guarded(app, &state.config, &state.shared)
}

#[rstest]
#[case::files(
    Method::GET,
    "/openai/v1/%66iles",
    r#"/{provider}/v1/files {"provider": "openai"}"#
)]
#[case::batches(
    Method::POST,
    "/anthropic/v1/%62atches",
    r#"/{provider}/v1/batches {"provider": "anthropic"}"#
)]
#[case::prefix(
    Method::POST,
    "/%6Fpenai/v1/files",
    r#"/{provider}/v1/files {"provider": "openai"}"#
)]
#[case::item(Method::DELETE, "/cohere/v1/%66iles/file-1", r#"/{provider}/v1/files/{*rest} {"cohere_file": "file-1", "provider": "cohere", "rest": "file-1"}"#)]
#[case::query(
    Method::GET,
    "/mistral/v1/%62atches?limit=2&after=a%2Fb",
    r#"/{provider}/v1/batches?limit=2&after=a%2Fb {"provider": "mistral"}"#
)]
#[case::nvidia_item(Method::GET, "/nvidia_nim/v1/%62atches/batch-1", r#"/{provider}/v1/batches/{*batch_id} {"batch_id": "batch-1", "nvidia_nim_batch": "batch-1", "provider": "nvidia_nim"}"#)]
#[case::reserved_escape(
    Method::DELETE,
    "/openai/v1/files/a%2Fb",
    r#"/{provider}/v1/files/{*rest} {"openai_file": "a/b", "provider": "openai", "rest": "a/b"}"#
)]
#[tokio::test]
async fn an_escaped_fixed_segment_reaches_the_native_router(
    #[case] method: Method,
    #[case] path: &str,
    #[case] answer: &str,
) {
    let serve = recording(path, "");
    let recorded = Arc::new(RecordingRoutes::default());
    let request = sent(method, path, &[], Some(user_key()));
    let reply = send(normalized(native_app(&serve, &recorded)), request).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(String::from_utf8(reply.body).unwrap(), answer);
    assert!(recorded.calls.lock().unwrap().is_empty());
}

// LiteLLM's HTTP files and batches routes never match a WebSocket scope, so an upgrade reaches the /openai/{endpoint} socket route with its key
#[rstest]
#[case::file("/openai/v1/files/file-1")]
#[case::files("/openai/v1/files")]
#[case::batches("/openai/v1/batches")]
#[case::batch("/openai/v1/batches/batch-1")]
#[case::escaped_prefix("/%6Fpenai/v1/files")]
#[case::escaped_segment("/openai/v1/%62atches/batch-1")]
#[tokio::test]
async fn an_upgrade_on_a_files_or_batches_path_reaches_the_websocket_route(#[case] path: &str) {
    let serve = recording(path, "");
    let recorded = Arc::new(RecordingRoutes::default());
    let request = sent(Method::GET, path, &UPGRADE, Some(user_key()));
    send(normalized(native_app(&serve, &recorded)), request).await;
    assert_eq!(*serve.keyed.lock().unwrap(), vec![true]);
    let events = serve.socket.events();
    assert_eq!(events.first(), Some(&SocketEvent::Accepted(None)));
    assert!(recorded.calls.lock().unwrap().is_empty());
}

// only the /openai pass-through has a WebSocket route, so an upgrade elsewhere stays with the native GET
#[rstest]
#[case::cohere_files("/cohere/v1/files", r#"/{provider}/v1/files {"provider": "cohere"}"#)]
#[case::gemini_file("/gemini/v1/files/file-1", r#"/{provider}/v1/files/{*rest} {"gemini_file": "file-1", "provider": "gemini", "rest": "file-1"}"#)]
#[case::nvidia_batch("/nvidia_nim/v1/batches/batch-1", r#"/{provider}/v1/batches/{*batch_id} {"batch_id": "batch-1", "nvidia_nim_batch": "batch-1", "provider": "nvidia_nim"}"#)]
#[tokio::test]
async fn an_upgrade_on_another_providers_path_reaches_the_native_router(
    #[case] path: &str,
    #[case] answer: &str,
) {
    let serve = recording(path, "");
    let recorded = Arc::new(RecordingRoutes::default());
    let request = sent(Method::GET, path, &UPGRADE, Some(user_key()));
    let reply = send(native_app(&serve, &recorded), request).await;
    assert_eq!(String::from_utf8(reply.body).unwrap(), answer);
    assert!(serve.keyed.lock().unwrap().is_empty());
}
