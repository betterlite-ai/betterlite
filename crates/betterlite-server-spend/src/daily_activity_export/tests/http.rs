use std::io;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use betterlite_server_base::auth_context::AuthContext;
use futures_util::{Stream, StreamExt as _};
use tower::ServiceExt as _;

pub(super) async fn collect_chunks<S>(stream: S) -> Vec<Result<String, String>>
where
    S: Stream<Item = Result<Bytes, io::Error>>,
{
    let mut pinned = Box::pin(stream);
    let mut collected = Vec::new();
    while let Some(item) = pinned.next().await {
        let text = match item {
            Ok(bytes) => Ok(String::from_utf8(bytes.to_vec()).expect("the chunk text")),
            Err(error) => Err(error.to_string()),
        };
        collected.push(text);
    }
    collected
}

pub(super) async fn send(
    app: Router,
    caller: Option<&AuthContext>,
    method: Method,
    uri: &str,
) -> Response {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("the request builds");
    if let Some(context) = caller {
        request.extensions_mut().insert(context.clone());
    }
    app.oneshot(request).await.expect("the router answers")
}

pub(super) struct Reply {
    pub(super) status: StatusCode,
    pub(super) headers: HeaderMap,
    pub(super) body: String,
}

pub(super) async fn get(app: Router, caller: Option<&AuthContext>, uri: &str) -> Reply {
    let response = send(app, caller, Method::GET, uri).await;
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    Reply {
        status,
        headers,
        body: String::from_utf8(body.to_vec()).expect("the response is UTF-8"),
    }
}

pub(super) fn header<'reply>(reply: &'reply Reply, name: &str) -> &'reply str {
    reply
        .headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .expect("the header")
}
