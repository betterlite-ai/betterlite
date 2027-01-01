use std::sync::Arc;

use axum::Router;
use axum::http::{HeaderValue, StatusCode};
use betterlite_config::sections::passthrough_websocket::Settings;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::support::{authenticated, body_json, upgrade, upgrade_anonymous};
use super::testing::{RecordingRelay, RecordingRouteHandler, RecordingServe, credentials};
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::passthrough_openai_routes::DISABLED_WS_CLOSE_REASON;
use crate::passthrough_openai_routes::helpers::MISSING_OPENAI_KEY;
use crate::passthrough_openai_routes::ports::PassThroughRoutePort;
use crate::passthrough_openai_routes::router::{OpenAiRouterDeps, openai_router};
use crate::passthrough_openai_routes::socket::{
    ModelAllowlistPort, SocketServePort, WebSocketRelayPort,
};
use crate::passthrough_openai_routes::testing::{ScriptedSocket, SocketEvent, StaticAllowlists};

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ErrorMessage,
}

#[derive(Deserialize)]
struct ErrorMessage {
    message: String,
}

struct Harness {
    router: Router,
    handler: Arc<RecordingRouteHandler>,
    serve: Arc<RecordingServe>,
    relay: Arc<RecordingRelay>,
}

fn harness(
    environment: &[(&str, &str)],
    settings: Settings,
    socket: Arc<ScriptedSocket>,
) -> Harness {
    let handler = Arc::new(RecordingRouteHandler::new());
    let serve = Arc::new(RecordingServe::new(socket));
    let relay = Arc::new(RecordingRelay::new());
    let handler_handle = Arc::clone(&handler);
    let serve_handle = Arc::clone(&serve);
    let relay_handle = Arc::clone(&relay);
    let handler_port: Arc<dyn PassThroughRoutePort> = handler_handle;
    let sockets: Arc<dyn SocketServePort> = serve_handle;
    let relay_port: Arc<dyn WebSocketRelayPort> = relay_handle;
    let allowlists: Arc<dyn ModelAllowlistPort> = Arc::new(StaticAllowlists::new(Vec::new()));
    let router = openai_router(OpenAiRouterDeps {
        handler: handler_port,
        credentials: Arc::new(SharedEndpointRouter::from(credentials(environment))),
        sockets,
        relay: relay_port,
        allowlists,
        settings,
    });
    Harness {
        router,
        handler,
        serve,
        relay,
    }
}

fn idle_socket() -> Arc<ScriptedSocket> {
    Arc::new(ScriptedSocket::new("/openai/v1/models", "", None))
}

#[tokio::test]
async fn openai_route_forwards_http_requests() {
    let harness = harness(
        &[("OPENAI_API_KEY", "sk-test")],
        Settings::default(),
        idle_socket(),
    );
    let response = harness
        .router
        .clone()
        .oneshot(authenticated("POST", "/openai/v1/models"))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::CREATED);
    let routes = harness.handler.routes();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].target, "https://api.openai.com/v1/models");
    assert_eq!(routes[0].provider.as_deref(), Some("openai"));
    assert_eq!(routes[0].authorization.as_deref(), Some("Bearer sk-test"));
    assert!(!routes[0].streaming);
    assert!(harness.serve.seen().is_empty());
}

#[tokio::test]
async fn openai_route_reads_openai_api_base() {
    let harness = harness(
        &[
            ("OPENAI_API_KEY", "sk-test"),
            ("OPENAI_API_BASE", "http://localhost:9000/proxy"),
        ],
        Settings::default(),
        idle_socket(),
    );
    let response = harness
        .router
        .clone()
        .oneshot(authenticated("POST", "/openai/models"))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::CREATED);
    let routes = harness.handler.routes();
    assert_eq!(routes[0].target, "http://localhost:9000/proxy/models");
}

#[tokio::test]
async fn openai_route_empty_api_base_uses_the_default() {
    let harness = harness(
        &[("OPENAI_API_KEY", "sk-test"), ("OPENAI_API_BASE", "")],
        Settings::default(),
        idle_socket(),
    );
    let response = harness
        .router
        .clone()
        .oneshot(authenticated("POST", "/openai/v1/models"))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::CREATED);
    let routes = harness.handler.routes();
    assert_eq!(routes[0].target, "https://api.openai.com/v1/models");
}

