use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::extract::ws::WebSocketUpgrade;
use axum::response::Response;
use betterlite_server_passthrough::passthrough_openai_routes::socket::{
    ClientFrame as RouteFrame, ClientSocket as RouteClient, RouteSocket,
};
use bytes::Bytes;
use http::header::HeaderMap;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::app::pass_through::sockets::RouteFuture;
use crate::app::pass_through::sockets::client::AxumClientSocket;
use crate::app::pass_through::sockets::serve_client_socket;
use crate::pass_through_lifecycle::websocket::{
    ClientFrame as RelayFrame, ClientSocket as RelaySocket, SocketError as RelayError,
};
use crate::passthrough::websocket::WebSocketState;

use super::support::RawClient;

type States = (WebSocketState, WebSocketState);
type Socket = Arc<AxumClientSocket>;

struct ClientServer {
    address: SocketAddr,
    _tasks: JoinSet<()>,
}

async fn client_server<Route>(route: Route) -> ClientServer
where
    Route: FnOnce(Arc<AxumClientSocket>) -> RouteFuture + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let state = Arc::new(Mutex::new(Some(route)));
    let application = Router::new().fallback(move |upgrade: WebSocketUpgrade, request: Request| {
        let shared = Arc::clone(&state);
        async move { serve_upgrade(shared, upgrade, request).await }
    });
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, application).await.expect("server");
    });
    ClientServer {
        address,
        _tasks: tasks,
    }
}

async fn serve_upgrade<Route>(
    state: Arc<Mutex<Option<Route>>>,
    upgrade: WebSocketUpgrade,
    request: Request,
) -> Response
where
    Route: FnOnce(Arc<AxumClientSocket>) -> RouteFuture + Send + 'static,
{
    let (parts, _body) = request.into_parts();
    let pending_route = state.lock().unwrap_or_else(PoisonError::into_inner).take();
    let Some(route) = pending_route else {
        return Response::new(Body::empty());
    };
    serve_client_socket(upgrade, parts, route).await
}

#[derive(Debug, PartialEq, Eq)]
enum Seen {
    Text(String),
    Binary(Vec<u8>),
    Other,
    Disconnect,
    Error(String),
}

type EchoOutcome = (Vec<Seen>, States);
type CloseOutcome = (bool, bool, States);
type ReceiveOutcome = (Result<RelayFrame, RelayError>, States);
type RequestOutcome = (String, String, HeaderMap);

fn socket_states(socket: &AxumClientSocket) -> States {
    (
        RelaySocket::client_state(socket),
        RelaySocket::application_state(socket),
    )
}

