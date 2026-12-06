use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::extract::ws::{
    CloseFrame as AxumCloseFrame, Message, Utf8Bytes, WebSocket, WebSocketUpgrade,
};
use betterlite_core::api::realtime_contracts::close::CloseFrame;
use betterlite_test_ports::refused_port::RefusedPort;
use bytes::Bytes;
use http::StatusCode;
use indexmap::IndexMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;
use url::Url;

use crate::app::pass_through::sockets::upstream::{TungsteniteConnector, handshake_headers};
use crate::pass_through_lifecycle::websocket::{
    ConnectError, SocketError, UpstreamEvent, UpstreamSocket,
};

use super::support::{capture_logs, policy};

// websockets 15.0.1's max_size default, the exact boundary the adapter has to enforce
const MESSAGE_CAP: usize = 1_048_576;
const OVER_CAP: usize = 1_048_577;

type SessionFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

struct Provider {
    address: SocketAddr,
    _tasks: JoinSet<()>,
}

async fn provider_server<Session>(session: Session) -> Provider
where
    Session: FnOnce(WebSocket) -> SessionFuture + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let state = Arc::new(Mutex::new(Some(session)));
    let application = Router::new().fallback(move |upgrade: WebSocketUpgrade| {
        let shared = Arc::clone(&state);
        async move { upgrade.on_upgrade(move |socket| begin_session(shared, socket)) }
    });
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, application).await.expect("provider");
    });
    Provider {
        address,
        _tasks: tasks,
    }
}

async fn begin_session<Session>(state: Arc<Mutex<Option<Session>>>, socket: WebSocket)
where
    Session: FnOnce(WebSocket) -> SessionFuture + Send + 'static,
{
    let pending_session = state.lock().unwrap_or_else(PoisonError::into_inner).take();
    drop(state);
    let Some(session) = pending_session else {
        return;
    };
    session(socket).await;
}

fn websocket_url(address: SocketAddr, path: &str) -> Url {
    Url::parse(&format!("ws://{address}{path}")).expect("url")
}

fn connector(environment: &[(&str, &str)]) -> TungsteniteConnector {
    TungsteniteConnector {
        proxy: policy(environment),
    }
}

async fn send_close_session(
    mut socket: WebSocket,
    close: Option<AxumCloseFrame>,
    hold: oneshot::Receiver<()>,
) {
    drop(socket.send(Message::Close(close)).await);
    hold.await.expect("the test releases the session");
}

fn drop_session(socket: WebSocket) -> SessionFuture {
    Box::pin(async move {
        drop(socket);
    })
}

async fn record_frames_session(mut socket: WebSocket, done: oneshot::Sender<Vec<String>>) {
    let mut seen = Vec::new();
    loop {
        match socket.recv().await {
            Some(Ok(Message::Text(text))) => seen.push(format!("text:{}", text.as_str())),
            Some(Ok(Message::Binary(bytes))) => seen.push(format!("binary:{}", bytes.len())),
            Some(Ok(Message::Close(Some(close)))) => {
                seen.push(format!("close:{}:{}", close.code, close.reason.as_str()));
                break;
            }
            Some(Ok(_message)) => {}
            Some(Err(_)) | None => break,
        }
    }
    drop(done.send(seen));
}

async fn send_binary_session(mut socket: WebSocket, size: usize, hold: oneshot::Receiver<()>) {
    socket
        .send(Message::Binary(Bytes::from(vec![7_u8; size])))
        .await
        .expect("message");
    hold.await.expect("the test releases the session");
}

async fn oversized_close_session(
    mut socket: WebSocket,
    size: usize,
    closed: oneshot::Sender<(u16, String)>,
) {
    socket
        .send(Message::Binary(Bytes::from(vec![7_u8; size])))
        .await
        .expect("message");
    loop {
        match socket.recv().await {
            Some(Ok(Message::Close(Some(close)))) => {
                drop(closed.send((close.code, close.reason.as_str().to_owned())));
                return;
            }
            Some(Ok(_message)) => {}
            Some(Err(_)) | None => return,
        }
    }
}

// stays silent after the first ping, so the client's own keepalive has to fail the socket
async fn silent_session(
    mut socket: WebSocket,
    pong: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
    closed: oneshot::Sender<(u16, String)>,
) {
    match socket.recv().await {
        Some(Ok(Message::Ping(_payload))) => pong.send(()).expect("pong recorded"),
        Some(Ok(_)) | Some(Err(_)) | None => return,
    }
    release.await.expect("the test releases the silence");
    loop {
        match socket.recv().await {
            Some(Ok(Message::Close(Some(close)))) => {
                drop(closed.send((close.code, close.reason.as_str().to_owned())));
                return;
            }
            Some(Ok(_message)) => {}
            Some(Err(_)) | None => return,
        }
    }
}

