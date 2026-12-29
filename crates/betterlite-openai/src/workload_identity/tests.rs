#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::proxy::bypass::resolve_httpx;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse, base_builder};
use futures_util::FutureExt as _;
use http::header::AUTHORIZATION;
use http::{HeaderMap, HeaderValue, Method};
use rcgen::generate_simple_self_signed;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::Barrier;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig};
use url::Url;

use self::support::{Fixture, Reply, Script, answer, secret, token_reply};
use super::auth::WorkloadIdentityAuth;
use super::config::SdkCapability;
use super::error::WorkloadIdentityError;
use super::exchange::{exchange_request, token_from_response};
use super::transport::WorkloadIdentityTransport;

mod support;

mod cases;
mod corpus;
mod decoding;
mod failures;
mod flight;
mod flows;
mod registry;
mod resolution;
mod secrets;

#[rstest]
#[case::malformed("https", "HTTPS_PROXY", "https://proxy.example:bad", "InvalidProxyUrl")]
#[case::unsupported(
    "https",
    "HTTPS_PROXY",
    "ftp://proxy.example",
    "UnsupportedProxyScheme"
)]
#[case::control("https", "HTTPS_PROXY", "https://127.0.\t0.1:PORT", "InvalidProxyUrl")]
#[case::unused("https", "HTTP_PROXY", "https://proxy.example:bad", "InvalidProxyUrl")]
#[case::wide(
    "https",
    "HTTPS_PROXY",
    "https://proxy.example:99999",
    "InvalidProxyUrl"
)]
#[case::leading_zero("https", "HTTPS_PROXY", "https://127.0.0.01:PORT", "InvalidProxyUrl")]
#[case::idna(
    "https",
    "HTTPS_PROXY",
    "https://\u{ff50}roxy.example:PORT",
    "InvalidProxyUrl"
)]
#[case::context("https", "HTTP_PROXY", "http://a\u{b7}b.example", "InvalidProxyUrl")]
#[case::bad_empty("https", "HTTP_PROXY", "http://:bad", "InvalidProxyUrl")]
#[case::space("http", "HTTP_PROXY", "http://proxy host:8080", "InvalidProxyUrl")]
#[case::rewritten("http", "HTTP_PROXY", "http://127.1:8080", "InvalidProxyUrl")]
#[case::empty("http", "HTTP_PROXY", "http://:8080", "InvalidProxyUrl")]
#[case::braces(
    "http",
    "HTTP_PROXY",
    "http://proxy{test}.example:8080",
    "InvalidProxyUrl"
)]
#[case::scope(
    "https",
    "HTTP_PROXY",
    "http://[fe80::1%\u{3bb}]:3128",
    "InvalidProxyUrl"
)]
#[case::scoped_tls("https", "HTTPS_PROXY", "https://[::1%1]:PORT", "InvalidDnsNameError")]
#[tokio::test]
async fn invalid_exchange_proxy(
    #[case] scheme: &str,
    #[case] key: &str,
    #[case] proxy: &str,
    #[case] expected: &str,
) {
    let bind = if proxy.contains("[::1%") {
        "[::1]:0"
    } else {
        "127.0.0.1:0"
    };
    let listener = TcpListener::bind(bind).await.unwrap();
    let url = format!("{scheme}://{}/oauth/token", listener.local_addr().unwrap());
    let port = listener.local_addr().unwrap().port();
    let env = BTreeMap::from([(key.to_owned(), proxy.replace("PORT", &port.to_string()))]);
    let client = ProxiedClient::outbound(&Arc::new(resolve_httpx(&env))).unwrap();
    let request = exchange_request(&url, &secret("subject"), "idp", "sa").unwrap();
    let result = timeout(
        Duration::from_secs(2),
        WorkloadIdentityTransport::send_exchange(&client, request),
    )
    .await
    .unwrap();
    assert!(listener.accept().now_or_never().is_none());
    let Err(TransportError::Connect(source)) = result else {
        panic!("proxy configuration must produce a retryable connection error");
    };
    assert!(format!("{source:?}").contains(expected));
}

async fn capture_head<S>(socket: &mut S) -> String
where
    S: AsyncRead + Unpin,
{
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        assert!(bytes.len() < 8192);
        bytes.push(socket.read_u8().await.unwrap());
    }
    String::from_utf8(bytes).unwrap()
}

