use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Extension, Request};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    ClientSocket as _, RouteSocket, SocketAuth, SocketFuture, SocketRoute, SocketServePort as _,
};
use rstest::rstest;
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::task::JoinSet;

use crate::app::pass_through::routes::sockets::AxumSocketServe;
use crate::app::pass_through::sockets::tests::support::RawClient;
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::state_for;

const TEXT_FRAME: u8 = 0x1;

#[derive(Deserialize)]
struct EchoedKey {
    api_key: Option<String>,
}

struct Served {
    address: SocketAddr,
    _tasks: JoinSet<()>,
}

async fn served(application: Router) -> Served {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, application).await.unwrap();
    });
    Served {
        address,
        _tasks: tasks,
    }
}

// the route accepts, sends back the key it was handed and marks that it ran
fn reporting_route(runs: UnboundedSender<()>) -> SocketRoute {
    Box::new(
        move |socket: Arc<dyn RouteSocket>, key: Option<UserAPIKeyAuth>| -> SocketFuture {
            Box::pin(async move {
                socket.accept().await.unwrap();
                let echoed = serde_json::to_string(&key).unwrap();
                socket.send_text(&echoed).await.unwrap();
                runs.send(()).unwrap();
                Response::new(Body::empty())
            })
        },
    )
}

// a Key route behind the proxy's key layer, as B3628's /openai socket route is mounted
fn key_router(runs: &UnboundedSender<()>) -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-master\n")
    .unwrap();
    let state = state_for(&config);
    let route_runs = UnboundedSender::clone(runs);
    let route = get(
        move |Extension(key): Extension<UserAPIKeyAuth>, request: Request| {
            let handler_runs = UnboundedSender::clone(&route_runs);
            async move {
                let auth = SocketAuth::Key(Box::new(key));
                AxumSocketServe
                    .serve(request, auth, reporting_route(handler_runs))
                    .await
            }
        },
    );
    with_key_auth(Router::new().route("/openai/{*endpoint}", route), &state)
}

fn route_router(runs: &UnboundedSender<()>) -> Router {
    let route_runs = UnboundedSender::clone(runs);
    let route = get(move |request: Request| {
        let handler_runs = UnboundedSender::clone(&route_runs);
        async move {
            AxumSocketServe
                .serve(request, SocketAuth::Route, reporting_route(handler_runs))
                .await
        }
    });
    Router::new().route("/deepgram/listen", route)
}

#[tokio::test]
async fn key_route_runs_with_the_key_the_websocket_auth_resolved() {
    let (runs, mut ran) = unbounded_channel();
    let server = served(key_router(&runs)).await;
    let (mut client, answer) = RawClient::upgrade(
        server.address,
        "/openai/v1/realtime?model=gpt-4o",
        &[("authorization", "Bearer sk-master")],
    )
    .await;
    assert_eq!(answer.status, 101);
    let (opcode, payload) = client.read_data().await;
    assert_eq!(opcode, TEXT_FRAME);
    let echoed: Option<EchoedKey> = serde_json::from_slice(&payload).unwrap();
    let api_key = echoed.and_then(|key| key.api_key);
    assert_eq!(api_key.as_deref(), Some("litellm_proxy_master_key"));
    assert_eq!(ran.recv().await, Some(()));
}

#[rstest]
#[case::missing_key(&[])]
#[case::wrong_key(&[("authorization", "Bearer sk-wrong")])]
#[case::wrong_subprotocol_key(&[("sec-websocket-protocol", "openai-insecure-api-key.sk-wrong")])]
#[tokio::test]
async fn bad_key_is_refused_before_accept_and_the_route_never_runs(
    #[case] headers: &[(&str, &str)],
) {
    let (runs, mut ran) = unbounded_channel();
    let server = served(key_router(&runs)).await;
    let (_client, answer) =
        RawClient::upgrade(server.address, "/openai/v1/realtime", headers).await;
    assert_eq!(answer.status, 403);
    assert!(ran.try_recv().is_err());
}

#[tokio::test]
async fn route_auth_runs_the_route_with_no_key() {
    let (runs, mut ran) = unbounded_channel();
    let server = served(route_router(&runs)).await;
    let (mut client, answer) =
        RawClient::upgrade(server.address, "/deepgram/listen?model=nova-3", &[]).await;
    assert_eq!(answer.status, 101);
    let (opcode, payload) = client.read_data().await;
    assert_eq!(opcode, TEXT_FRAME);
    assert_eq!(payload, b"null");
    assert_eq!(ran.recv().await, Some(()));
}

#[tokio::test]
async fn a_request_that_is_not_an_upgrade_gets_bad_request() {
    let (runs, mut ran) = unbounded_channel();
    let request = Request::get("/deepgram/listen")
        .body(Body::empty())
        .unwrap();
    let response = AxumSocketServe
        .serve(request, SocketAuth::Route, reporting_route(runs))
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(ran.try_recv().is_err());
}
