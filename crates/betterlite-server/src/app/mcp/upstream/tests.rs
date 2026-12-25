#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::response::Response;
use axum::routing::post;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::{TlsPolicy, Verification};
use betterlite_config::types::ProxyTrust;
use betterlite_mcp::client::cleanup::http_client::{HttpResponse, ResponseHead, Transport as _};
use betterlite_mcp::client::cleanup::recording::ResponseBody as _;
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::http_transport::request::McpHttpRequest;
use betterlite_mcp::client::http_transport::send::{HttpBase, HttpBody, McpHttpTransport};
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::factory::{
    AuthSource, HttpClientConfig, TlsSettings, TlsVerification,
};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_redact::structured::REDACTED;
use betterlite_server_mcp::mcp::debug::preview::{
    BODY_CAPTURE_BYTES, describe_upstream_http_failure,
};
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use url::Url;

use super::capture::ServerErrorCapture;

const TOKEN: &str = "mcp-upstream-7f3a9c41d2";

struct Upstream {
    url: Url,
    _tasks: JoinSet<()>,
}

async fn upstream(reply: fn() -> Response) -> Upstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let application = Router::new().route("/mcp", post(move || async move { reply() }));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, application).await.unwrap();
    });
    Upstream {
        url: Url::parse(&format!("http://{address}/mcp?api_key={TOKEN}")).unwrap(),
        _tasks: tasks,
    }
}

fn redactor() -> Redactor {
    Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap()
}

fn transport() -> McpHttpTransport {
    let config = HttpClientConfig {
        headers: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        tls: TlsSettings {
            verification: TlsVerification::Enabled,
            ca_file: None,
        },
        auth: AuthSource::None,
        credential: None,
        follow_redirects: true,
        redirect_guard: None,
        capture_error_responses: true,
    };
    let base = HttpBase {
        proxy: Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap()),
        tls: TlsPolicy {
            verification: Verification::Enabled,
            ca_file: None,
            certificate: None,
            http2: false,
            ecdh_curve: None,
            user_agent: "betterlite-test".to_owned(),
        },
    };
    let capture = ServerErrorCapture {
        redactor: Arc::new(redactor()),
    };
    McpHttpTransport::new(&config, &base, Arc::new(capture)).unwrap()
}

async fn post_to(upstream: &Upstream) -> HttpResponse<HttpBody> {
    let mut headers = HeaderMap::new();
    let bearer = HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap();
    headers.insert(AUTHORIZATION, bearer);
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let request = McpHttpRequest {
        method: Method::POST,
        url: upstream.url.clone(),
        headers,
        body: Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#),
        read_timeout: None,
    };
    transport().send(request, false).await.unwrap()
}

fn answer(status: StatusCode, content_type: &str, body: Body) -> Response {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, content_type)
        .body(body)
        .unwrap()
}

fn oversized() -> Response {
    let body = Body::from(vec![b'x'; 20_000]);
    answer(StatusCode::UNAUTHORIZED, "text/plain", body)
}

fn refusal() -> Response {
    let body = Body::from(format!(r#"{{"error":"the token {TOKEN} is not allowed"}}"#));
    answer(StatusCode::FORBIDDEN, "application/json", body)
}

fn stalled() -> Response {
    let first = stream::iter([Ok::<Bytes, io::Error>(Bytes::from_static(b"{\"error\":"))]);
    let body = Body::from_stream(first.chain(stream::pending()));
    answer(StatusCode::INTERNAL_SERVER_ERROR, "application/json", body)
}

#[tokio::test]
async fn capture_keeps_the_first_bytes_past_the_preview_limit() {
    let upstream = upstream(oversized).await;
    let mut response = post_to(&upstream).await;
    let retained = response.body.read_all().await.unwrap();
    assert_eq!(retained.len(), BODY_CAPTURE_BYTES.saturating_add(1));
    assert_eq!(
        response.capture.unwrap().preview,
        "(omitted: body exceeds capture limit)"
    );
}

#[tokio::test]
async fn capture_masks_the_request_bearer_token_in_the_preview() {
    let upstream = upstream(refusal).await;
    let mut response = post_to(&upstream).await;
    let retained = response.body.read_all().await.unwrap();
    assert!(
        retained
            .windows(TOKEN.len())
            .any(|part| part == TOKEN.as_bytes())
    );
    let preview = response.capture.unwrap().preview;
    assert!(preview.contains(REDACTED));
    assert!(!preview.contains(TOKEN));
}

#[tokio::test]
async fn capture_gives_up_on_a_stalled_body_with_nothing_retained() {
    let upstream = upstream(stalled).await;
    let mut response = post_to(&upstream).await;
    assert!(response.body.read_all().await.unwrap().is_empty());
    assert_eq!(
        response.capture.unwrap().preview,
        "(unavailable: error body read failed)"
    );
}

#[tokio::test]
async fn failure_walk_names_the_method_masked_url_and_status_of_a_refused_post() {
    let upstream = upstream(refusal).await;
    let response = post_to(&upstream).await;
    let head = ResponseHead {
        status: response.status,
        headers: response.headers,
        capture: response.capture,
    };
    let failure = SdkError::from(McpHttpError::Status(Box::new(head)));
    let described = describe_upstream_http_failure(&failure, &redactor()).unwrap();
    let port = upstream.url.port().unwrap();
    let expected = format!("POST http://127.0.0.1:{port}/ -> HTTP 403 | ");
    assert!(described.starts_with(&expected), "{described}");
    assert!(described.contains(REDACTED));
    assert!(!described.contains(TOKEN));
}
