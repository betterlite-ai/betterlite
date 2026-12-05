#![cfg(test)]

use std::any::TypeId;
use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use crate::client::cleanup::failure::ReadTimeout;
use crate::mcp_preview::connection_error_message::connection_error_message;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use http::{HeaderMap, HeaderValue};
use rmcp::ServiceError;
use rmcp::transport::DynamicTransportError;
use rstest::rstest;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use uuid::Uuid;

use super::known_connection_error_message;
use crate::client::cleanup::http_client::ResponseHead;
use crate::client::http_transport::error::McpHttpError;
use crate::client::sdk_transport::error::SdkError;
use crate::client::sessions::error::McpFailure;
use crate::credential_contracts::errors::CredError;

#[rstest]
#[case::credentials(CredError::UrlCredentialsNotAllowed, "Basic authentication")]
#[case::deadline(ReadTimeout { message: String::new() }, "within 30s")]
#[case::header(HeaderValue::from_bytes(b"bad\n").unwrap_err(), "malformed")]
#[case::unreachable(io::Error::from(io::ErrorKind::ConnectionRefused), "unreachable")]
#[case::timeout(HttpError::Timeout, "timed out")]
#[case::status(McpHttpError::Status(Box::new(ResponseHead { status: 401, headers: HeaderMap::new(), capture: None })), "HTTP 401")]
#[case::interrupted(io::Error::from(io::ErrorKind::ConnectionReset), "interrupted")]
#[case::content(SdkError::ContentType { got: String::new() }, "unsupported content type")]
#[case::invalid(ServiceError::UnexpectedResponse, "invalid MCP response")]
#[case::parse(McpFailure { code: -32700, message: String::new(), context: None }, "JSON-RPC code -32700")]
#[case::closed(ServiceError::TransportClosed, "closed before")]
#[case::terminated(McpFailure { code: 32600, message: "Session terminated".to_owned(), context: None }, "session was terminated")]
#[case::rpc(McpFailure { code: 42, message: String::new(), context: None }, "JSON-RPC code 42")]
#[case::service(ServiceError::Timeout { timeout: Duration::ZERO }, "within 30s")]
#[case::connect(McpHttpError::Connect(HttpError::Timeout), "unreachable")]
#[case::request(McpHttpError::Request(HttpError::Timeout), "interrupted")]
fn known_messages<Source>(#[case] source: Source, #[case] phrase: &str)
where
    Source: Error + 'static,
{
    let message = known_connection_error_message(&source, None, Duration::from_secs(30)).unwrap();
    assert!(message.contains(phrase));
}

#[test]
fn headers_and_status_are_typed() {
    let invalid = HeaderValue::from_bytes(b"secret\n").unwrap_err();
    let message = known_connection_error_message(&invalid, None, Duration::ZERO).unwrap();
    assert!(message.contains("malformed"));
    let response = McpHttpError::Status(Box::new(ResponseHead {
        status: 503,
        headers: HeaderMap::new(),
        capture: None,
    }));
    assert_eq!(
        known_connection_error_message(&response, None, Duration::ZERO).unwrap(),
        "Failed to connect to MCP server: it returned HTTP 503."
    );
}

#[test]
fn validates_protocol_without_arbitrary_json_classification() {
    let json = serde_json::from_str::<String>("{").unwrap_err();
    assert!(known_connection_error_message(&json, None, Duration::ZERO).is_none());
    let sdk = SdkError::Json(json);
    assert!(
        known_connection_error_message(&sdk, None, Duration::ZERO)
            .unwrap()
            .contains("invalid MCP response")
    );
    let unknown = io::Error::other("Unexpected content type: fake");
    assert!(known_connection_error_message(&unknown, None, Duration::ZERO).is_none());
    let credentials = Box::new(CredError::UrlCredentialsNotAllowed);
    assert!(
        connection_error_message(&credentials, None, Duration::ZERO, Uuid::nil())
            .contains("Basic authentication")
    );
}

#[rstest]
#[case::connect(McpHttpError::Connect(HttpError::Timeout), "unreachable")]
#[case::status(McpHttpError::Status(Box::new(ResponseHead { status: 401, headers: HeaderMap::new(), capture: None })), "HTTP 401")]
#[case::timeout(McpHttpError::Timeout(HttpError::Timeout), "timed out")]
fn transport_send_errors(#[case] error: McpHttpError, #[case] expected: &str) {
    let dynamic = DynamicTransportError::from_parts(
        "streamable-http",
        TypeId::of::<()>(),
        Box::new(SdkError::from(error)),
    );
    let source = SdkError::Service(ServiceError::TransportSend(dynamic));
    let message = connection_error_message(&source, None, Duration::ZERO, Uuid::nil());
    assert!(message.contains(expected));
    assert!(!message.contains("reference"));
}

#[tokio::test]
async fn real_http_protocol_failure_is_interrupted() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let (mut socket, _address) = listener.accept().await.unwrap();
        let mut buffer = [0_u8; 1024];
        let received = socket.read(&mut buffer).await.unwrap();
        assert!(received > 0);
        socket
            .write_all(b"invalid HTTP response\r\n\r\n")
            .await
            .unwrap();
    });
    let policy = Arc::new(ProxyPolicy {
        no_proxy: String::new(),
        primary: BTreeMap::new(),
        fallback: BTreeMap::new(),
        warnings: Vec::new(),
    });
    let client = ProxiedClient::outbound(&policy).unwrap();
    let error = client
        .client
        .get(format!("http://{address}/"))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .unwrap_err();
    let source = HttpError::Request(error);
    assert!(
        known_connection_error_message(&source, None, Duration::ZERO)
            .unwrap()
            .contains("interrupted")
    );
    tasks.join_next().await.unwrap().unwrap();
}