// receives with time paused until the keepalive deadline passes, then hands the socket back
async fn recv_with_a_missed_pong(
    connected: Box<dyn UpstreamSocket>,
) -> (Result<UpstreamEvent, SocketError>, Box<dyn UpstreamSocket>) {
    tokio::time::pause();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let outcome = connected.recv().await;
        (outcome, connected)
    });
    tokio::time::advance(Duration::from_secs(20)).await;
    let (outcome, socket) = tasks
        .join_next()
        .await
        .expect("recv task")
        .expect("no panic");
    (outcome, socket)
}

struct RejectingProvider {
    address: SocketAddr,
    seen: Arc<Mutex<Option<String>>>,
    _tasks: JoinSet<()>,
}

async fn rejecting_provider() -> RejectingProvider {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let seen = Arc::new(Mutex::new(None));
    let recorded = Arc::clone(&seen);
    let application = Router::new().fallback(move |request: Request| {
        let capture = Arc::clone(&recorded);
        async move {
            let header = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            *capture.lock().unwrap_or_else(PoisonError::into_inner) = header;
            StatusCode::FORBIDDEN
        }
    });
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, application)
            .await
            .expect("rejecting provider");
    });
    RejectingProvider {
        address,
        seen,
        _tasks: tasks,
    }
}

struct RecordingProxy {
    address: SocketAddr,
    request_line: oneshot::Receiver<String>,
    _tasks: JoinSet<()>,
}

async fn recording_proxy() -> RecordingProxy {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let (line_sender, line_receiver) = oneshot::channel();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let (mut stream, _peer) = listener.accept().await.expect("proxy peer");
        let mut head = Vec::new();
        loop {
            let mut byte = [0_u8; 1];
            stream.read_exact(&mut byte).await.expect("proxy head");
            head.push(byte[0]);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let text = String::from_utf8(head).expect("proxy head text");
        let first = text.lines().next().unwrap_or_default().to_owned();
        drop(line_sender.send(first));
        stream
            .write_all(b"HTTP/1.1 502 Bad Gateway\r\ncontent-length: 0\r\n\r\n")
            .await
            .expect("proxy answer");
        stream.shutdown().await.expect("proxy close");
    });
    RecordingProxy {
        address,
        request_line: line_receiver,
        _tasks: tasks,
    }
}

#[test]
fn upstream_handshake_headers_keep_their_order_and_are_marked_secret() {
    let mut headers = IndexMap::new();
    headers.insert(
        "authorization".to_owned(),
        "Bearer sk-secret-value".to_owned(),
    );
    headers.insert("x-second".to_owned(), "two".to_owned());
    let converted = handshake_headers(&headers).expect("headers");
    assert_eq!(converted.len(), 2);
    assert_eq!(converted[0].0.as_str(), "authorization");
    assert_eq!(converted[1].0.as_str(), "x-second");
    assert!(converted[0].1.is_sensitive());
    assert!(converted[1].1.is_sensitive());
}

#[tokio::test]
async fn upstream_rejection_is_reported_with_its_status_and_never_shows_the_key() {
    let (logs, _guard) = capture_logs();
    let rejecting = rejecting_provider().await;
    let mut headers = IndexMap::new();
    headers.insert(
        "Authorization".to_owned(),
        "Bearer sk-secret-value".to_owned(),
    );
    let target = websocket_url(rejecting.address, "/realtime");
    let error = connector(&[])
        .connect(&target, &headers)
        .await
        .err()
        .expect("rejected");
    assert_eq!(error, ConnectError::Rejected { status: 403 });
    let recorded = rejecting
        .seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(recorded.as_deref(), Some("Bearer sk-secret-value"));
    assert!(!logs.contents().contains("sk-secret-value"));
}

#[tokio::test]
async fn upstream_url_failure_is_a_failed_error() {
    let target = Url::parse("foo://example.com/realtime").expect("url");
    let error = connector(&[])
        .connect(&target, &IndexMap::new())
        .await
        .err()
        .expect("url failure");
    let ConnectError::Failed(message) = error else {
        panic!("expected a failed connect");
    };
    assert!(message.contains("the websocket URL is not usable"));
}

#[tokio::test]
async fn upstream_connection_failure_is_a_failed_error() {
    let refused = RefusedPort::bind().expect("refused port");
    let target = websocket_url(refused.address, "/realtime");
    let error = connector(&[])
        .connect(&target, &IndexMap::new())
        .await
        .err()
        .expect("refused");
    let ConnectError::Failed(message) = error else {
        panic!("expected a failed connect");
    };
    assert!(message.contains("the websocket connection failed"));
}

