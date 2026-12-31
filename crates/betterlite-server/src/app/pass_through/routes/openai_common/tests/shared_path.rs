use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{Method, Request as HttpRequest, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::passthrough_websocket::Settings;
use betterlite_server_passthrough::passthrough_deepgram_ws::{ModelAuth, ModelSocketAuth as _};
use betterlite_server_passthrough::passthrough_openai_routes::DISABLED_WS_CLOSE_REASON;
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    RouteSocket, SocketAuth, SocketRoute, SocketServePort,
};
use betterlite_server_passthrough::passthrough_openai_routes::testing::{
    ScriptedSocket, SocketEvent,
};
use rstest::rstest;

use super::super::deps::{common_deps, openai_deps};
use super::super::factory::FactoryRoutes;
use super::super::sockets::{ServedKey, SocketRoutes, socket_router};
use super::{RecordingRoutes, error_message, master_state, send};
use crate::app::pass_through::routes::deps::PassThroughState;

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

// the OpenAI key is set and the route factory records each call, so an HTTP request answers 200 with its endpoint recorded
fn shared_app(serve: &Arc<RecordingServe>, recorded: &Arc<RecordingRoutes>) -> Router {
    let state = master_state("", &[("OPENAI_API_KEY", "sk-openai-upstream")]);
    let ps = PassThroughState::new(&state).unwrap();
    let mut deps = common_deps(&ps);
    deps.handler = Arc::new(FactoryRoutes {
        routes: Arc::<RecordingRoutes>::clone(recorded),
    });
    let common = Arc::new(deps);
    let mut openai = openai_deps(&ps, &common);
    openai.sockets = Arc::<RecordingServe>::clone(serve);
    openai.settings = Settings::default();
    let routes = SocketRoutes {
        common,
        openai,
        catalog: Arc::clone(&ps.model_cost),
    };
    socket_router(Arc::new(routes))
}

fn user_key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

fn built(
    method: Method,
    path: &str,
    headers: &[(&str, &str)],
    key: Option<UserAPIKeyAuth>,
) -> HttpRequest<Body> {
    let mut builder = HttpRequest::builder().method(method).uri(path);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::empty()).unwrap();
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
    let request = built(Method::GET, path, headers, Some(user_key()));
    send(shared_app(&serve, &recorded), request).await;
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
    let request = built(method, path, headers, Some(user_key()));
    let reply = send(shared_app(&serve, &recorded), request).await;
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
    let request = built(Method::GET, path, headers, None);
    let reply = send(shared_app(&serve, &recorded), request).await;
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
    let request = built(
        Method::POST,
        "/openai/v1/responses/%FF",
        &[],
        Some(user_key()),
    );
    let reply = send(shared_app(&serve, &recorded), request).await;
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
    let request = built(
        Method::GET,
        &format!("{path}?model=nova-3"),
        &UPGRADE,
        Some(user_key()),
    );
    send(shared_app(&serve, &recorded), request).await;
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
