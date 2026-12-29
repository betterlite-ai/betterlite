#![cfg(test)]

use std::collections::BTreeMap;
use std::pin::pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use betterlite_config::proxy::bypass::resolve_httpx;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse, base_builder};
use futures_util::FutureExt as _;
use http::header::{ACCEPT, AUTHORIZATION};
use http::{HeaderMap, HeaderValue, Method};
use rcgen::generate_simple_self_signed;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::Barrier;
use tokio::task::yield_now;
use tokio::time::{advance, timeout};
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

async fn read_post<S>(socket: &mut S) -> String
where
    S: AsyncRead + Unpin,
{
    let head = capture_head(socket).await.to_ascii_lowercase();
    let size = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap();
    let mut body = vec![0_u8; size.parse().unwrap()];
    socket.read_exact(&mut body).await.unwrap();
    head
}

async fn capture_post<S>(mut socket: S, reply: &str) -> String
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let head = read_post(&mut socket).await;
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{reply}",
        reply.len()
    );
    socket.write_all(response.as_bytes()).await.unwrap();
    head
}

#[rstest]
#[case::direct(None, "127.0.0.1", None)]
#[case::proxy(Some("HTTP_PROXY"), "", None)]
#[case::fallback(Some("ALL_PROXY"), "", None)]
#[case::explicit(Some("HTTP_PROXY"), "", Some("application/json"))]
#[case::url(None, "http://127.0.0.1", None)]
#[case::wildcard(None, "*", None)]
#[tokio::test]
async fn exchange_post_headers(
    #[case] proxy: Option<&str>,
    #[case] exclusions: &str,
    #[case] accept: Option<&'static str>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let mut env = BTreeMap::from([("ALL_PROXY".to_owned(), "http://127.0.0.1:1".to_owned())]);
    let url = if let Some(name) = proxy {
        env.insert(name.to_owned(), address);
        "http://127.0.0.1:1/oauth/token".to_owned()
    } else {
        env.insert("NO_PROXY".to_owned(), exclusions.to_owned());
        format!("{address}/oauth/token")
    };
    let policy = resolve_httpx(&env);
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let mut request = exchange_request(&url, &secret("subject"), "idp", "sa").unwrap();
    if let Some(value) = accept {
        request
            .headers
            .insert(ACCEPT, HeaderValue::from_static(value));
    }
    let (result, head) = timeout(Duration::from_secs(5), async {
        tokio::join!(client.send_exchange(request), async {
            capture_post(listener.accept().await.unwrap().0, "").await
        })
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().status, 200);
    if proxy.is_some() {
        assert!(head.starts_with("post http://127.0.0.1:1/oauth/token "));
    }
    if let Some(value) = accept {
        let expected = format!("accept: {value}");
        assert!(head.lines().any(|line| line == expected));
        assert!(!head.contains("accept: */*"));
    } else {
        assert_exchange_headers(&head.replace("http://127.0.0.1:1", ""));
    }
}

fn auth_for<T>(fixture: &Fixture, client: T) -> WorkloadIdentityAuth<T>
where
    T: WorkloadIdentityTransport,
{
    let identity = fixture
        .config("one", "subject")
        .to_sdk_workload_identity(SdkCapability::AVAILABLE)
        .unwrap();
    WorkloadIdentityAuth::new(identity, Arc::new(client), fixture.clock.monotonic())
}

#[rstest]
#[case::unsupported("ftp://proxy.example:8080")]
#[case::invalid("http://:8080")]
#[tokio::test]
async fn rejects_exchange_route(#[case] proxy: &str) {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let policy = resolve_httpx(&BTreeMap::from([(
        "HTTPS_PROXY".to_owned(),
        proxy.to_owned(),
    )]));
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let fixture = Fixture::new(Vec::new());
    let mut auth = auth_for(&fixture, client);
    auth.exchange_url = format!("https://{}/oauth/token", origin.local_addr().unwrap());
    let result = timeout(Duration::from_secs(2), auth.get_token()).await;
    assert!(origin.accept().now_or_never().is_none());
    assert!(matches!(
        result.unwrap(),
        Err(WorkloadIdentityError::Transport(TransportError::Rejected(
            _
        )))
    ));
}