async fn capture_post<S>(mut socket: S, reply: &str) -> String
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let head = capture_head(&mut socket).await.to_ascii_lowercase();
    let size = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap();
    let mut body = vec![0_u8; size.parse().unwrap()];
    socket.read_exact(&mut body).await.unwrap();
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}",
        reply.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
    head
}

#[rstest]
#[case::direct(None)]
#[case::proxy(Some("127.0.0.1"))]
#[case::expanded(Some("[0:0:0:0:0:0:0:1]"))]
#[tokio::test]
async fn exchange_post_headers(#[case] proxy: Option<&str>) {
    let host = proxy.unwrap_or("127.0.0.1");
    let listener = TcpListener::bind(format!("{host}:0")).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let address = format!("http://{host}:{port}");
    let mut env = BTreeMap::new();
    let url = if proxy.is_some() {
        env.insert("HTTP_PROXY".to_owned(), address);
        "http://127.0.0.1:1/oauth/token".to_owned()
    } else {
        format!("{address}/oauth/token")
    };
    let policy = resolve_httpx(&env);
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let request = exchange_request(&url, &secret("subject"), "idp", "sa").unwrap();
    let (result, head) = timeout(Duration::from_secs(5), async {
        tokio::join!(
            WorkloadIdentityTransport::send_exchange(&client, request),
            async { capture_post(listener.accept().await.unwrap().0, "").await }
        )
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().status, 200);
    if proxy.is_some() {
        assert!(head.starts_with("post http://127.0.0.1:1/oauth/token "));
    }
    assert_exchange_headers(&head.replace("http://127.0.0.1:1", ""));
}

fn assert_exchange_headers(head: &str) {
    assert!(head.starts_with("post /oauth/token http/1.1\r\n"));
    assert!(head.lines().any(|line| line == "accept: */*"));
    assert!(head.lines().any(|line| line == "connection: keep-alive"));
    assert!(
        head.lines()
            .any(|line| line == "accept-encoding: gzip, deflate")
    );
    assert!(
        head.lines()
            .any(|line| line == "user-agent: python-httpx/0.28.1")
    );
    assert!(
        head.lines()
            .any(|line| line == "content-type: application/json")
    );
}

fn provider_tls() -> (TlsAcceptor, ClientConfig, String) {
    let signed = generate_simple_self_signed(vec![
        "127.0.0.1".to_owned(),
        "api.openai.com".to_owned(),
        "auth.openai.com".to_owned(),
    ])
    .unwrap();
    let crypto = Arc::new(aws_lc_rs::default_provider());
    let key = PrivatePkcs8KeyDer::from(signed.signing_key.serialize_der());
    let server = ServerConfig::builder_with_provider(Arc::clone(&crypto))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![signed.cert.der().clone()], PrivateKeyDer::Pkcs8(key))
        .unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(signed.cert.der().clone()).unwrap();
    let client = ClientConfig::builder_with_provider(crypto)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    (
        TlsAcceptor::from(Arc::new(server)),
        client,
        signed.cert.pem(),
    )
}

#[derive(Clone, Copy)]
enum Destination {
    Exchange,
    Provider,
}

async fn capture_tunnel(
    listener: TcpListener,
    tls: TlsAcceptor,
    destination: Destination,
) -> String {
    let (socket, _) = listener.accept().await.unwrap();
    let mut tunnel = tls.accept(socket).await.unwrap();
    let head = capture_head(&mut tunnel).await;
    let authorization = head.lines().find_map(|line| {
        let (key, value) = line.split_once(": ")?;
        key.eq_ignore_ascii_case("proxy-authorization")
            .then_some(value)
    });
    let (status, reply) = match destination {
        Destination::Exchange => {
            assert!(head.starts_with("CONNECT auth.openai.com:443 HTTP/1.1\r\n"));
            assert_eq!(authorization, Some("Basic RE9NQUlOXGFsaWNlOnB3"));
            (
                "204 No Content",
                r#"{"access_token":"replacement","expires_in":3600}"#,
            )
        }
        Destination::Provider => {
            assert!(head.starts_with("CONNECT api.openai.com:443 HTTP/1.1\r\n"));
            assert_eq!(authorization, None);
            ("200 OK", "")
        }
    };
    let response = format!("HTTP/1.1 {status}\r\n\r\n");
    tunnel.write_all(response.as_bytes()).await.unwrap();
    capture_post(tls.accept(tunnel).await.unwrap(), reply).await
}

