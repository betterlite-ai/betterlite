use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_config::loader::ConfigLoader;
use betterlite_server_base::middleware::budget_release::BudgetReleaseLayer;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    RouteSocket, SocketAuth, SocketRoute, SocketServePort as _, WebSocketArgs,
};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::super::install;
use super::{Releases, listen, reserve, server_state};
use crate::app::pass_through::mount;
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::management_effects::wrapper::default_management_auth;

use crate::app::pass_through::routes::sockets::{AxumSocketServe, SocketPorts};
use crate::app::pass_through::sockets::tests::support::RawClient;
use crate::routes::tests::state_for;
use crate::state::ServerState;

async fn greet(socket: Arc<dyn RouteSocket>) -> Response {
    socket.accept().await.unwrap();
    socket.send_text("held").await.unwrap();
    Response::new(Body::empty())
}

// key auth stamped a reservation before the upgrade, as the proxy's key layer does
async fn reserved_socket(State(server): State<Arc<ServerState>>, mut request: Request) -> Response {
    reserve(request.extensions());
    request.extensions_mut().insert(server);
    let route: SocketRoute = Box::new(|socket, _key| Box::pin(greet(socket)));
    AxumSocketServe
        .serve(request, SocketAuth::Route, route)
        .await
}

// LiteLLM releases a socket's reservation once it closes, so the 101 leaves it with the socket
#[tokio::test]
async fn an_upgraded_socket_keeps_its_reservation_past_the_release_layer() {
    let releases = Arc::new(Releases::default());
    let layer_tasks = TaskTracker::new();
    let release = BudgetReleaseLayer {
        releaser: Arc::clone(&releases),
        tasks: layer_tasks.clone(),
    };
    let app = Router::new()
        .route("/deepgram/listen", get(reserved_socket))
        .with_state(server_state())
        .layer(release);
    let mut serving = JoinSet::new();
    let address = listen(app, &mut serving).await;
    let (mut client, answer) = RawClient::upgrade(address, "/deepgram/listen", &[]).await;
    assert_eq!(answer.status, 101);
    assert_eq!(client.read_data().await.1, b"held");
    layer_tasks.close();
    timeout(Duration::from_secs(5), layer_tasks.wait())
        .await
        .unwrap();
    assert_eq!(releases.0.load(Ordering::SeqCst), 0);
}

async fn stamp(State(handle): State<ReservationHandle>, req: Request, next: Next) -> Response {
    let slot = req
        .extensions()
        .get::<ReservationSlot<ReservationHandle>>()
        .unwrap();
    slot.set(handle);
    next.run(req).await
}

fn reserved(app: Router, handle: &ReservationHandle, releases: &Arc<Releases>) -> Router {
    app.layer(from_fn_with_state(handle.clone(), stamp))
        .layer(BudgetReleaseLayer {
            releaser: Arc::clone(releases),
            tasks: TaskTracker::new(),
        })
}

