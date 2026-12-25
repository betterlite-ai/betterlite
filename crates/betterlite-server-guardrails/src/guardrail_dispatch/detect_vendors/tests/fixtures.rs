use std::future::IntoFuture as _;
use std::io;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse as _, Response};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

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
    pub(super) seen: Arc<Mutex<Vec<Seen>>>,
    gate: Option<Arc<Semaphore>>,
    pub(super) _server: JoinSet<io::Result<()>>,
}

impl Fixture {
    pub(super) fn requests(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    pub(super) fn recorded(&self) -> Vec<Seen> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|entry| Seen {
                path: entry.path.clone(),
                authorization: entry.authorization.clone(),
                headers: entry.headers.clone(),
                body: entry.body.clone(),
            })
            .collect()
    }

    pub(super) fn release(&self) {
        if let Some(gate) = &self.gate {
            gate.add_permits(1);
        }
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

async fn start(status: u16, body: &str, gated: bool) -> Fixture {
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&seen);
    let canned = body.to_owned();
    let gate = gated.then(|| Arc::new(Semaphore::new(0)));
    let held_gate = gate.clone();
    let answer = move |uri: Uri, headers: HeaderMap, payload: Bytes| {
        let entries = Arc::clone(&captured);
        let text = canned.clone();
        let wait = held_gate.clone();
        async move {
            record(&entries, &uri, &headers, &payload);
            if let Some(waiting_gate) = wait {
                let permit = waiting_gate.acquire_owned().await;
                drop(permit);
            }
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
        gate,
        _server: server,
    }
}

pub(super) async fn serve_ibm(status: u16, body: &str) -> Fixture {
    start(status, body, false).await
}

pub(super) async fn serve_lasso(status: u16, body: &str) -> Fixture {
    start(status, body, false).await
}

pub(super) async fn serve_noma(status: u16, body: &str) -> Fixture {
    start(status, body, false).await
}

pub(super) async fn serve_noma_gated(status: u16, body: &str) -> Fixture {
    start(status, body, true).await
}

pub(super) async fn serve_pangea(status: u16, body: &str) -> Fixture {
    start(status, body, false).await
}

pub(super) async fn serve_guardrails_ai(status: u16, body: &str) -> Fixture {
    start(status, body, false).await
}

pub(super) async fn serve_repello(status: u16, body: &str) -> Fixture {
    start(status, body, false).await
}