#[tokio::test]
async fn refresh_through_tls_proxy() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!(
        r"https://DOMAIN\alice:pw@{}",
        listener.local_addr().unwrap()
    );
    let (tls, _, certificate) = provider_tls();
    let fixture = Fixture::new(Vec::new());
    let path = fixture.dir.path().join("ca.pem");
    fs::write(&path, certificate).unwrap();
    let env = BTreeMap::from([
        ("HTTPS_PROXY".to_owned(), proxy),
        (
            "HTTP_PROXY".to_owned(),
            "http://proxy.example:99999".to_owned(),
        ),
        ("NO_PROXY".to_owned(), "api.openai.com".to_owned()),
        (
            "SSL_CERT_FILE".to_owned(),
            path.to_str().unwrap().to_owned(),
        ),
    ]);
    let client = ProxiedClient::outbound(&Arc::new(resolve_httpx(&env))).unwrap();
    let identity = fixture
        .config("one", "subject")
        .to_sdk_workload_identity(SdkCapability::AVAILABLE)
        .unwrap();
    let auth = WorkloadIdentityAuth::new(identity, Arc::new(client), fixture.clock.monotonic());
    let serve = capture_tunnel(listener, tls, Destination::Exchange);
    let (token, head) = timeout(Duration::from_secs(5), async {
        tokio::join!(auth.get_token(), serve)
    })
    .await
    .unwrap();
    assert_eq!(token.unwrap().expose_secret(), "replacement");
    assert_exchange_headers(&head);
    assert!(!head.contains("proxy-authorization"));
}

#[rstest]
#[case::ordinary(false)]
#[case::identity(true)]
#[tokio::test]
async fn provider_keeps_client(#[case] identity: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("https://{}", listener.local_addr().unwrap());
    let policy = resolve_httpx(&BTreeMap::from([("HTTPS_PROXY".to_owned(), proxy)]));
    let (tls, roots, _) = provider_tls();
    let mut defaults = HeaderMap::new();
    defaults.insert("x-provider", HeaderValue::from_static("configured"));
    let builder = base_builder()
        .http1_only()
        .tls_backend_preconfigured(roots)
        .default_headers(defaults);
    let provider =
        ProxiedClient::build(builder, &Arc::new(policy), TransportLimits::DEFAULT).unwrap();
    let fixture = Fixture::new(vec![token_reply("fresh", "3600")]);
    let config = fixture.config("one", "subject");
    let send = fixture.credentials.send_with_auth_retry(
        identity.then_some(&config),
        &provider,
        moderation(),
    );
    let serve = capture_tunnel(listener, tls, Destination::Provider);
    let (result, head) = timeout(Duration::from_secs(5), async { tokio::join!(send, serve) })
        .await
        .unwrap();
    assert_eq!(result.unwrap().status, 200);
    assert!(head.starts_with("post /v1/moderations?trace=on http/1.1"));
    assert!(head.lines().any(|line| line == "x-provider: configured"));
    let expected = if identity {
        "authorization: bearer fresh"
    } else {
        "authorization: bearer workload-identity-auth"
    };
    assert!(head.lines().any(|line| line == expected));
}