#[tokio::test]
async fn upstream_open_timeout_is_a_failed_error() {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let (_stream, _peer) = listener.accept().await.expect("accept");
        std::future::pending::<()>().await;
    });
    let target = websocket_url(address, "/realtime");
    tokio::time::pause();
    let error = connector(&[])
        .connect(&target, &IndexMap::new())
        .await
        .err()
        .expect("timeout");
    let ConnectError::Failed(message) = error else {
        panic!("expected a failed connect");
    };
    assert!(message.contains("did not open in time"));
    tokio::time::resume();
}

#[tokio::test]
async fn upstream_invalid_headers_fail_without_their_text() {
    let target = Url::parse("ws://127.0.0.1:9/realtime").expect("url");
    let mut bad_name = IndexMap::new();
    bad_name.insert("bad name".to_owned(), "hidden-value".to_owned());
    let name_error = connector(&[])
        .connect(&target, &bad_name)
        .await
        .err()
        .expect("bad name");
    let ConnectError::Failed(name_message) = name_error else {
        panic!("expected a failed connect");
    };
    assert!(name_message.contains("header name is not valid"));
    assert!(!name_message.contains("hidden-value"));
    let mut bad_value = IndexMap::new();
    bad_value.insert("x-test".to_owned(), "hidden\nvalue".to_owned());
    let value_error = connector(&[])
        .connect(&target, &bad_value)
        .await
        .err()
        .expect("bad value");
    let ConnectError::Failed(value_message) = value_error else {
        panic!("expected a failed connect");
    };
    assert!(value_message.contains("header value is not valid"));
    assert!(!value_message.contains("hidden"));
}

#[tokio::test]
async fn upstream_peer_close_keeps_its_code_and_reason() {
    let (hold, hold_receiver) = oneshot::channel();
    let close = AxumCloseFrame {
        code: 4000,
        reason: Utf8Bytes::from("bye"),
    };
    let provider = provider_server(move |socket| -> SessionFuture {
        Box::pin(send_close_session(socket, Some(close), hold_receiver))
    })
    .await;
    let socket = connector(&[])
        .connect(
            &websocket_url(provider.address, "/realtime"),
            &IndexMap::new(),
        )
        .await
        .expect("connect");
    let event = timeout(Duration::from_secs(5), socket.recv())
        .await
        .expect("deadline")
        .expect("event");
    let expected = UpstreamEvent::Closed(Some(CloseFrame {
        code: 4000,
        reason: "bye".to_owned(),
    }));
    assert_eq!(event, expected);
    hold.send(()).expect("the test lets the session end");
}

#[tokio::test]
async fn upstream_peer_close_without_a_code_is_1005() {
    let (hold, hold_receiver) = oneshot::channel();
    let provider = provider_server(move |socket| -> SessionFuture {
        Box::pin(send_close_session(socket, None, hold_receiver))
    })
    .await;
    let socket = connector(&[])
        .connect(
            &websocket_url(provider.address, "/realtime"),
            &IndexMap::new(),
        )
        .await
        .expect("connect");
    let event = timeout(Duration::from_secs(5), socket.recv())
        .await
        .expect("deadline")
        .expect("event");
    let expected = UpstreamEvent::Closed(Some(CloseFrame {
        code: 1005,
        reason: String::new(),
    }));
    assert_eq!(event, expected);
    hold.send(()).expect("the test lets the session end");
}

#[tokio::test]
async fn upstream_stream_end_without_a_close_is_no_close() {
    let provider = provider_server(drop_session).await;
    let socket = connector(&[])
        .connect(
            &websocket_url(provider.address, "/realtime"),
            &IndexMap::new(),
        )
        .await
        .expect("connect");
    let event = timeout(Duration::from_secs(5), socket.recv())
        .await
        .expect("deadline")
        .expect("event");
    assert_eq!(event, UpstreamEvent::Closed(None));
}

#[tokio::test]
async fn upstream_sends_text_binary_and_a_normal_close() {
    let (seen, seen_receiver) = oneshot::channel();
    let provider = provider_server(move |socket| -> SessionFuture {
        Box::pin(record_frames_session(socket, seen))
    })
    .await;
    let socket = connector(&[])
        .connect(
            &websocket_url(provider.address, "/realtime"),
            &IndexMap::new(),
        )
        .await
        .expect("connect");
    socket.send_text("hello").await.expect("text");
    socket
        .send_bytes(Bytes::from_static(&[1, 2]))
        .await
        .expect("binary");
    socket.close().await.expect("close");
    let frames = timeout(Duration::from_secs(5), seen_receiver)
        .await
        .expect("provider")
        .expect("frames");
    let expected = vec![
        "text:hello".to_owned(),
        "binary:2".to_owned(),
        "close:1000:".to_owned(),
    ];
    assert_eq!(frames, expected);
}

