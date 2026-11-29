use std::sync::Arc;
use std::time::Duration;

use axum::http::Method;
use http::header::HeaderValue;
use http::{HeaderMap, StatusCode};
use secrecy::ExposeSecret;

use crate::aws::request_signing::{AwsTransport as _, TransportError, TransportRequest};
use crate::secret_read_dispatch::aws_http::AwsHttpTransport;
use crate::secret_read_dispatch::http_transport::{HttpExchange, HttpMethod, RequestHeader};
use crate::secret_read_dispatch::reqwest_exchange::ReqwestExchange;

use super::exchange::{reply, scripted};
use super::http_server::{Recorded, serve_fixed};

const BODY: &[u8] = br#"{"SecretId":"my/secret"}"#;
const AUTHORIZATION: &str = "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20240305/us-east-1/secretsmanager/aws4_request, SignedHeaders=content-type;host;x-amz-date;x-amz-target, Signature=abc";

fn headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("authorization", HeaderValue::from_static(AUTHORIZATION));
    headers.insert(
        "content-type",
        HeaderValue::from_static("application/x-amz-json-1.1"),
    );
    headers.insert("x-amz-date", HeaderValue::from_static("20240305T123045Z"));
    headers.insert(
        "x-amz-target",
        HeaderValue::from_static("secretsmanager.GetSecretValue"),
    );
    headers
}

fn exchange() -> Arc<dyn HttpExchange> {
    Arc::new(ReqwestExchange::default())
}

fn header<'record>(request: &'record Recorded, name: &str) -> Option<&'record str> {
    request.headers.get(name)?.to_str().ok()
}

#[tokio::test]
async fn aws_http_transport_posts_the_signed_request() {
    let (server, recorder) = serve_fixed(200, "{\"SecretString\":\"value\"}");
    let transport = AwsHttpTransport {
        exchange: exchange(),
    };
    let url = server.url("/");
    let response = transport
        .post(TransportRequest {
            url: &url,
            headers: headers(),
            body: BODY,
            timeout: Duration::from_secs(5),
            max_response_bytes: 1024,
        })
        .await
        .expect("a successful reply");
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.body, br#"{"SecretString":"value"}"#);
    let requests = recorder.all();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, Method::POST);
    assert_eq!(header(&requests[0], "authorization"), Some(AUTHORIZATION));
    assert_eq!(
        header(&requests[0], "x-amz-target"),
        Some("secretsmanager.GetSecretValue")
    );
    assert_eq!(
        header(&requests[0], "content-type"),
        Some("application/x-amz-json-1.1")
    );
    assert_eq!(requests[0].body, "{\"SecretId\":\"my/secret\"}");
}

#[tokio::test]
async fn aws_http_transport_refuses_a_large_reply() {
    let (exchange, _recorder) = scripted(vec![Ok(reply(200, &[b'x'; 64]))]);
    let transport = AwsHttpTransport { exchange };
    let error = transport
        .post(TransportRequest {
            url: "https://secretsmanager.us-east-1.amazonaws.com",
            headers: headers(),
            body: BODY,
            timeout: Duration::from_secs(5),
            max_response_bytes: 16,
        })
        .await
        .expect_err("an oversize reply should fail");
    assert!(matches!(error, TransportError::ResponseTooLarge));
}

// The signer writes the session token as a credential header, so the transport carries it as a secret
#[tokio::test]
async fn aws_http_transport_keeps_the_session_token_secret() {
    let (exchange, recorder) = scripted(vec![Ok(reply(200, b"{}"))]);
    let transport = AwsHttpTransport { exchange };
    let mut request_headers = headers();
    request_headers.insert(
        "x-amz-security-token",
        HeaderValue::from_static("session-token"),
    );
    transport
        .post(TransportRequest {
            url: "https://secretsmanager.us-east-1.amazonaws.com",
            headers: request_headers,
            body: BODY,
            timeout: Duration::from_secs(5),
            max_response_bytes: 1024,
        })
        .await
        .expect("a successful reply");
    let requests = recorder.requests();
    let token = requests[0]
        .headers
        .iter()
        .find(|(name, _)| *name == "x-amz-security-token")
        .map(|(_, value)| value);
    assert!(matches!(token, Some(RequestHeader::Secret(_))));
}

// A reply that fills the limit exactly is accepted, only a longer one is refused
#[tokio::test]
async fn aws_http_transport_accepts_a_reply_at_the_limit() {
    let (exchange, _recorder) = scripted(vec![Ok(reply(200, b"{}"))]);
    let transport = AwsHttpTransport { exchange };
    let response = transport
        .post(TransportRequest {
            url: "https://secretsmanager.us-east-1.amazonaws.com",
            headers: headers(),
            body: BODY,
            timeout: Duration::from_secs(5),
            max_response_bytes: 2,
        })
        .await
        .expect("a reply at the size limit is accepted");
    assert_eq!(response.body, b"{}");
}

// A redirect would carry the signature to another host, so the transport never follows one
#[tokio::test]
async fn aws_http_transport_keeps_the_signature_off_a_redirect() {
    let (exchange, recorder) = scripted(vec![Ok(reply(200, b"{}"))]);
    let transport = AwsHttpTransport { exchange };
    transport
        .post(TransportRequest {
            url: "https://secretsmanager.us-east-1.amazonaws.com",
            headers: headers(),
            body: BODY,
            timeout: Duration::from_secs(5),
            max_response_bytes: 1024,
        })
        .await
        .expect("a successful reply");
    let requests = recorder.requests();
    let request = &requests[0];
    assert_eq!(request.method, HttpMethod::Post);
    assert!(!request.follow_redirects);
    assert_eq!(request.max_response_bytes, 1024);
    assert_eq!(
        request.url,
        "https://secretsmanager.us-east-1.amazonaws.com"
    );
    let authorization = request
        .headers
        .iter()
        .find(|(name, _)| *name == "authorization")
        .map(|(_, value)| value);
    assert!(matches!(authorization, Some(RequestHeader::Secret(_))));
    assert_eq!(
        request.body.as_ref().map(ExposeSecret::expose_secret),
        Some("{\"SecretId\":\"my/secret\"}")
    );
}