const GZIP_ERROR: &str = "1f8b0800000000000003ab562aa92c4855b252ca4f2c2dc950d2512a482c4acc05f28b4b93b252934b8022c9f929200545a965f9d9a9294ab50078754f7f33000000";
const ZLIB_ERROR: &str = "789cab562aa92c4855b252ca4f2c2dc950d2512a482c4acc05f28b4b93b252934b8022c9f929200545a965f9d9a9294ab500b8521106";
const STACKED_ERROR: &str = "789c93efe6600003e6d5615a2b753c4237059df2d7d13d19702950cb43c7eb0ceba76eefc99b82267b37289dfca9a9c0eaba32f5e7cd959a5e5b192a4afdeb8d811a01d7e81791";
const RAW_ERROR: &str = "ab562aa92c4855b252ca4f2c2dc950d2512a482c4acc05f28b4b93b252934b8022c9f929200545a965f9d9a9294ab500";

#[derive(Debug)]
enum Decoding {
    Metadata,
    Opaque,
    Failure,
}

#[rstest]
#[case::gzip("gzip", GZIP_ERROR, Decoding::Metadata)]
#[case::deflate("deflate", ZLIB_ERROR, Decoding::Metadata)]
#[case::mixed("GZip", GZIP_ERROR, Decoding::Opaque)]
#[case::stacked("gzip, deflate", STACKED_ERROR, Decoding::Opaque)]
#[case::raw("deflate", RAW_ERROR, Decoding::Failure)]
#[tokio::test]
async fn compressed_oauth(
    #[case] encoding: &str,
    #[case] hex_body: &str,
    #[case] expected: Decoding,
) {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let policy = resolve_httpx(&BTreeMap::new());
    let fixture = Fixture::new(Vec::new());
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let mut auth = auth_for(&fixture, client);
    auth.exchange_url = format!("http://{}/oauth/token", origin.local_addr().unwrap());
    let serve = async {
        let (mut socket, _) = origin.accept().await.unwrap();
        let _head = read_post(&mut socket).await;
        let body = hex::decode(hex_body).unwrap();
        let headers = format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Encoding: {encoding}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        socket.write_all(headers.as_bytes()).await.unwrap();
        socket.write_all(&body).await.unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(auth.get_token(), serve)
    })
    .await
    .unwrap();
    match expected {
        Decoding::Metadata => assert_oauth_fields(&result.unwrap_err(), true),
        Decoding::Opaque => assert_oauth_fields(&result.unwrap_err(), false),
        Decoding::Failure => assert!(matches!(
            result,
            Err(WorkloadIdentityError::Transport(TransportError::Body(_)))
        )),
    }
}

fn assert_oauth_fields(failure: &WorkloadIdentityError, decoded: bool) {
    let WorkloadIdentityError::OAuth { status, error, .. } = failure else {
        panic!("expected an OAuth failure");
    };
    assert_eq!(*status, 401);
    assert_eq!(error.error_type.as_deref(), decoded.then_some("oauth"));
    assert_eq!(error.param.as_deref(), decoded.then_some("subject"));
    assert_eq!(error.code.as_deref(), decoded.then_some("revoked"));
}

fn assert_exchange_headers(head: &str) {
    assert!(head.starts_with("post /oauth/token http/1.1\r\n"));
    assert!(!head.contains("proxy-authorization"));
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

fn provider_tls() -> (TlsAcceptor, ClientConfig) {
    let signed = generate_simple_self_signed(vec![
        "127.0.0.1".to_owned(),
        "api.openai.com".to_owned(),
        "auth.openai.com".to_owned(),
    ])
    .unwrap();
    let crypto = Arc::new(aws_lc_rs::default_provider());
    let key = PrivatePkcs8KeyDer::from(signed.signing_key.serialize_der());
    let mut server = ServerConfig::builder_with_provider(Arc::clone(&crypto))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![signed.cert.der().clone()], PrivateKeyDer::Pkcs8(key))
        .unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(signed.cert.der().clone()).unwrap();
    let mut client = ClientConfig::builder_with_provider(crypto)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    server.alpn_protocols = vec![b"http/1.1".to_vec()];
    client.alpn_protocols.clone_from(&server.alpn_protocols);
    (TlsAcceptor::from(Arc::new(server)), client)
}

