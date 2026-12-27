use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::to_bytes;
use axum::extract::{Path, Request};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::any;
use tower::ServiceExt as _;

use crate::passthrough_openai_routes::socket::SocketServePort;
use crate::passthrough_openai_routes::testing::{ScriptedSocket, SocketEvent};
use crate::passthrough_openai_routes::tests::support::{
    authenticated, request, upgrade, upgrade_anonymous,
};
use crate::passthrough_openai_routes::tests::testing::{RecordingServe, ServedRequest};
use crate::passthrough_vertex_live::registration::{
    LiveHttpPort, LiveRouteDeps, vertex_live_router,
};

use super::support::{BIDI, Harness, connected, harness, only_call, setup};

#[derive(Default)]
struct RecordingHttp {
    forwarded: Mutex<Vec<(Method, String)>>,
}

impl RecordingHttp {
    fn forwarded(&self) -> Vec<(Method, String)> {
        self.forwarded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl LiveHttpPort for RecordingHttp {
    async fn forward(&self, request: Request) -> Response {
        self.forwarded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((request.method().clone(), request.uri().to_string()));
        (StatusCode::ACCEPTED, "vertex http").into_response()
    }
}

struct Registered {
    router: Router,
    live: Harness,
    http: Arc<RecordingHttp>,
    serve: Arc<RecordingServe>,
    socket: Arc<ScriptedSocket>,
}

fn registered() -> Registered {
    let live = harness(setup(&[]));
    let socket = Arc::new(connected());
    let serve = Arc::new(RecordingServe::new(Arc::clone(&socket)));
    let http = Arc::new(RecordingHttp::default());
    let serve_handle = Arc::clone(&serve);
    let sockets: Arc<dyn SocketServePort> = serve_handle;
    let http_handle = Arc::clone(&http);
    let http_port: Arc<dyn LiveHttpPort> = http_handle;
    let router = vertex_live_router(LiveRouteDeps {
        live: Arc::clone(&live.deps),
        sockets,
        http: http_port,
    });
    Registered {
        router,
        live,
        http,
        serve,
        socket,
    }
}

async fn send(router: &Router, sent: Request) -> Response {
    router
        .clone()
        .oneshot(sent)
        .await
        .expect("the router answers")
}

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 0x0001_0000)
        .await
        .expect("the body reads");
    String::from_utf8(bytes.to_vec()).expect("the body is UTF-8")
}

#[tokio::test]
async fn registration_sends_post_and_plain_get_to_the_http_route() {
    let live = registered();
    let posted = send(
        &live.router,
        authenticated("POST", "/vertex_ai/live?alt=sse"),
    )
    .await;
    assert_eq!(posted.status(), StatusCode::ACCEPTED);
    assert_eq!(body_text(posted).await, "vertex http");
    let fetched = send(&live.router, authenticated("GET", "/vertex_ai/live")).await;
    assert_eq!(fetched.status(), StatusCode::ACCEPTED);
    assert_eq!(
        live.http.forwarded(),
        vec![
            (Method::POST, "/vertex_ai/live?alt=sse".to_owned()),
            (Method::GET, "/vertex_ai/live".to_owned()),
        ]
    );
    assert!(live.serve.seen().is_empty());
    assert!(live.live.relay.calls().is_empty());
}

#[tokio::test]
async fn registration_sends_an_upgrade_to_the_live_route() {
    let live = registered();
    let uri = "/vertex_ai/live?model=&vertex_project=first&vertex_project=second&vertex_location=europe-west4";
    let answered = send(&live.router, upgrade("GET", uri)).await;
    assert_eq!(answered.status(), StatusCode::OK);
    assert_eq!(
        live.serve.seen(),
        vec![ServedRequest {
            uri: uri.to_owned(),
            authenticated: true,
        }]
    );
    assert!(live.http.forwarded().is_empty());
    let call = only_call(&live.live.relay);
    assert_eq!(
        call.target,
        format!("wss://europe-west4-aiplatform.googleapis.com{BIDI}")
    );
    assert_eq!(
        call.custom_headers
            .get("x-goog-user-project")
            .map(String::as_str),
        Some("second")
    );
    assert_eq!(live.socket.events(), vec![SocketEvent::Accepted(None)]);
}

#[tokio::test]
async fn registration_closes_with_1011_and_no_reason_on_a_route_error() {
    let live = registered();
    let answered = send(
        &live.router,
        upgrade("GET", "/vertex_ai/live?vertex_project=p&vertex_location=US"),
    )
    .await;
    assert_eq!(answered.status(), StatusCode::OK);
    assert_eq!(
        live.socket.events(),
        vec![
            SocketEvent::Accepted(None),
            SocketEvent::Closed {
                code: 1011,
                reason: String::new(),
            },
        ]
    );
    assert!(live.live.relay.calls().is_empty());
}

#[tokio::test]
async fn registration_refuses_an_unauthenticated_upgrade() {
    let live = registered();
    let answered = send(&live.router, upgrade_anonymous("GET", "/vertex_ai/live")).await;
    assert_eq!(answered.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(live.serve.seen().is_empty());
}

#[tokio::test]
async fn registration_sits_beside_the_vertex_catch_all() {
    let live = registered();
    let catch_all = Router::new().route(
        "/vertex_ai/{*endpoint}",
        any(|Path(endpoint): Path<String>| async move { format!("catch-all {endpoint}") }),
    );
    let merged = live.router.clone().merge(catch_all);
    let other = send(&merged, request("POST", "/vertex_ai/v1/projects/p")).await;
    assert_eq!(body_text(other).await, "catch-all v1/projects/p");
    let posted = send(&merged, request("POST", "/vertex_ai/live")).await;
    assert_eq!(body_text(posted).await, "vertex http");
    let socket = send(&merged, upgrade("GET", "/vertex_ai/live?vertex_project=p")).await;
    assert_eq!(socket.status(), StatusCode::OK);
    assert_eq!(live.serve.seen().len(), 1);
}