#[tokio::test]
async fn upstream_messages_at_the_cap_are_delivered() {
    let (hold, hold_receiver) = oneshot::channel();
    let provider = provider_server(move |socket| -> SessionFuture {
        Box::pin(send_binary_session(socket, MESSAGE_CAP, hold_receiver))
    })
    .await;
    let socket = connector(&[])
        .connect(
            &websocket_url(provider.address, "/realtime"),
            &IndexMap::new(),
        )
        .await
        .expect("connect");
    let event = timeout(Duration::from_secs(10), socket.recv())
        .await
        .expect("deadline")
        .expect("event");
    let UpstreamEvent::Binary(bytes) = event else {
        panic!("expected a binary message");
    };
    assert_eq!(bytes.len(), MESSAGE_CAP);
    hold.send(()).expect("the test lets the session end");
}

#[tokio::test]
async fn upstream_messages_over_the_cap_close_with_1009() {
    let (closed, closed_receiver) = oneshot::channel();
    let provider = provider_server(move |socket| -> SessionFuture {
        Box::pin(oversized_close_session(socket, OVER_CAP, closed))
    })
    .await;
    let socket = connector(&[])
        .connect(
            &websocket_url(provider.address, "/realtime"),
            &IndexMap::new(),
        )
        .await
        .expect("connect");
    let event = timeout(Duration::from_secs(10), socket.recv())
        .await
        .expect("deadline");
    assert_eq!(event, Ok(UpstreamEvent::Closed(None)));
    let (code, reason) = timeout(Duration::from_secs(5), closed_receiver)
        .await
        .expect("provider")
        .expect("close recorded");
    assert_eq!(code, 1009);
    assert_eq!(reason, "message too big");
}

#[tokio::test]
async fn upstream_missing_pong_fails_receive_and_closes_1011() {
    let (pong, pong_receiver) = oneshot::channel();
    let (release, release_receiver) = oneshot::channel();
    let (closed, closed_receiver) = oneshot::channel();
    let provider = provider_server(move |socket| -> SessionFuture {
        Box::pin(silent_session(socket, pong, release_receiver, closed))
    })
    .await;
    let socket = connector(&[])
        .connect(
            &websocket_url(provider.address, "/realtime"),
            &IndexMap::new(),
        )
        .await
        .expect("connect");
    let (outcome, _socket) = recv_with_a_missed_pong(socket).await;
    let error = outcome.err().expect("recv fails");
    assert!(error.message.contains("keepalive"));
    tokio::time::resume();
    release.send(()).expect("the test ends the silence");
    timeout(Duration::from_secs(5), pong_receiver)
        .await
        .expect("ping")
        .expect("pong recorded");
    let (code, reason) = timeout(Duration::from_secs(5), closed_receiver)
        .await
        .expect("close")
        .expect("close recorded");
    assert_eq!(code, 1011);
    assert_eq!(reason, "keepalive ping timeout");
}

#[tokio::test]
async fn upstream_forward_proxy_status_is_a_failure() {
    let proxy = recording_proxy().await;
    let route = format!("http://127.0.0.1:{}", proxy.address.port());
    let target = Url::parse("ws://example.invalid/realtime").expect("url");
    let error = connector(&[("WS_PROXY", route.as_str())])
        .connect(&target, &IndexMap::new())
        .await
        .err()
        .expect("proxy failure");
    let ConnectError::Failed(message) = error else {
        panic!("expected a failed connect");
    };
    assert!(message.contains("502"));
    let line = timeout(Duration::from_secs(5), proxy.request_line)
        .await
        .expect("proxy")
        .expect("connect line");
    assert_eq!(line, "CONNECT example.invalid:80 HTTP/1.1");
}

#[tokio::test]
async fn upstream_socks_proxy_is_refused() {
    let target = Url::parse("ws://example.invalid/realtime").expect("url");
    let error = connector(&[("SOCKS_PROXY", "http://127.0.0.1:9")])
        .connect(&target, &IndexMap::new())
        .await
        .err()
        .expect("socks failure");
    let ConnectError::Failed(message) = error else {
        panic!("expected a failed connect");
    };
    assert!(message.contains("socks5h"));
}

#[tokio::test]
async fn upstream_invalid_proxy_is_refused() {
    let target = Url::parse("ws://example.invalid/realtime").expect("url");
    let error = connector(&[("WS_PROXY", "not a url")])
        .connect(&target, &IndexMap::new())
        .await
        .err()
        .expect("proxy failure");
    let ConnectError::Failed(message) = error else {
        panic!("expected a failed connect");
    };
    assert!(message.contains("the websocket proxy named ws is not valid"));
}
