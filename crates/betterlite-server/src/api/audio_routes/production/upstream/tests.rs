#![cfg(test)]

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

#[derive(Clone)]
pub(crate) struct Captured {
    pub(crate) path: String,
    pub(crate) query: Option<String>,
    pub(crate) headers: HeaderMap,
    pub(crate) body: Vec<u8>,
}

#[derive(Clone)]
pub(crate) struct Upstream {
    pub(crate) calls: Arc<Mutex<Vec<Captured>>>,
    pub(crate) status: StatusCode,
    pub(crate) body: &'static str,
    pub(crate) media: &'static str,
    pub(crate) location: Option<&'static str>,
}

async fn respond(State(upstream): State<Upstream>, request: Request) -> Response {
    let path = request.uri().path().to_owned();
    let query = request.uri().query().map(str::to_owned);
    let headers = request.headers().clone();
    let body = to_bytes(request.into_body(), 1024 * 1024).await.unwrap();
    let response = match path.as_str() {
        "/v1/files" => r#"{"id":"file-id"}"#,
        "/v1/transcriptions" => r#"{"id":"trans-id"}"#,
        "/v1/transcriptions/trans-id" => r#"{"status":"completed"}"#,
        _ => upstream.body,
    };
    upstream.calls.lock().unwrap().push(Captured {
        path,
        query,
        headers,
        body: body.to_vec(),
    });
    let mut builder = Response::builder()
        .status(upstream.status)
        .header("content-type", upstream.media);
    if let Some(location) = upstream.location {
        builder = builder.header("location", location);
    }
    builder.body(Body::from(response)).unwrap()
}

pub(crate) async fn serve(upstream: Upstream) -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let router = Router::new().fallback(respond).with_state(upstream);
    let mut server = JoinSet::new();
    server.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (base, server)
}
