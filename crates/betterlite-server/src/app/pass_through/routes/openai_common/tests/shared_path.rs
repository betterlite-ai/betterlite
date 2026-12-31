use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{Request as HttpRequest, StatusCode};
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

use super::super::deps::common_deps;
use super::super::sockets::{ServedKey, SocketRoutes, socket_router};
use super::{MISSING_OPENAI_KEY, error_message, master_state, send};
use crate::app::pass_through::ports::router::AllowlistAdapter;
use crate::app::pass_through::routes::deps::PassThroughState;

const DEEPGRAM_MISSING_KEY: &str =
    "Required 'DEEPGRAM_API_KEY' in environment to make pass-through calls to Deepgram.";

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

fn shared_app(serve: &Arc<RecordingServe>) -> Router {
    let ps = PassThroughState::new(&master_state(&[])).unwrap();
    let routes = SocketRoutes {
        common: Arc::new(common_deps(&ps)),
        sockets: Arc::<RecordingServe>::clone(serve),
        relay: Arc::clone(&ps.relay),
        allowlists: Arc::<AllowlistAdapter>::clone(&ps.ports.allowlists),
        settings: Settings::default(),
        catalog: Arc::clone(&ps.model_cost),
    };
    socket_router(Arc::new(routes))
}

fn user_key() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

fn get(path: &str, headers: &[(&str, &str)], key: Option<UserAPIKeyAuth>) -> HttpRequest<Body> {
    let mut builder = HttpRequest::builder().uri(path);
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
#[case::lowercase(&[("connection", "upgrade"), ("upgrade", "websocket")])]
#[case::mixed_case(&[("Connection", "Upgrade"), ("Upgrade", "WebSocket")])]
#[case::token_list(&[("connection", "keep-alive, Upgrade"), ("upgrade", "websocket")])]
#[tokio::test]
async fn an_upgrade_reaches_the_openai_websocket_route_with_its_key(
    #[case] headers: &[(&str, &str)],
) {
    let serve = recording("/openai_passthrough/v1/realtime", "");
    let request = get("/openai_passthrough/v1/realtime", headers, Some(user_key()));
    send(shared_app(&serve), request).await;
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
}

#[rstest]
#[case::plain(&[])]
#[case::connection_only(&[("connection", "upgrade")])]
#[case::upgrade_only(&[("upgrade", "websocket")])]
#[case::other_protocol(&[("connection", "upgrade"), ("upgrade", "h2c")])]
#[tokio::test]
async fn every_other_get_reaches_the_openai_alias_route(#[case] headers: &[(&str, &str)]) {
    let serve = recording("/openai_passthrough/v1/models", "");
    let request = get("/openai_passthrough/v1/models", headers, Some(user_key()));
    let reply = send(shared_app(&serve), request).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_message(&reply), MISSING_OPENAI_KEY);
    assert!(serve.keyed.lock().unwrap().is_empty());
}

#[rstest]
#[case::openai_upgrade("/openai_passthrough/v1/realtime", &[("connection", "upgrade"), ("upgrade", "websocket")])]
#[case::openai_plain("/openai_passthrough/v1/models", &[])]
#[case::deepgram("/deepgram/listen", &[("connection", "upgrade"), ("upgrade", "websocket")])]
#[tokio::test]
async fn a_request_without_a_key_never_reaches_a_socket(
    #[case] path: &str,
    #[case] headers: &[(&str, &str)],
) {
    let serve = recording(path, "");
    let reply = send(shared_app(&serve), get(path, headers, None)).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(error_message(&reply), "the request was not authenticated");
    assert!(serve.keyed.lock().unwrap().is_empty());
}

#[rstest]
#[case::listen("/deepgram/listen")]
#[case::v1_listen("/deepgram/v1/listen")]
#[tokio::test]
async fn a_deepgram_socket_runs_the_listen_route_with_its_key(#[case] path: &str) {
    let serve = recording(path, "model=nova-3");
    let headers = [("connection", "upgrade"), ("upgrade", "websocket")];
    let request = get(&format!("{path}?model=nova-3"), &headers, Some(user_key()));
    send(shared_app(&serve), request).await;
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