async fn relay_http(
    server: &Arc<ServerState>,
    provider: SocketAddr,
    releases: &Arc<Releases>,
) -> ReservationHandle {
    let text =
        format!(r#"{{"path":"/paid","target":"http://{provider}/data","cost_per_request":1}}"#);
    install(server, &text).await;
    let handle = ReservationHandle::new(Decimal::ONE, Vec::new(), Decimal::ZERO);
    let app = reserved(mount(Router::new(), server), &handle, releases);
    let request = Request::post("/paid")
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    handle
}

struct Call {
    ps: PassThroughState,
    target: String,
    done: Notify,
}

async fn relay(call: Arc<Call>, socket: Arc<dyn RouteSocket>) -> Response {
    let args = WebSocketArgs {
        target: call.target.clone(),
        custom_headers: IndexMap::new(),
        forward_headers: false,
        endpoint: Some(socket.path().to_owned()),
        cost_per_request: Some(Decimal::ONE),
        accept_websocket: true,
        setup_model_rewriter: None,
    };
    let auth = default_management_auth(None).unwrap();
    call.ps.relay.relay(&args, socket.as_ref(), &auth).await;
    call.done.notify_one();
    Response::new(Body::empty())
}

async fn relay_socket(State(call): State<Arc<Call>>, req: Request) -> Response {
    let serving = Arc::clone(&call.ps.sockets);
    let route: SocketRoute = Box::new(move |socket, _key| Box::pin(relay(call, socket)));
    serving.serve(req, SocketAuth::Route, route).await
}

async fn stop_queue(state: &Arc<ServerState>) {
    let tracker = state.shared.audit.tasks.lock().unwrap().clone();
    tracker.close();
    timeout(Duration::from_secs(5), tracker.wait())
        .await
        .unwrap();
}

fn provider_app() -> Router {
    Router::new()
        .route(
            "/data",
            post(|| async { Json(BTreeMap::from([("ok", true)])) }),
        )
        .route("/socket", get(close_on_upgrade))
}

async fn close_on_upgrade(upgrade: WebSocketUpgrade) -> Response {
    upgrade.on_upgrade(|mut socket| async move {
        socket.send(Message::Close(None)).await.unwrap();
    })
}

#[rstest]
#[case::accepted(true)]
#[case::rejected(false)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn success_jobs_claim_only_accepted_http_and_socket_reservations(#[case] accepted: bool) {
    let server = server_state();
    let mut serving = JoinSet::new();
    let provider = listen(provider_app(), &mut serving).await;
    let releases = Arc::new(Releases::default());
    let call = Arc::new(Call {
        ps: PassThroughState::new(&server).unwrap(),
        target: format!("ws://{provider}/socket"),
        done: Notify::new(),
    });
    if !accepted {
        drop(shared_runtime(&server).unwrap());
        stop_queue(&server).await;
    }
    let http = relay_http(&server, provider, &releases).await;
    assert_eq!(http.0.lock().unwrap().callback_bound, accepted);
    let handle = ReservationHandle::new(Decimal::ONE, Vec::new(), Decimal::ZERO);
    let app = Router::new()
        .route("/ws", get(relay_socket))
        .with_state(Arc::clone(&call));
    let address = listen(reserved(app, &handle, &releases), &mut serving).await;
    let (_client, answer) = RawClient::upgrade(address, "/ws", &[]).await;
    assert_eq!(answer.status, 101);
    timeout(Duration::from_secs(5), call.done.notified())
        .await
        .unwrap();
    assert_eq!(handle.0.lock().unwrap().callback_bound, accepted);
    assert_eq!(releases.0.load(Ordering::SeqCst), 0);
    let sessions = &call.ps.sockets.sessions;
    timeout(Duration::from_secs(5), async {
        while !sessions.lock().unwrap().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    stop_queue(&server).await;
}

async fn hold_socket(socket: Arc<dyn RouteSocket>) -> Response {
    socket.accept().await.unwrap();
    socket.send_text("open").await.unwrap();
    let _closed = socket.receive().await;
    Response::new(Body::empty())
}

async fn keep_open(State(ports): State<Arc<SocketPorts>>, request: Request) -> Response {
    let route: SocketRoute = Box::new(|socket, _key| Box::pin(hold_socket(socket)));
    ports.serve(request, SocketAuth::Route, route).await
}

async fn wait_for_capacity(ports: &SocketPorts) {
    while ports.capacity.available_permits() == 0 {
        sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn an_upgrade_holds_capacity_until_the_session_finishes() {
    let lookup = BTreeMap::<String, String>::new();
    let yaml = "general_settings: {max_in_flight_requests_per_worker: 1}";
    let config = ConfigLoader { lookup }.load(yaml).unwrap();
    let ps = PassThroughState::new(&state_for(&config)).unwrap();
    let app = Router::new()
        .route("/ws", get(keep_open))
        .with_state(Arc::clone(&ps.sockets));
    let mut serving = JoinSet::new();
    let address = listen(app, &mut serving).await;
    let (mut client, first) = RawClient::upgrade(address, "/ws", &[]).await;
    assert_eq!(first.status, 101);
    let (_refused, second) = RawClient::upgrade(address, "/ws", &[]).await;
    assert_eq!(second.status, 503);
    assert_eq!(ps.sockets.sessions.lock().unwrap().len(), 1);
    assert_eq!(client.read_data().await.1, b"open");
    drop(client);
    timeout(Duration::from_secs(3), wait_for_capacity(&ps.sockets))
        .await
        .unwrap();
    let (_next, third) = RawClient::upgrade(address, "/ws", &[]).await;
    assert_eq!(third.status, 101);
}
