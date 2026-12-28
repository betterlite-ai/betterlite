#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::{Router, routing::post};
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::TlsPolicy;
use betterlite_mcp::client::cleanup::http_client::Transport as _;
use betterlite_mcp::client::cleanup::recording::ResponseBody as _;
use betterlite_mcp::client::http_transport::capture::Exchange;
use betterlite_mcp::client::http_transport::request::McpHttpRequest;
use betterlite_mcp::client::http_transport::send::{HttpBase, McpHttpTransport};
use betterlite_mcp::client::sessions::factory::{AuthSource, HttpClientConfig, TlsSettings};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use bytes::Bytes;
use futures_util::{StreamExt as _, stream};
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::Instant;
use url::Url;

use super::ServerErrorCapture;
use crate::routes::tests::empty_config;

fn adapter() -> ServerErrorCapture {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    ServerErrorCapture {
        redactor: Arc::new(redactor),
    }
}

fn exchange() -> Exchange {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static("Bearer orchid"));
    Exchange {
        method: Method::POST,
        url: Url::parse("https://example.test/mcp?key=tulip").unwrap(),
        request_headers: headers,
        request_body: Bytes::from_static(br#"{"password":"daisy"}"#),
        status: 401,
        response_headers: HeaderMap::new(),
    }
}

#[tokio::test]
async fn masks_request_secrets() {
    let bytes = br#"{"message":"orchid tulip daisy"}"#.to_vec();
    let chunks = stream::iter([Ok::<_, ()>(bytes.clone())]);
    let captured = adapter().read(exchange(), chunks).await;
    assert_eq!(captured.retained, bytes);
    assert_eq!(
        captured.preview,
        r#"{"message":"REDACTED REDACTED REDACTED"}"#
    );
}

#[tokio::test]
async fn exact_limit_keeps_the_preview() {
    let mut bytes = br#"{"message":"orchid"}"#.to_vec();
    bytes.resize(0x4000, b' ');
    let chunks = stream::iter([Ok::<_, ()>(bytes.clone())]);
    let captured = adapter().read(exchange(), chunks).await;
    assert_eq!(captured.retained, bytes);
    assert_eq!(captured.preview, r#"{"message":"REDACTED"}"#);
}

#[tokio::test]
async fn uses_response_content_type() {
    let mut sent = exchange();
    sent.response_headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    let chunks = stream::iter([Ok::<_, ()>(b"message=orchid".to_vec())]);
    let captured = adapter().read(sent, chunks).await;
    assert_eq!(captured.preview, "message=REDACTED");
    assert_eq!(captured.retained.as_slice(), b"message=orchid");
}

#[tokio::test(start_paused = true)]
async fn timeout_discards_partial_body() {
    let chunks = stream::iter([Ok::<_, ()>(vec![1_u8])]).chain(stream::pending());
    let start = Instant::now();
    let captured = adapter().read(exchange(), chunks).await;
    assert_eq!(start.elapsed(), Duration::from_secs(1));
    assert!(captured.retained.is_empty());
    assert_eq!(captured.preview, "(unavailable: error body read failed)");
}

#[tokio::test]
async fn read_error_discards_prefix() {
    let chunks = stream::iter([Ok(vec![1_u8]), Err(())]);
    let captured = adapter().read(exchange(), chunks).await;
    assert!(captured.retained.is_empty());
    assert_eq!(captured.preview, "(unavailable: error body read failed)");
}

#[tokio::test]
async fn invalid_url_hides_preview() {
    let mut sent = exchange();
    sent.url.set_path(&"x".repeat(0x0001_0000));
    let bytes = br#"{"message":"orchid"}"#.to_vec();
    let chunks = stream::iter([Ok::<_, ()>(bytes.clone())]);
    let captured = adapter().read(sent, chunks).await;
    assert_eq!(
        captured.preview,
        "(omitted: request credentials unavailable)"
    );
    assert_eq!(captured.retained, bytes);
}

#[tokio::test]
async fn success_is_left_unread() {
    let mut sent = exchange();
    sent.status = 200;
    let chunks = stream::iter([Ok::<_, ()>(b"ok".to_vec())]);
    let captured = adapter().read(sent, chunks).await;
    assert!(captured.preview.is_empty());
    assert!(captured.retained.is_empty());
}

fn transport() -> McpHttpTransport {
    let config = empty_config();
    let env = BTreeMap::new();
    let base = HttpBase {
        proxy: Arc::new(ProxyPolicy::resolve(&config.litellm_settings.proxy_trust, &env).unwrap()),
        tls: TlsPolicy::resolve(&config, &env, None).unwrap(),
    };
    let settings = HttpClientConfig {
        headers: BTreeMap::new(),
        timeout: Duration::from_secs(5),
        tls: TlsSettings::from_policy(&base.tls),
        auth: AuthSource::None,
        credential: None,
        follow_redirects: true,
        redirect_guard: None,
        capture_error_responses: true,
    };
    McpHttpTransport::new(&settings, &base, Arc::new(adapter())).unwrap()
}

#[tokio::test]
async fn retry_reads_capped_prefix() {
    let mut prefix = vec![b'a'; 0x4000];
    prefix.push(b'b');
    let mut body = prefix.clone();
    body.push(b'c');
    let router = Router::new().route(
        "/mcp",
        post(move || async move { (StatusCode::UNAUTHORIZED, body) }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, router).await });
    let sent = exchange();
    let request = McpHttpRequest {
        method: sent.method,
        url: Url::parse(&format!("http://{address}/mcp")).unwrap(),
        headers: sent.request_headers,
        body: sent.request_body,
        read_timeout: None,
    };
    let mut response = transport().send(request, true).await.unwrap();
    assert_eq!(response.status, 401);
    assert_eq!(response.body.read_all().await.unwrap(), prefix);
    assert_eq!(
        response.capture.unwrap().preview,
        "(omitted: body exceeds capture limit)"
    );
    tasks.shutdown().await;
}