#[tokio::test]
async fn openai_route_missing_key_is_500_with_the_message() {
    let harness = harness(&[], Settings::default(), idle_socket());
    let response = harness
        .router
        .clone()
        .oneshot(authenticated("POST", "/openai/v1/models"))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body: ErrorEnvelope = body_json(response).await;
    assert_eq!(body.error.message, MISSING_OPENAI_KEY);
    assert!(harness.handler.routes().is_empty());
}

#[tokio::test]
async fn openai_route_plain_get_is_http() {
    let harness = harness(
        &[("OPENAI_API_KEY", "sk-test")],
        Settings::default(),
        idle_socket(),
    );
    let response = harness
        .router
        .clone()
        .oneshot(authenticated("GET", "/openai/v1/models"))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(harness.handler.routes().len(), 1);
    assert!(harness.serve.seen().is_empty());
}

#[tokio::test]
async fn openai_route_partial_upgrade_headers_stay_http() {
    let harness = harness(
        &[("OPENAI_API_KEY", "sk-test")],
        Settings::default(),
        idle_socket(),
    );
    let mut request = authenticated("GET", "/openai/v1/models");
    request
        .headers_mut()
        .insert("connection", HeaderValue::from_static("upgrade"));
    let response = harness
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(harness.handler.routes().len(), 1);
    assert!(harness.serve.seen().is_empty());
}

#[tokio::test]
async fn openai_route_post_with_upgrade_headers_stays_http() {
    let harness = harness(
        &[("OPENAI_API_KEY", "sk-test")],
        Settings {
            enable_websocket_passthrough: true,
        },
        idle_socket(),
    );
    let response = harness
        .router
        .clone()
        .oneshot(upgrade("POST", "/openai/v1/models"))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(harness.handler.routes().len(), 1);
    assert!(harness.serve.seen().is_empty());
}

#[tokio::test]
async fn openai_route_upgrade_serves_the_socket() {
    let socket = Arc::new(ScriptedSocket::new("/openai/v1/realtime", "model=x", None));
    let harness = harness(
        &[("OPENAI_API_KEY", "sk-test")],
        Settings {
            enable_websocket_passthrough: true,
        },
        Arc::clone(&socket),
    );
    let response = harness
        .router
        .clone()
        .oneshot(upgrade("GET", "/openai/v1/realtime?model=x"))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);
    let seen = harness.serve.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].uri, "/openai/v1/realtime?model=x");
    assert!(seen[0].authenticated);
    assert!(harness.handler.routes().is_empty());
    let calls = harness.relay.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].target, "wss://api.openai.com/v1/realtime?model=x");
    assert_eq!(socket.events(), vec![SocketEvent::Accepted(None)]);
}

#[tokio::test]
async fn openai_route_upgrade_headers_ignore_case_and_spaces() {
    let socket = Arc::new(ScriptedSocket::new("/openai/v1/realtime", "model=x", None));
    let harness = harness(
        &[("OPENAI_API_KEY", "sk-test")],
        Settings {
            enable_websocket_passthrough: true,
        },
        Arc::clone(&socket),
    );
    let mut request = authenticated("GET", "/openai/v1/realtime?model=x");
    request
        .headers_mut()
        .insert("connection", HeaderValue::from_static(" Upgrade "));
    request
        .headers_mut()
        .insert("upgrade", HeaderValue::from_static(" WebSocket "));
    let response = harness
        .router
        .clone()
        .oneshot(request)
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);
    let seen = harness.serve.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].authenticated);
    assert!(harness.handler.routes().is_empty());
}

#[tokio::test]
async fn openai_route_upgrade_requires_authentication() {
    let harness = harness(
        &[("OPENAI_API_KEY", "sk-test")],
        Settings::default(),
        idle_socket(),
    );
    let response = harness
        .router
        .clone()
        .oneshot(upgrade_anonymous("GET", "/openai/v1/realtime"))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(harness.serve.seen().is_empty());
}

#[tokio::test]
async fn openai_route_upgrade_refuses_when_disabled() {
    let socket = Arc::new(ScriptedSocket::new("/openai/v1/realtime", "", None));
    let harness = harness(
        &[("OPENAI_API_KEY", "sk-test")],
        Settings::default(),
        Arc::clone(&socket),
    );
    harness
        .router
        .clone()
        .oneshot(upgrade("GET", "/openai/v1/realtime"))
        .await
        .expect("the router answers");
    let events = socket.events();
    assert_eq!(events.len(), 3);
    assert_eq!(
        events[2],
        SocketEvent::Closed {
            code: 1008,
            reason: DISABLED_WS_CLOSE_REASON.to_owned(),
        }
    );
    assert!(harness.relay.calls().is_empty());
}