#[rstest]
#[case::grant(400, "invalid_grant")]
#[case::client(401, "invalid_client")]
#[case::scope(403, "invalid_scope")]
#[tokio::test]
async fn oauth_exchange_fields(#[case] status: u16, #[case] name: &str) {
    let body = format!(
        r#"{{"error":"{name}","error_description":"denied","type":"oauth_{status}","param":"subject_{status}","code":"revoked_{status}"}}"#
    );
    let fixture = Fixture::new(vec![answer(status, &body), token_reply("unused", "3600")]);
    let config = fixture.config("oauth", "subject");
    let provider = Script::default();
    let WorkloadIdentityError::OAuth {
        status: actual,
        error,
        message,
    } = fixture
        .credentials
        .send_with_auth_retry(Some(&config), &provider, moderation())
        .await
        .unwrap_err()
    else {
        panic!("expected an OAuth failure");
    };
    assert_eq!(actual, status);
    assert_eq!(message, "denied");
    assert_eq!(error.name.as_deref(), Some(name));
    assert_eq!(error.error_type, Some(format!("oauth_{status}")));
    assert_eq!(error.param, Some(format!("subject_{status}")));
    assert_eq!(error.code, Some(format!("revoked_{status}")));
    assert_eq!(error.request_id, None);
    assert_eq!(
        serde_json::to_string(&error).unwrap(),
        format!(r#""{name}""#)
    );
    assert_eq!(fixture.script.sent(), 1);
    assert_eq!(provider.sent(), 0);
}

#[tokio::test]
async fn refresh_denied() {
    let fixture = Fixture::new(vec![
        token_reply("first", "3600"),
        answer(401, r#"{"error":"invalid_grant","code":"expired"}"#),
        token_reply("next", "3600"),
    ]);
    let config = fixture.config("one", "subject");
    let provider = Script::replying(vec![answer(401, "{}")]);
    let result = fixture
        .credentials
        .send_with_auth_retry(Some(&config), provider.as_ref(), moderation())
        .await;
    let Err(WorkloadIdentityError::OAuth { status, error, .. }) = result else {
        panic!("expected an OAuth failure during refresh");
    };
    assert_eq!(status, 401);
    assert_eq!(error.name.as_deref(), Some("invalid_grant"));
    assert_eq!(error.code.as_deref(), Some("expired"));
    assert_eq!(provider.sent(), 1);
    assert_eq!(fixture.script.sent(), 2);
    assert_eq!(fixture.token(&config).await, "next");
    assert_eq!(fixture.script.sent(), 3);
}

#[tokio::test]
async fn expired_token_needs_retry() {
    let fixture = Fixture::new(vec![
        token_reply("expired", "0"),
        token_reply("new", "3600"),
    ]);
    let config = fixture.config("expired", "subject");
    let provider = Script::replying(vec![answer(200, "{}")]);
    let send = || {
        fixture
            .credentials
            .send_with_auth_retry(Some(&config), provider.as_ref(), moderation())
    };
    assert!(matches!(
        send().await,
        Err(WorkloadIdentityError::TokenUnusable)
    ));
    assert_eq!(fixture.script.sent(), 1);
    assert_eq!(provider.sent(), 0);
    assert_eq!(send().await.unwrap().status, 200);
    let sent = provider.take();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].headers[AUTHORIZATION], "Bearer new");
    assert_eq!(fixture.script.sent(), 2);
}

#[test]
fn oauth_response_metadata() {
    let mut headers = HeaderMap::new();
    headers.insert("x-request-id", HeaderValue::from_static("exchange-id"));
    let response = UpstreamResponse {
        status: 401,
        headers,
        body: br#"{"type":"","param":null,"code":"code-only"}"#.to_vec(),
    };
    let WorkloadIdentityError::OAuth { error, message, .. } =
        token_from_response(&response).unwrap_err()
    else {
        panic!("expected an OAuth failure");
    };
    assert_eq!(error.request_id.as_deref(), Some("exchange-id"));
    assert_eq!(error.name, None);
    assert_eq!(serde_json::to_string(&error).unwrap(), "null");
    assert_eq!(error.error_type.as_deref(), Some(""));
    assert_eq!(error.param, None);
    assert_eq!(error.code.as_deref(), Some("code-only"));
    assert_eq!(message, "OAuth authentication error.");
}

#[rstest]
#[case::repeated(b"first", b"second", "first, second")]
#[case::utf8(b"id-\xc3\xa9", b"\xc3\xb1", "id-\u{e9}, \u{f1}")]
#[case::latin1(b"\xc3\xa9", b"\xff", "\u{c3}\u{a9}, \u{ff}")]
#[case::empty(b"", b"two", ", two")]
fn oauth_request_ids(#[case] first: &[u8], #[case] second: &[u8], #[case] expected: &str) {
    let mut headers = HeaderMap::new();
    headers.append("X-Request-ID", HeaderValue::from_bytes(first).unwrap());
    headers.append("x-request-id", HeaderValue::from_bytes(second).unwrap());
    let response = UpstreamResponse {
        status: 401,
        headers,
        body: br#"["invalid_client","denied","oauth","subject","expired"]"#.to_vec(),
    };
    let WorkloadIdentityError::OAuth { error, message, .. } =
        token_from_response(&response).unwrap_err()
    else {
        panic!("expected an OAuth failure");
    };
    assert_eq!(error.request_id.as_deref(), Some(expected));
    assert_eq!(message, "OAuth authentication error.");
    assert_eq!(error.name, None);
    assert_eq!(error.error_type, None);
    assert_eq!(error.param, None);
    assert_eq!(error.code, None);
}