struct TlsExchange {
    client: ProxiedClient,
    roots: ClientConfig,
}

impl WorkloadIdentityTransport for TlsExchange {
    async fn send_buffered(
        &self,
        request: OutboundRequest,
    ) -> Result<UpstreamResponse, TransportError> {
        self.client.send_buffered(request).await
    }

    async fn send_exchange(
        &self,
        request: OutboundRequest,
    ) -> Result<UpstreamResponse, TransportError> {
        let builder = base_builder().tls_backend_preconfigured(self.roots.clone());
        UpstreamResponse::from_exchange(&self.client, builder, request).await
    }
}

fn tls_exchange(listener: &TcpListener, roots: ClientConfig) -> TlsExchange {
    let proxy = format!("https://user:p%252Fss@{}", listener.local_addr().unwrap());
    let policy = resolve_httpx(&BTreeMap::from([
        ("HTTPS_PROXY".to_owned(), proxy),
        (
            "NO_PROXY".to_owned(),
            "api.openai.com,.auth.openai.com".to_owned(),
        ),
    ]));
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    TlsExchange { client, roots }
}

async fn proxy_connect(
    listener: &TcpListener,
    tls: &TlsAcceptor,
    host: &str,
    before_connect: Duration,
) -> Option<impl AsyncRead + AsyncWrite + Unpin> {
    let (socket, _) = listener.accept().await.unwrap();
    if !before_connect.is_zero() {
        yield_now().await;
        advance(before_connect).await;
    }
    let mut tunnel = tls.accept(socket).await.ok()?;
    assert_eq!(tunnel.get_ref().1.alpn_protocol(), None);
    let head = capture_head(&mut tunnel).await;
    assert!(head.starts_with(&format!("CONNECT {host}:443 HTTP/1.1\r\n")));
    if host == "auth.openai.com" {
        assert!(
            head.lines()
                .any(|line| line.eq_ignore_ascii_case("accept: */*"))
        );
        assert!(
            head.lines()
                .any(|line| line.eq_ignore_ascii_case("host: auth.openai.com:443"))
        );
        let authorization = head
            .lines()
            .filter_map(|line| line.split_once(": "))
            .find_map(|(name, value)| {
                name.eq_ignore_ascii_case("proxy-authorization")
                    .then_some(value)
            });
        assert_eq!(authorization, Some("Basic dXNlcjpwJTJGc3M="));
    }
    tunnel.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
    Some(tunnel)
}

async fn open_tunnel(
    listener: &TcpListener,
    tls: &TlsAcceptor,
    host: &str,
    before_connect: Duration,
) -> Option<impl AsyncRead + AsyncWrite + Unpin> {
    let tunnel = proxy_connect(listener, tls, host, before_connect).await?;
    let origin = tls.accept(tunnel).await.unwrap();
    assert_eq!(
        origin.get_ref().1.alpn_protocol(),
        Some(b"http/1.1".as_slice())
    );
    Some(origin)
}

const GRANT: &str = r#"{"access_token":"replacement","expires_in":3600}"#;

#[rstest]
#[case::trusted(true)]
#[case::untrusted(false)]
#[tokio::test]
async fn refresh_through_tls_proxy(#[case] trusted: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tls, roots) = provider_tls();
    let trust = if trusted { roots } else { provider_tls().1 };
    let fixture = Fixture::new(Vec::new());
    let auth = auth_for(&fixture, tls_exchange(&listener, trust));
    let serve = async {
        let stream = open_tunnel(&listener, &tls, "auth.openai.com", Duration::ZERO).await?;
        Some(capture_post(stream, GRANT).await)
    };
    let (token, head) = Box::pin(timeout(Duration::from_secs(5), async {
        tokio::join!(auth.get_token(), serve)
    }))
    .await
    .unwrap();
    if trusted {
        assert_eq!(token.unwrap().expose_secret(), "replacement");
        assert_exchange_headers(&head.unwrap());
    } else {
        assert!(matches!(
            token,
            Err(WorkloadIdentityError::Transport(TransportError::Connect(_)))
        ));
        assert!(head.is_none());
    }
}