fn finish<Outcome>(done: oneshot::Sender<Outcome>, outcome: Outcome) -> Response {
    drop(done.send(outcome));
    Response::new(Body::empty())
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

// echoes each data frame and records every relay frame until the client disconnects
async fn echo_session(
    socket: Arc<AxumClientSocket>,
    done: oneshot::Sender<EchoOutcome>,
) -> Response {
    drop(RelaySocket::accept(socket.as_ref()).await);
    let mut frames = Vec::new();
    loop {
        match RelaySocket::receive(socket.as_ref()).await {
            Ok(RelayFrame::Text(text)) => {
                frames.push(Seen::Text(text.clone()));
                drop(RelaySocket::send_text(socket.as_ref(), &format!("echo:{text}")).await);
            }
            Ok(RelayFrame::Binary(bytes)) => {
                frames.push(Seen::Binary(bytes.to_vec()));
                drop(RelaySocket::send_bytes(socket.as_ref(), bytes).await);
            }
            Ok(RelayFrame::Other) => frames.push(Seen::Other),
            Ok(RelayFrame::Disconnect) => {
                frames.push(Seen::Disconnect);
                break;
            }
            Err(error) => {
                frames.push(Seen::Error(error.message));
                break;
            }
        }
    }
    finish(done, (frames, socket_states(&socket)))
}

// waits for one client message, closes with 4001 and records what receive and close answered
async fn close_session(socket: Socket, done: oneshot::Sender<CloseOutcome>) -> Response {
    drop(RelaySocket::accept(socket.as_ref()).await);
    let received = RelaySocket::receive(socket.as_ref()).await.is_ok();
    let closed = RelaySocket::close(socket.as_ref(), 4001, "bye")
        .await
        .is_ok();
    finish(done, (received, closed, socket_states(&socket)))
}

// closes first and then keeps receiving, which only a peer's close acknowledgement can answer
async fn receive_after_close(socket: Socket, done: oneshot::Sender<ReceiveOutcome>) -> Response {
    drop(RelaySocket::accept(socket.as_ref()).await);
    drop(RelaySocket::close(socket.as_ref(), 1000, "done").await);
    let frame = RelaySocket::receive(socket.as_ref()).await;
    finish(done, (frame, socket_states(&socket)))
}

async fn request_session(socket: Socket, done: oneshot::Sender<RequestOutcome>) -> Response {
    drop(RelaySocket::accept(socket.as_ref()).await);
    let path = RouteSocket::path(socket.as_ref()).to_owned();
    let query = RouteSocket::query(socket.as_ref()).to_owned();
    finish(done, (path, query, RelaySocket::headers(socket.as_ref())))
}

// drives B3628's RouteSocket surface: accept, headers, both writes and the close
async fn route_trait_session(socket: Socket, done: oneshot::Sender<Option<String>>) -> Response {
    drop(RouteClient::accept(socket.as_ref()).await);
    drop(RouteClient::send_text(socket.as_ref(), "one").await);
    drop(RouteClient::send_bytes(socket.as_ref(), Bytes::from_static(&[7])).await);
    drop(RouteClient::close(socket.as_ref(), 4003, "bye").await);
    let header = header_text(&RouteClient::headers(socket.as_ref()), "x-test");
    finish(done, header)
}

#[tokio::test]
async fn client_close_before_accept_answers_403() {
    let (closed, closed_receiver) = oneshot::channel();
    let server = client_server(move |socket| -> RouteFuture {
        Box::pin(async move {
            let close = RelaySocket::close(socket.as_ref(), 1011, "no key").await;
            closed.send(close.is_ok()).expect("close recorded");
            Response::new(Body::empty())
        })
    })
    .await;
    let (_client, answer) = RawClient::upgrade(server.address, "/realtime", &[]).await;
    assert_eq!(answer.status, 403);
    assert_eq!(answer.header("content-length"), Some("0"));
    assert_eq!(answer.header("transfer-encoding"), None);
    let close_ok = timeout(Duration::from_secs(5), closed_receiver)
        .await
        .expect("close recorded")
        .expect("close sent");
    assert!(close_ok);
}

#[tokio::test]
async fn client_accept_names_the_offered_subprotocol() {
    let (ready, ready_receiver) = oneshot::channel();
    let server = client_server(move |socket| -> RouteFuture {
        Box::pin(async move {
            let accepted =
                RouteSocket::accept_with_protocol(socket.as_ref(), Some("realtime")).await;
            let sent = RelaySocket::send_text(socket.as_ref(), "ready").await;
            ready
                .send((accepted.is_ok(), sent.is_ok()))
                .expect("ready recorded");
            Response::new(Body::empty())
        })
    })
    .await;
    let offered = ("sec-websocket-protocol", "other, realtime");
    let (mut client, answer) = RawClient::upgrade(server.address, "/realtime", &[offered]).await;
    assert_eq!(answer.status, 101);
    assert_eq!(answer.header("sec-websocket-protocol"), Some("realtime"));
    let (opcode, payload) = client.read_data().await;
    assert_eq!(opcode, 0x1);
    assert_eq!(String::from_utf8(payload).expect("text"), "ready");
    let (accepted, sent) = timeout(Duration::from_secs(5), ready_receiver)
        .await
        .expect("ready")
        .expect("sent");
    assert!(accepted);
    assert!(sent);
}

#[tokio::test]
async fn client_accept_ignores_a_subprotocol_the_client_did_not_offer() {
    let (done, done_receiver) = oneshot::channel();
    let server = client_server(move |socket| -> RouteFuture {
        Box::pin(async move {
            let accepted =
                RouteSocket::accept_with_protocol(socket.as_ref(), Some("realtime")).await;
            done.send(accepted.is_ok()).expect("accept recorded");
            Response::new(Body::empty())
        })
    })
    .await;
    let (_client, answer) = RawClient::upgrade(server.address, "/realtime", &[]).await;
    assert_eq!(answer.status, 101);
    assert_eq!(answer.header("sec-websocket-protocol"), None);
    assert!(
        timeout(Duration::from_secs(5), done_receiver)
            .await
            .expect("done")
            .expect("sent")
    );
}

#[tokio::test]
async fn client_accept_without_a_protocol_names_none() {
    let (done, done_receiver) = oneshot::channel();
    let server = client_server(move |socket| -> RouteFuture {
        Box::pin(async move {
            let accepted = RelaySocket::accept(socket.as_ref()).await;
            done.send(accepted.is_ok()).expect("accept recorded");
            Response::new(Body::empty())
        })
    })
    .await;
    let offered = ("sec-websocket-protocol", "realtime");
    let (_client, answer) = RawClient::upgrade(server.address, "/realtime", &[offered]).await;
    assert_eq!(answer.status, 101);
    assert_eq!(answer.header("sec-websocket-protocol"), None);
    assert!(
        timeout(Duration::from_secs(5), done_receiver)
            .await
            .expect("done")
            .expect("sent")
    );
}

#[tokio::test]
async fn client_frames_map_and_a_client_close_marks_it_disconnected() {
    let (done, done_receiver) = oneshot::channel();
    let server =
        client_server(move |socket| -> RouteFuture { Box::pin(echo_session(socket, done)) }).await;
    let (mut client, answer) = RawClient::upgrade(server.address, "/realtime?model=x", &[]).await;
    assert_eq!(answer.status, 101);
    client.send_text("hello").await;
    assert_eq!(client.read_data().await, (0x1, b"echo:hello".to_vec()));
    client.send_binary(&[1, 2, 3]).await;
    assert_eq!(client.read_data().await, (0x2, vec![1, 2, 3]));
    client.send_ping(&[7]).await;
    client.send_pong(&[8]).await;
    client.send_text("second").await;
    assert_eq!(client.read_data().await, (0x1, b"echo:second".to_vec()));
    client.send_close(1000, "bye").await;
    let (frames, states) = timeout(Duration::from_secs(5), done_receiver)
        .await
        .expect("done")
        .expect("sent");
    assert_eq!(
        states,
        (WebSocketState::Disconnected, WebSocketState::Connected)
    );
    let expected = vec![
        Seen::Text("hello".to_owned()),
        Seen::Binary(vec![1, 2, 3]),
        Seen::Other,
        Seen::Other,
        Seen::Text("second".to_owned()),
        Seen::Disconnect,
    ];
    assert_eq!(frames, expected);
}

#[tokio::test]
async fn client_server_close_marks_the_application_disconnected() {
    let (done, done_receiver) = oneshot::channel();
    let server =
        client_server(move |socket| -> RouteFuture { Box::pin(close_session(socket, done)) }).await;
    let (mut client, answer) = RawClient::upgrade(server.address, "/realtime", &[]).await;
    assert_eq!(answer.status, 101);
    client.send_text("hello").await;
    let (opcode, payload) = client.read_data().await;
    let mut expected = 4001_u16.to_be_bytes().to_vec();
    expected.extend_from_slice(b"bye");
    assert_eq!((opcode, payload), (0x8, expected));
    let (received, closed, states) = timeout(Duration::from_secs(5), done_receiver)
        .await
        .expect("done")
        .expect("sent");
    assert!(received);
    assert!(closed);
    assert_eq!(
        states,
        (WebSocketState::Connected, WebSocketState::Disconnected)
    );
}

#[tokio::test]
async fn client_second_accept_is_an_error() {
    let (done, done_receiver) = oneshot::channel();
    let server = client_server(move |socket| -> RouteFuture {
        Box::pin(async move {
            drop(RelaySocket::accept(socket.as_ref()).await);
            let second = RelaySocket::accept(socket.as_ref()).await;
            drop(done.send(second.err().map(|error| error.message)));
            Response::new(Body::empty())
        })
    })
    .await;
    let (_client, answer) = RawClient::upgrade(server.address, "/realtime", &[]).await;
    assert_eq!(answer.status, 101);
    let message = timeout(Duration::from_secs(5), done_receiver)
        .await
        .expect("done")
        .expect("sent")
        .expect("second accept fails");
    assert!(message.contains("already accepted"));
}

#[tokio::test]
async fn client_accept_fails_when_the_upgrade_never_completes() {
    let (parts, _body) = Request::new(Body::empty()).into_parts();
    let (socket, accept_receiver, upgraded_sender) = AxumClientSocket::pending_socket(parts);
    drop(upgraded_sender);
    let error = RelaySocket::accept(&socket)
        .await
        .err()
        .expect("accept fails");
    assert!(
        error
            .message
            .contains("did not complete the WebSocket upgrade")
    );
    assert_eq!(
        RelaySocket::client_state(&socket),
        WebSocketState::Connecting
    );
    assert_eq!(
        RelaySocket::application_state(&socket),
        WebSocketState::Connecting
    );
    drop(accept_receiver);
}

#[tokio::test]
async fn client_request_details_reach_the_route() {
    let (done, done_receiver) = oneshot::channel();
    let server =
        client_server(move |socket| -> RouteFuture { Box::pin(request_session(socket, done)) })
            .await;
    let extra = [("x-test", "yes"), ("sec-websocket-protocol", "realtime")];
    let (_client, answer) =
        RawClient::upgrade(server.address, "/realtime/live?model=gpt&key=v", &extra).await;
    assert_eq!(answer.status, 101);
    let (path, query, headers) = timeout(Duration::from_secs(5), done_receiver)
        .await
        .expect("done")
        .expect("sent");
    assert_eq!(path, "/realtime/live");
    assert_eq!(query, "model=gpt&key=v");
    assert_eq!(header_text(&headers, "x-test").as_deref(), Some("yes"));
    assert_eq!(
        header_text(&headers, "sec-websocket-protocol").as_deref(),
        Some("realtime")
    );
}

#[tokio::test]
async fn client_receive_after_a_server_close_maps_to_disconnect() {
    let (done, done_receiver) = oneshot::channel();
    let server =
        client_server(move |socket| -> RouteFuture { Box::pin(receive_after_close(socket, done)) })
            .await;
    let (mut client, answer) = RawClient::upgrade(server.address, "/realtime", &[]).await;
    assert_eq!(answer.status, 101);
    let (opcode, payload) = client.read_data().await;
    let mut expected = 1000_u16.to_be_bytes().to_vec();
    expected.extend_from_slice(b"done");
    assert_eq!((opcode, payload), (0x8, expected));
    client.send_close(1000, "").await;
    let (frame, states) = timeout(Duration::from_secs(5), done_receiver)
        .await
        .expect("done")
        .expect("sent");
    assert_eq!(frame, Ok(RelayFrame::Disconnect));
    assert_eq!(
        states,
        (WebSocketState::Disconnected, WebSocketState::Disconnected)
    );
}

#[tokio::test]
async fn client_route_socket_accepts_and_writes() {
    let (done, done_receiver) = oneshot::channel();
    let server =
        client_server(move |socket| -> RouteFuture { Box::pin(route_trait_session(socket, done)) })
            .await;
    let (mut client, answer) =
        RawClient::upgrade(server.address, "/realtime", &[("x-test", "yes")]).await;
    assert_eq!(answer.status, 101);
    assert_eq!(answer.header("sec-websocket-protocol"), None);
    assert_eq!(client.read_data().await, (0x1, b"one".to_vec()));
    assert_eq!(client.read_data().await, (0x2, vec![7]));
    let (opcode, payload) = client.read_data().await;
    let mut expected = 4003_u16.to_be_bytes().to_vec();
    expected.extend_from_slice(b"bye");
    assert_eq!((opcode, payload), (0x8, expected));
    let header = timeout(Duration::from_secs(5), done_receiver)
        .await
        .expect("done")
        .expect("sent");
    assert_eq!(header.as_deref(), Some("yes"));
}

// reads one client frame through B3628's receive, which skips the ping that arrives before it
#[tokio::test]
async fn client_route_socket_receives_a_frame_after_skipping_a_ping() {
    let (done, done_receiver) = oneshot::channel();
    let server = client_server(move |socket| -> RouteFuture {
        Box::pin(async move {
            drop(RouteClient::accept(socket.as_ref()).await);
            let received = RouteClient::receive(socket.as_ref()).await;
            let label = match received {
                Ok(RouteFrame::Text(text)) => text,
                Ok(RouteFrame::Binary(_)) => "binary".to_owned(),
                Ok(RouteFrame::Disconnect) => "disconnect".to_owned(),
                Err(error) => error.message,
            };
            finish(done, label)
        })
    })
    .await;
    let (mut client, answer) = RawClient::upgrade(server.address, "/realtime", &[]).await;
    assert_eq!(answer.status, 101);
    client.send_ping(&[7]).await;
    client.send_text("hello").await;
    let label = timeout(Duration::from_secs(5), done_receiver)
        .await
        .expect("done")
        .expect("sent");
    assert_eq!(label, "hello");
}

#[tokio::test]
async fn client_accept_after_close_is_an_error() {
    let (done, done_receiver) = oneshot::channel();
    let server = client_server(move |socket| -> RouteFuture {
        Box::pin(async move {
            drop(RelaySocket::close(socket.as_ref(), 1011, "no key").await);
            let accepted = RouteSocket::accept_with_protocol(socket.as_ref(), None).await;
            drop(done.send(accepted.err().map(|error| error.message)));
            Response::new(Body::empty())
        })
    })
    .await;
    let (_client, answer) = RawClient::upgrade(server.address, "/realtime", &[]).await;
    assert_eq!(answer.status, 403);
    let message = timeout(Duration::from_secs(5), done_receiver)
        .await
        .expect("done")
        .expect("sent")
        .expect("accept fails");
    assert!(message.contains("closed before it was accepted"));
}