const PLACEHOLDER: &str = "Bearer workload-identity-auth";

fn moderation() -> OutboundRequest {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, HeaderValue::from_static(PLACEHOLDER));
    headers.insert("x-stainless-retry-count", HeaderValue::from_static("0"));
    OutboundRequest {
        method: Method::POST,
        url: Url::parse("https://api.openai.com/v1/moderations").unwrap(),
        query: vec![("trace".to_owned(), "on".to_owned())],
        headers,
        body: RequestBody::Json(br#"{"input":"hi"}"#.to_vec()),
        deadline: Duration::from_secs(30),
    }
}

#[rstest]
#[case::accepted(200)]
#[case::still_unauthorized(401)]
#[tokio::test]
async fn replay_once(#[case] status: u16) {
    let fixture = Fixture::new(vec![
        token_reply("old", "3600"),
        token_reply("other", "3600"),
        token_reply("new", "3600"),
    ]);
    let config = fixture.config("one", "subject");
    let other = fixture.config("two", "other-subject");
    let first = fixture.credentials.workload_identity_auth(&config).unwrap();
    assert_eq!(fixture.token(&config).await, "old");
    assert_eq!(fixture.token(&other).await, "other");
    let provider = Script::replying(vec![answer(401, "{}"), answer(status, "{}")]);
    let response = fixture
        .credentials
        .send_with_auth_retry(Some(&config), provider.as_ref(), moderation())
        .await
        .unwrap();
    assert_eq!(response.status, status);
    let mut sent = provider.take();
    let [initial, replay] = sent.as_mut_slice() else {
        panic!("expected exactly one replay");
    };
    assert_eq!(initial.headers[AUTHORIZATION], "Bearer old");
    assert_eq!(replay.headers[AUTHORIZATION], "Bearer new");
    assert!(replay.headers[AUTHORIZATION].is_sensitive());
    initial.headers.remove(AUTHORIZATION);
    replay.headers.remove(AUTHORIZATION);
    assert_eq!(initial, replay);
    let later = fixture.credentials.workload_identity_auth(&config).unwrap();
    assert!(Arc::ptr_eq(&first, &later));
    assert_eq!(fixture.token(&other).await, "other");
    assert_eq!(fixture.token(&config).await, "new");
    assert_eq!(fixture.script.sent(), 3);
}

#[rstest]
#[case::success(true, &[PLACEHOLDER], 200, 1)]
#[case::forbidden(true, &[PLACEHOLDER], 403, 1)]
#[case::static_key(true, &["Bearer explicit"], 401, 0)]
#[case::duplicate(true, &[PLACEHOLDER, "Basic explicit"], 401, 0)]
#[case::no_header(true, &[], 401, 0)]
#[case::no_identity(false, &[PLACEHOLDER], 401, 0)]
#[tokio::test]
async fn no_auth_replay(
    #[case] enabled: bool,
    #[case] headers: &[&'static str],
    #[case] status: u16,
    #[case] exchanges: usize,
) {
    let fixture = Fixture::new(vec![token_reply("fresh", "3600")]);
    let config = fixture.config("one", "subject");
    let provider = Script::replying(vec![answer(status, "{}")]);
    let mut request = moderation();
    request.headers.remove(AUTHORIZATION);
    request.headers.extend(
        headers
            .iter()
            .map(|&value| (AUTHORIZATION, HeaderValue::from_static(value))),
    );
    let response = fixture
        .credentials
        .send_with_auth_retry(enabled.then_some(&config), provider.as_ref(), request)
        .await
        .unwrap();
    assert_eq!(response.status, status);
    assert_eq!(fixture.script.sent(), exchanges);
    let sent = provider.take();
    assert_eq!(sent.len(), 1);
    let expected = if exchanges == 0 {
        headers
    } else {
        &["Bearer fresh"]
    };
    assert!(
        sent[0]
            .headers
            .get_all(AUTHORIZATION)
            .iter()
            .eq(expected.iter().copied())
    );
}