#[tokio::test]
async fn rejects_untrusted_origin() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tls, roots) = provider_tls();
    let (origin, _) = provider_tls();
    let fixture = Fixture::new(Vec::new());
    let auth = auth_for(&fixture, tls_exchange(&listener, roots));
    let serve = async {
        let tunnel = proxy_connect(&listener, &tls, "auth.openai.com", Duration::ZERO)
            .await
            .unwrap();
        assert!(origin.accept(tunnel).await.is_err());
    };
    let (result, ()) = Box::pin(timeout(Duration::from_secs(5), async {
        tokio::join!(auth.get_token(), serve)
    }))
    .await
    .unwrap();
    assert!(matches!(
        result,
        Err(WorkloadIdentityError::Transport(TransportError::Connect(_)))
    ));
}

#[rstest]
#[case::no_content("204 No Content", String::new())]
#[case::last_success("299 Success", String::new())]
#[case::redirect("300 Multiple Choices", String::new())]
#[case::interim("100 Continue", "\r\nHTTP/1.1 200 OK\r\n".to_owned())]
#[case::header_count("200 OK", "x: a\r\n".repeat(101))]
#[case::header_bytes("200 OK", format!("x: {}\r\n", "a".repeat(0x2400)))]
#[tokio::test]
async fn connect_parser_limits(#[case] status: &str, #[case] headers: String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tls, roots) = provider_tls();
    let fixture = Fixture::new(Vec::new());
    let auth = auth_for(&fixture, tls_exchange(&listener, roots));
    let serve = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut tunnel = tls.accept(socket).await.unwrap();
        let request = capture_head(&mut tunnel).await;
        assert!(request.starts_with("CONNECT auth.openai.com:443 HTTP/1.1\r\n"));
        let reply = format!("HTTP/1.1 {status}\r\n{headers}\r\n");
        tunnel.write_all(reply.as_bytes()).await.unwrap();
        // A successful CONNECT would begin the origin TLS handshake here.
        tunnel.read_u8().await.unwrap_err();
    };
    let (result, ()) = Box::pin(timeout(Duration::from_secs(5), async {
        tokio::join!(auth.get_token(), serve)
    }))
    .await
    .unwrap();
    assert!(matches!(
        result,
        Err(WorkloadIdentityError::Transport(TransportError::Connect(_)))
    ));
}

#[rstest]
#[case::above_default(101, true)]
#[case::at_limit(0x3fff, true)]
#[case::over_limit(0x4000, false)]
#[tokio::test]
async fn origin_header_limit(#[case] extra: usize, #[case] accepted: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tls, roots) = provider_tls();
    let fixture = Fixture::new(Vec::new());
    let auth = auth_for(&fixture, tls_exchange(&listener, roots));
    let serve = async {
        let mut stream = open_tunnel(&listener, &tls, "auth.openai.com", Duration::ZERO)
            .await
            .unwrap();
        assert_exchange_headers(&read_post(&mut stream).await);
        let headers = "x:\r\n".repeat(extra);
        let reply = format!(
            "HTTP/1.1 200 OK\r\n{headers}Content-Length: {}\r\n\r\n{GRANT}",
            GRANT.len()
        );
        stream.write_all(reply.as_bytes()).await.unwrap();
    };
    let (result, ()) = Box::pin(timeout(Duration::from_secs(5), async {
        tokio::join!(auth.get_token(), serve)
    }))
    .await
    .unwrap();
    if accepted {
        assert_eq!(result.unwrap().expose_secret(), "replacement");
    } else {
        assert!(matches!(
            result,
            Err(WorkloadIdentityError::Transport(TransportError::Request(_)))
        ));
    }
}

#[tokio::test]
async fn refresh_opens_second_tunnel() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tls, roots) = provider_tls();
    let fixture = Fixture::new(Vec::new());
    let auth = auth_for(&fixture, tls_exchange(&listener, roots));
    let refresh = async {
        let rejected = auth.get_token().await.unwrap();
        auth.invalidate_token(&rejected);
        auth.get_token().await.unwrap()
    };
    let serve = async {
        let connect = || open_tunnel(&listener, &tls, "auth.openai.com", Duration::ZERO);
        let mut first = connect().await.unwrap();
        assert_exchange_headers(&capture_post(&mut first, GRANT).await);
        // Keep the first socket open so a pooled client would reuse it.
        let second = connect().await.unwrap();
        assert_exchange_headers(&capture_post(second, GRANT).await);
        drop(first);
    };
    let (token, ()) = Box::pin(timeout(Duration::from_secs(5), async {
        tokio::join!(refresh, serve)
    }))
    .await
    .unwrap();
    assert_eq!(token.expose_secret(), "replacement");
}

