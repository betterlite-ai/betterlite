use std::future::IntoFuture as _;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::http::{HeaderMap, Uri};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::{Fixture, Seen, record, reply};

pub(crate) async fn serve(status: u16, reply_body: &str) -> Fixture {
    let seen: Arc<Mutex<Vec<Seen>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&seen);
    let canned = reply_body.to_owned();
    let answer = move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let entries = Arc::clone(&captured);
        let text = canned.clone();
        async move {
            record(&entries, &uri, &headers, &body);
            reply(status, &text, false)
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