#[tokio::test]
async fn invalid_bearer_stops_send() {
    let fixture = Fixture::new(vec![token_reply(r"bad\nvalue", "3600")]);
    let config = fixture.config("bad", "subject");
    let provider = Script::default();
    let result = fixture
        .credentials
        .send_with_auth_retry(Some(&config), &provider, moderation())
        .await;
    assert!(
        matches!(result, Err(WorkloadIdentityError::Transport(TransportError::InvalidHeader { name, .. })) if name == "authorization")
    );
    assert_eq!(provider.sent(), 0);
}

async fn challenge_during_refresh<L, W>(
    barrier: &Barrier,
    leader: L,
    followers: W,
    providers: &[&Script],
) -> (L::Output, W::Output)
where
    L: Future,
    W: Future,
{
    let queue = async {
        let mut pending = pin!(followers);
        // The script yields once, so every request has the old bearer before the first 401.
        assert!(pending.as_mut().now_or_never().is_none());
        barrier.wait().await;
        // Deliver the other challenges while the first exchange is still pending.
        assert!(pending.as_mut().now_or_never().is_none());
        assert!(providers.iter().all(|provider| provider.sent() == 1));
        barrier.wait().await;
        pending.await
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(leader, queue)
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn simultaneous_challenges() {
    let fixture = Fixture::new(vec![token_reply("old", "3600"), token_reply("new", "3600")]);
    let config = fixture.config("one", "subject");
    let rejected = fixture.bearer(&config).await.unwrap();
    let barrier = Arc::new(Barrier::new(2));
    *fixture.script.pause_next.lock().unwrap() = Some(Arc::clone(&barrier));
    let first = Script::replying(vec![answer(401, "{}"), answer(200, "{}")]);
    let second = Script::replying(vec![answer(401, "{}"), answer(200, "{}")]);
    let send = |provider| {
        fixture
            .credentials
            .send_with_auth_retry(Some(&config), provider, moderation())
    };
    let (left, right) = challenge_during_refresh(
        &barrier,
        send(first.as_ref()),
        send(second.as_ref()),
        &[&second],
    )
    .await;
    assert_eq!(left.unwrap().status, 200);
    assert_eq!(right.unwrap().status, 200);
    let first_sent = first.take();
    assert_eq!(first_sent, second.take());
    assert_eq!(first_sent[0].headers[AUTHORIZATION], "Bearer old");
    assert_eq!(first_sent[1].headers[AUTHORIZATION], "Bearer new");
    let auth = fixture.credentials.workload_identity_auth(&config).unwrap();
    auth.invalidate_token(&rejected);
    assert_eq!(fixture.token(&config).await, "new");
    assert_eq!(fixture.script.sent(), 2);
}

#[rstest]
#[case::expired(token_reply("expired", "0"))]
#[case::denied(answer(401, "{}"))]
#[tokio::test]
async fn queued_challenges_recover(#[case] failed: Reply) {
    let fixture = Fixture::new(vec![
        token_reply("old", "3600"),
        failed,
        token_reply("new", "3600"),
    ]);
    let config = fixture.config("one", "subject");
    assert_eq!(fixture.token(&config).await, "old");
    let barrier = Arc::new(Barrier::new(2));
    *fixture.script.pause_next.lock().unwrap() = Some(Arc::clone(&barrier));
    let first = Script::replying(vec![answer(401, "{}")]);
    let second = Script::replying(vec![answer(401, "{}"), answer(200, "{}")]);
    let third = Script::replying(vec![answer(401, "{}"), answer(200, "{}")]);
    let send = |provider| {
        fixture
            .credentials
            .send_with_auth_retry(Some(&config), provider, moderation())
    };
    let waiters = async { tokio::join!(send(second.as_ref()), send(third.as_ref())) };
    let (leader, (left, right)) =
        challenge_during_refresh(&barrier, send(first.as_ref()), waiters, &[&second, &third]).await;
    assert!(matches!(
        leader,
        Err(WorkloadIdentityError::TokenUnusable | WorkloadIdentityError::OAuth { .. })
    ));
    assert_eq!(left.unwrap().status, 200);
    assert_eq!(right.unwrap().status, 200);
    let sent = second.take();
    assert_eq!(sent, third.take());
    assert_eq!(first.take()[0].headers[AUTHORIZATION], "Bearer old");
    assert_eq!(sent[0].headers[AUTHORIZATION], "Bearer old");
    assert_eq!(sent[1].headers[AUTHORIZATION], "Bearer new");
    assert_eq!(fixture.token(&config).await, "new");
    assert_eq!(fixture.script.sent(), 3);
}