#[rstest]
#[case::inside(3, false)]
#[case::outside(5, true)]
#[tokio::test(start_paused = true)]
async fn exchange_proxy_deadline(#[case] seconds: u64, #[case] expired: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tls, roots) = provider_tls();
    let fixture = Fixture::new(Vec::new());
    let auth = auth_for(&fixture, tls_exchange(&listener, roots));
    let serve = async {
        let mut stream = open_tunnel(&listener, &tls, "auth.openai.com", Duration::from_secs(6))
            .await
            .unwrap();
        assert_exchange_headers(&read_post(&mut stream).await);
        advance(Duration::from_secs(seconds)).await;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{GRANT}",
            GRANT.len()
        );
        let _sent = stream.write_all(reply.as_bytes()).await;
    };
    let mut pending = Box::pin(async { tokio::join!(auth.get_token(), serve) });
    let started = Instant::now();
    // Keep Tokio from advancing the paused clock while real loopback I/O is pending.
    let result = loop {
        if let Some((result, ())) = pending.as_mut().now_or_never() {
            break result;
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        yield_now().await;
    };
    if expired {
        assert!(matches!(
            result,
            Err(WorkloadIdentityError::Transport(TransportError::Deadline(
                _
            )))
        ));
    } else {
        assert_eq!(result.unwrap().expose_secret(), "replacement");
    }
}

fn provider_client(listener: &TcpListener, roots: ClientConfig) -> ProxiedClient {
    let mut defaults = HeaderMap::new();
    defaults.insert("x-provider", HeaderValue::from_static("configured"));
    let proxy = format!("https://{}", listener.local_addr().unwrap());
    let policy = resolve_httpx(&BTreeMap::from([("HTTPS_PROXY".to_owned(), proxy)]));
    let builder = base_builder()
        .http1_only()
        .tls_backend_preconfigured(roots)
        .default_headers(defaults);
    ProxiedClient::build(builder, &Arc::new(policy), TransportLimits::DEFAULT).unwrap()
}

#[rstest]
#[case::ordinary(false)]
#[case::identity(true)]
#[tokio::test]
async fn provider_keeps_client(#[case] identity: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tls, roots) = provider_tls();
    let provider = provider_client(&listener, roots);
    let fixture = Fixture::new(vec![token_reply("fresh", "3600")]);
    let config = fixture.config("one", "subject");
    let send = fixture.credentials.send_with_auth_retry(
        identity.then_some(&config),
        &provider,
        moderation(),
    );
    let serve = async {
        let stream = open_tunnel(&listener, &tls, "api.openai.com", Duration::ZERO)
            .await
            .unwrap();
        capture_post(stream, "").await
    };
    let (result, head) = Box::pin(timeout(Duration::from_secs(5), async {
        tokio::join!(send, serve)
    }))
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
    let requests = provider.take();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].headers[AUTHORIZATION], "Bearer new");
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
    let (left, right) = Box::pin(challenge_during_refresh(
        &barrier,
        send(first.as_ref()),
        send(second.as_ref()),
        &[&second],
    ))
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
    let (leader, (left, right)) = Box::pin(challenge_during_refresh(
        &barrier,
        send(first.as_ref()),
        waiters,
        &[&second, &third],
    ))
    .await;
    assert!(matches!(
        leader,
        Err(WorkloadIdentityError::TokenUnusable | WorkloadIdentityError::OAuth { .. })
    ));
    assert_eq!(left.unwrap().status, 200);
    assert_eq!(right.unwrap().status, 200);
    let requests = second.take();
    assert_eq!(requests, third.take());
    assert_eq!(first.take()[0].headers[AUTHORIZATION], "Bearer old");
    assert_eq!(requests[0].headers[AUTHORIZATION], "Bearer old");
    assert_eq!(requests[1].headers[AUTHORIZATION], "Bearer new");
    assert_eq!(fixture.token(&config).await, "new");
    assert_eq!(fixture.script.sent(), 3);
}
