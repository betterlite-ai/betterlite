use std::collections::BTreeMap;
use std::future::IntoFuture as _;
use std::io;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use futures_util::{SinkExt as _, Stream, StreamExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::handshake::server::{
    Callback, ErrorResponse, Request, Response as HandshakeResponse,
};
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

#[derive(Clone)]
pub(super) struct Seen {
    pub(super) path: String,
    pub(super) authorization: Option<String>,
    pub(super) headers: HeaderMap,
    pub(super) body: String,
}

impl Seen {
    pub(super) fn header(&self, name: &str) -> Option<&str> {
        let value = self.headers.get(name)?;
        value.to_str().ok()
    }
}

pub(super) struct Fixture {
    pub(super) base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    pub(super) _server: JoinSet<io::Result<()>>,
}

impl Fixture {
    pub(super) fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    pub(super) fn recorded(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }
}

fn record(seen: &Arc<Mutex<Vec<Seen>>>, uri: &Uri, headers: &HeaderMap, body: &Bytes) {
    seen.lock().unwrap().push(Seen {
        path: uri.path().to_owned(),
        authorization: headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned),
        headers: headers.clone(),
        body: String::from_utf8(body.to_vec()).unwrap(),
    });
}

fn reply(status: u16, body: &str) -> Response {
    let code = StatusCode::from_u16(status).unwrap();
    (
        code,
        [("content-type", "application/json")],
        body.to_owned(),
    )
        .into_response()
}

async fn start(status: u16, body: &str) -> Fixture {
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&seen);
    let canned = body.to_owned();
    let answer = move |uri: Uri, headers: HeaderMap, payload: Bytes| {
        let entries = Arc::clone(&captured);
        let text = canned.clone();
        async move {
            record(&entries, &uri, &headers, &payload);
            reply(status, &text)
        }
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let mut server = JoinSet::new();
    server.spawn(axum::serve(listener, Router::new().fallback(answer)).into_future());
    Fixture {
        base,
        seen,
        _server: server,
    }
}

pub(super) async fn serve_aim(status: u16, body: &str) -> Fixture {
    start(status, body).await
}

pub(super) async fn serve_aporia(status: u16, body: &str) -> Fixture {
    start(status, body).await
}

pub(super) async fn serve_cato(status: u16, body: &str) -> Fixture {
    start(status, body).await
}

pub(super) async fn serve_dynamoai(status: u16, body: &str) -> Fixture {
    start(status, body).await
}

pub(super) async fn serve_enkryptai(status: u16, body: &str) -> Fixture {
    start(status, body).await
}

pub(super) async fn serve_javelin(status: u16, body: &str) -> Fixture {
    start(status, body).await
}

#[derive(Default)]
struct SocketState {
    path: String,
    headers: BTreeMap<String, String>,
    received: Vec<String>,
}

pub(super) struct SocketFixture {
    pub(super) base: String,
    state: Arc<Mutex<SocketState>>,
    pub(super) _server: JoinSet<()>,
}

impl SocketFixture {
    pub(super) fn path(&self) -> String {
        self.state.lock().unwrap().path.clone()
    }

    pub(super) fn header(&self, name: &str) -> Option<String> {
        self.state.lock().unwrap().headers.get(name).cloned()
    }

    pub(super) fn received(&self) -> Vec<String> {
        self.state.lock().unwrap().received.clone()
    }
}

struct Handshake {
    state: Arc<Mutex<SocketState>>,
}

impl Callback for Handshake {
    fn on_request(
        self,
        request: &Request,
        response: HandshakeResponse,
    ) -> Result<HandshakeResponse, ErrorResponse> {
        let mut state = self.state.lock().unwrap();
        state.path = request.uri().path().to_owned();
        for (name, raw) in request.headers() {
            if let Ok(value) = raw.to_str() {
                state
                    .headers
                    .insert(name.as_str().to_owned(), value.to_owned());
            }
        }
        Ok(response)
    }
}

fn done_frame(text: &str) -> bool {
    text.replace(' ', "") == r#"{"done":true}"#
}

async fn read_until_done<S>(socket: &mut S) -> Vec<String>
where
    S: Stream<Item = Result<Message, WsError>> + Unpin,
{
    let mut received = Vec::new();
    while let Some(message) = socket.next().await {
        match message {
            Ok(Message::Text(text)) => {
                let text = text.as_str().to_owned();
                let finished = done_frame(&text);
                received.push(text);
                if finished {
                    break;
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    received
}

async fn serve_socket(listener: TcpListener, frames: Vec<String>, state: Arc<Mutex<SocketState>>) {
    let (stream, _peer) = listener.accept().await.unwrap();
    let mut socket = accept_hdr_async(
        stream,
        Handshake {
            state: Arc::clone(&state),
        },
    )
    .await
    .unwrap();
    let received = read_until_done(&mut socket).await;
    state.lock().unwrap().received = received;
    for frame in frames {
        socket
            .send(Message::Text(Utf8Bytes::from(frame)))
            .await
            .unwrap();
    }
    while let Some(message) = socket.next().await {
        if let Ok(Message::Text(text)) = message {
            state
                .lock()
                .unwrap()
                .received
                .push(text.as_str().to_owned());
        }
    }
}

async fn start_socket(frames: Vec<String>) -> SocketFixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let state = Arc::new(Mutex::new(SocketState::default()));
    let mut server = JoinSet::new();
    server.spawn(serve_socket(listener, frames, Arc::clone(&state)));
    SocketFixture {
        base,
        state,
        _server: server,
    }
}

pub(super) async fn serve_aim_socket(frames: &[&str]) -> SocketFixture {
    let owned = frames
        .iter()
        .copied()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    start_socket(owned).await
}

pub(super) async fn serve_cato_socket(frames: &[&str]) -> SocketFixture {
    let owned = frames
        .iter()
        .copied()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    start_socket(owned).await
}
