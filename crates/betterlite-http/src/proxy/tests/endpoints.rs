#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::iter::once;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::proxy::bypass::resolve_httpx;
use betterlite_config::types::ProxyTrust;
use futures_util::FutureExt as _;
use rcgen::generate_simple_self_signed;
use reqwest::dns::{self, Addrs, Name, Resolving};
use reqwest::header::{ACCEPT, HeaderMap, HeaderValue};
use reqwest::{Certificate, ClientBuilder, Method, Request, Url};
use rstest::rstest;
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;

use super::{reply, serve};
use crate::error::HttpError;
use crate::proxy::limits::TransportLimits;
use crate::proxy::outbound::{OutboundRequest, RequestBody};
use crate::proxy::transport_error::TransportError;
use crate::proxy::{ProxiedClient, UpstreamResponse, base_builder};
use crate::user_url::validate::Resolve;

const DEADLINE: Duration = Duration::from_secs(5);

fn client(variable: &str, value: &str) -> ProxiedClient {
    let policy = resolve_httpx(&BTreeMap::from([(variable.to_owned(), value.to_owned())]));
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

fn grant(url: &str) -> OutboundRequest {
    let target = Url::parse(url).unwrap();
    OutboundRequest {
        method: Method::POST,
        url: target.join("oauth/token").unwrap(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Json(b"{}".to_vec()),
        deadline: DEADLINE,
    }
}

async fn rejected(client: &ProxiedClient, scheme: &str) {
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = format!("{scheme}://{}", origin.local_addr().unwrap());
    let result = UpstreamResponse::from_exchange(client, base_builder(), grant(&target)).await;
    assert!(matches!(
        result,
        Err(TransportError::Rejected(HttpError::InvalidProxyUrl { name })) if name == "http"
    ));
    assert!(origin.accept().now_or_never().is_none());
    let provider = client.send_buffered(grant(&target)).await;
    assert!(matches!(
        provider,
        Err(TransportError::Rejected(HttpError::InvalidProxyUrl { name })) if name == "http"
    ));
    assert!(origin.accept().now_or_never().is_none());
}

#[rstest]
#[case::http("HTTP_PROXY", "http")]
#[case::https("HTTPS_PROXY", "https")]
#[case::all("ALL_PROXY", "all")]
fn invalid_mount_is_distinct_from_deferred(#[case] variable: &str, #[case] mount: &str) {
    let policy =
        |value: &str| resolve_httpx(&BTreeMap::from([(variable.to_owned(), value.to_owned())]));
    let invalid = Arc::new(policy("http://user:secret@proxy:bad"));
    let error =
        ProxiedClient::build(base_builder(), &invalid, TransportLimits::DEFAULT).unwrap_err();
    assert!(matches!(error, HttpError::InvalidProxyUrl { name } if name == mount));
    ProxiedClient::outbound(&Arc::new(policy("http://:8080"))).unwrap();
    ProxiedClient::outbound(&Arc::new(policy("http://proxy:99999"))).unwrap();
}

#[test]
fn independently_deferred_mounts_can_coexist() {
    let policy = resolve_httpx(&BTreeMap::from([
        ("HTTP_PROXY".to_owned(), "http://:8080".to_owned()),
        ("HTTPS_PROXY".to_owned(), "http://proxy:99999".to_owned()),
        ("ALL_PROXY".to_owned(), "http://:90".to_owned()),
    ]));
    ProxiedClient::outbound(&Arc::new(policy)).unwrap();
}

#[tokio::test]
async fn two_deferred_mounts_still_block_direct_dispatch() {
    let policy = resolve_httpx(&BTreeMap::from([
        ("HTTP_PROXY".to_owned(), "http://:8080".to_owned()),
        ("HTTPS_PROXY".to_owned(), "http://proxy:99999".to_owned()),
    ]));
    let shared = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!("http://{}", origin.local_addr().unwrap())).unwrap();
    let request = Request::new(Method::GET, url);
    let error = timeout(DEADLINE, shared.client.execute(request))
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.is_connect());
    assert!(origin.accept().now_or_never().is_none());
}

#[test]
fn other_proxy_clients_keep_deferred_errors() {
    let environment = BTreeMap::from([("HTTP_PROXY".to_owned(), "http://proxy:bad".to_owned())]);
    let legacy = ProxyPolicy::resolve(&ProxyTrust::default(), &environment).unwrap();
    let shared = ProxiedClient::outbound(&Arc::new(legacy)).unwrap();
    let http = Url::parse("http://auth.test").unwrap();
    assert!(
        matches!(shared.rejected(&http), Some(HttpError::InvalidProxyUrl { name }) if name == "http")
    );
    assert!(
        shared
            .rejected(&Url::parse("https://auth.test").unwrap())
            .is_none()
    );
}

#[rstest]
#[case::hostname("ftp://proxy.example:8080")]
#[case::unicode_scope("ftp://[fe80::1%\u{3bb}]:3128")]
#[tokio::test]
async fn unsupported_exchange_scheme_is_rejected_before_connection(#[case] proxy: &str) {
    let shared = client("HTTPS_PROXY", proxy);
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let request = grant(&format!("https://{}", origin.local_addr().unwrap()));
    let response = UpstreamResponse::from_exchange(&shared, base_builder(), request).await;
    assert!(matches!(
        response,
        Err(TransportError::Rejected(HttpError::UnsupportedProxyScheme { scheme })) if scheme == "ftp"
    ));
    assert!(origin.accept().now_or_never().is_none());
}

#[rstest]
#[case::bad_port("proxy:bad")]
#[case::unsupported_port("ftp://proxy:bad")]
#[case::unsupported_host("ftp://256.0.0.1")]
#[case::unknown_bidi("http://\u{088f}.example")]
#[case::scope("http://[fe80::1%\u{3bb}]:3128")]
#[case::encoded_joiner("http://xn--ngba799qt29t\u{3002}example:8080")]
#[case::unsupported_address("ftp://[invalid%\u{3bb}]:3128")]
#[case::unsupported_scope("ftp://[fe80::1%]:3128")]
#[case::unsupported_scope_port("ftp://[fe80::1%\u{3bb}]:bad")]
#[tokio::test]
async fn unused_invalid_proxy(#[case] proxy: &str) {
    let policy = Arc::new(resolve_httpx(&BTreeMap::from([(
        "HTTP_PROXY".to_owned(),
        proxy.to_owned(),
    )])));
    let failure = ProxiedClient::outbound(&policy).unwrap_err();
    assert!(matches!(failure, HttpError::InvalidProxyUrl { name } if name == "http"));
    // An exchange can be handed a previously built provider client with a separate exchange policy.
    let mut shared = ProxiedClient::outbound(&Arc::new(resolve_httpx(&BTreeMap::new()))).unwrap();
    shared.policy = policy;
    let url = Url::parse("https://127.0.0.1:1").unwrap();
    let error = shared
        .execute(Request::new(Method::GET, url))
        .await
        .unwrap_err();
    assert!(matches!(error, HttpError::InvalidProxyUrl { name } if name == "http"));
    rejected(&shared, "https").await;
}

fn loopback_tls() -> (TlsAcceptor, ClientBuilder) {
    let signed =
        generate_simple_self_signed(vec!["127.0.0.1".to_owned(), "auth.test".to_owned()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(signed.signing_key.serialize_der());
    let cert = signed.cert.der();
    let server = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], PrivateKeyDer::Pkcs8(key))
        .unwrap();
    let builder = base_builder().tls_certs_only([Certificate::from_der(cert).unwrap()]);
    (TlsAcceptor::from(Arc::new(server)), builder)
}

async fn tls_post(listener: &TcpListener, tls: TlsAcceptor) -> String {
    let (socket, _) = listener.accept().await.unwrap();
    let mut connection = tls.accept(socket).await.unwrap();
    let mut post = Vec::new();
    while !post.ends_with(b"\r\n\r\n{}") {
        post.push(connection.read_u8().await.unwrap());
    }
    connection
        .write_all(&reply(&["200 OK", "content-length: 0"], b""))
        .await
        .unwrap();
    connection.shutdown().await.unwrap();
    String::from_utf8(post).unwrap()
}

#[tokio::test]
async fn exchange_uses_tls_proxy() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let value = format!("https://{}", listener.local_addr().unwrap());
    let shared = client("ALL_PROXY", &value);
    let request = grant("http://127.0.0.1:1");
    let (tls, builder) = loopback_tls();
    let exchange = UpstreamResponse::from_exchange(&shared, builder, request);
    let (response, post) = timeout(DEADLINE, async {
        tokio::join!(exchange, tls_post(&listener, tls))
    })
    .await
    .unwrap();
    assert_eq!(response.unwrap().status, 200);
    assert!(post.starts_with("POST http://127.0.0.1:1/oauth/token HTTP/1.1\r\n"));
}

#[rstest]
#[case::wide("http://proxy.example:99999")]
#[case::empty("http://:8080")]
#[case::space("http://proxy host:8080")]
#[case::brace("http://proxy{test}.example:8080")]
#[case::encoded("http://%31%32%37.1:8080")]
#[case::backslash("http://proxy\\other:8080")]
#[case::tls_scope("https://[::1%eth0]:3128")]
#[case::tls_short("https://127.1:3128")]
#[case::too_long(&format!("http://{}", "a".repeat(0xFFF9)))]
#[tokio::test]
async fn fails_only_on_selection(#[case] proxy: &str) {
    let shared = client("HTTP_PROXY", proxy);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let request = grant(&format!("https://{}", listener.local_addr().unwrap()));
    let (tls, builder) = loopback_tls();
    let exchange = UpstreamResponse::from_exchange(&shared, builder, request);
    let (response, post) = timeout(DEADLINE, async {
        tokio::join!(exchange, tls_post(&listener, tls))
    })
    .await
    .unwrap();
    assert_eq!(response.unwrap().status, 200);
    assert!(post.starts_with("POST /oauth/token HTTP/1.1\r\n"));
    rejected(&shared, "http").await;
}

#[rstest]
#[case::scoped("[::ffff:127.0.0.1%1]")]
#[case::short("127.1")]
#[tokio::test]
async fn scoped_tls_never_connects(#[case] host: &str) {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = proxy.local_addr().unwrap().port();
    let shared = client("HTTP_PROXY", &format!("https://{host}:{port}"));
    rejected(&shared, "http").await;
    assert!(proxy.accept().now_or_never().is_none());
}

#[rstest]
#[case::short("127.1")]
#[case::zero_octet("127.0.1")]
#[tokio::test]
async fn provider_connects_to_short_ip(#[case] host: &str) {
    let proxy = serve(
        reply(
            &["407 Proxy Authentication Required", "content-length: 0"],
            b"",
        ),
        Duration::ZERO,
    )
    .await;
    let port = proxy.base.port().unwrap();
    let shared = client("HTTPS_PROXY", &format!("http://us@er:pw:1@{host}:{port}"));
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = origin.local_addr().unwrap();
    shared
        .send_buffered(grant(&format!("https://{address}")))
        .await
        .unwrap_err();
    assert!(origin.accept().now_or_never().is_none());
    let heads = proxy.heads.lock().unwrap();
    let [connect] = heads.as_slice() else {
        panic!("expected exactly one CONNECT");
    };
    assert!(connect.starts_with(&format!("CONNECT {address} HTTP/1.1\r\n")));
    assert!(
        connect
            .lines()
            .any(|line| line.eq_ignore_ascii_case("accept: */*"))
    );
    assert!(
        connect
            .lines()
            .any(|line| line.eq_ignore_ascii_case("proxy-authorization: Basic dXNAZXI6cHc6MQ=="))
    );
}

struct Loopback {
    host: &'static str,
    address: SocketAddr,
    resolved: AtomicBool,
}

impl dns::Resolve for Loopback {
    fn resolve(&self, name: Name) -> Resolving {
        assert_eq!(name.as_str(), self.host);
        self.resolved.store(true, Ordering::SeqCst);
        let addresses: Addrs = Box::new(once(self.address));
        Box::pin(async move { Ok(addresses) })
    }
}

#[rstest]
#[case::short("http://127.1:8080")]
#[case::wide("http://proxy.example:99999")]
#[case::empty("http://:8080")]
#[case::scope("http://[fe80::1%eth0]:8080")]
#[case::rtl("http://3proxy.\u{645}\u{62b}\u{627}\u{644}:8080")]
#[tokio::test]
async fn unused_proxy_preserves_dns(#[case] proxy: &str) {
    let policy = resolve_httpx(&BTreeMap::from([(
        "HTTP_PROXY".to_owned(),
        proxy.to_owned(),
    )]));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (tls, builder) = loopback_tls();
    let resolver = Arc::new(Loopback {
        host: "auth.test",
        address,
        resolved: AtomicBool::new(false),
    });
    let configured = builder.dns_resolver(Arc::clone(&resolver));
    let shared =
        ProxiedClient::build(configured, &Arc::new(policy), TransportLimits::DEFAULT).unwrap();
    let request = grant(&format!("https://auth.test:{}", address.port()));
    let (response, post) = timeout(DEADLINE, async {
        tokio::join!(shared.send_buffered(request), tls_post(&listener, tls))
    })
    .await
    .unwrap();
    assert_eq!(response.unwrap().status, 200);
    assert!(resolver.resolved.load(Ordering::SeqCst));
    assert!(post.starts_with("POST /oauth/token HTTP/1.1\r\n"));
}

#[rstest]
#[case::scope("[::ffff:127.0.0.1%1]")]
#[case::trailing_dot("127.1.")]
#[case::percent_encoded("%31%32%37.1")]
#[case::hex("0x7f.1")]
#[case::octal("0177.1")]
#[tokio::test]
async fn shared_client_rejects_unrepresentable_proxy_locally(#[case] host: &str) {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = proxy.local_addr().unwrap().port();
    let shared = client("HTTP_PROXY", &format!("http://user:pw@{host}:{port}"));
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = format!("http://{}", origin.local_addr().unwrap());
    let provider = shared.send_buffered(grant(&target)).await;
    assert!(
        matches!(provider, Err(TransportError::Rejected(HttpError::InvalidProxyUrl { name })) if name == "http")
    );
    let request = Request::new(Method::GET, Url::parse(&target).unwrap());
    let raw = timeout(DEADLINE, shared.client.execute(request))
        .await
        .unwrap()
        .unwrap_err();
    assert!(raw.is_connect());
    assert!(proxy.accept().now_or_never().is_none());
    assert!(origin.accept().now_or_never().is_none());
}

#[rstest]
#[case::http("HTTP_PROXY")]
#[case::all("ALL_PROXY")]
#[tokio::test]
async fn provider_preserves_proxy_dns_and_http_accept(#[case] mount: &str) {
    let proxy = serve(reply(&["200 OK", "content-length: 0"], b""), Duration::ZERO).await;
    let address = proxy.base.authority().parse::<SocketAddr>().unwrap();
    let policy = resolve_httpx(&BTreeMap::from([
        (
            mount.to_owned(),
            format!("http://rejected.invalid:{}", address.port()),
        ),
        ("HTTPS_PROXY".to_owned(), "http://:8080".to_owned()),
    ]));
    let builder = base_builder().resolve("rejected.invalid", address);
    let shared =
        ProxiedClient::build(builder, &Arc::new(policy), TransportLimits::DEFAULT).unwrap();
    let mut request = grant("http://127.0.0.1:1");
    request
        .headers
        .insert(ACCEPT, HeaderValue::from_static("application/json"));
    assert_eq!(shared.send_buffered(request).await.unwrap().status, 200);
    let heads = proxy.heads.lock().unwrap();
    let [post] = heads.as_slice() else {
        panic!("expected exactly one forwarded request");
    };
    assert!(post.starts_with("POST http://127.0.0.1:1/oauth/token HTTP/1.1\r\n"));
    assert!(post.contains("accept: application/json\r\n"));
}

#[async_trait]
impl Resolve for Loopback {
    async fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        assert_eq!(host, self.host);
        assert_eq!(port, self.address.port());
        self.resolved.store(true, Ordering::SeqCst);
        Ok(vec![self.address])
    }
}

#[rstest]
#[case::rtl("3proxy.\u{645}\u{62b}\u{627}\u{644}", "3proxy.xn--mgbh0fb")]
#[case::scope("[fe80::1%eth0]", "fe80::1%eth0")]
#[case::short("127.1", "127.1")]
#[case::overridden_short("127.2", "127.2")]
#[case::trailing_dot("127.1.", "127.1.")]
#[tokio::test]
async fn exchange_uses_raw_host(#[case] input: &str, #[case] host: &'static str) {
    let proxy = serve(reply(&["200 OK", "content-length: 0"], b""), Duration::ZERO).await;
    let address = proxy.base.authority().parse::<SocketAddr>().unwrap();
    let value = format!("http://user:%FF@{input}:{}", address.port());
    let shared = client("HTTP_PROXY", &value);
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = format!("http://{}", origin.local_addr().unwrap());
    let resolver = Arc::new(Loopback {
        host,
        address,
        resolved: AtomicBool::new(false),
    });
    let unrelated = TcpListener::bind(("127.0.0.2", address.port()))
        .await
        .unwrap();
    let builder = base_builder().resolve("exchange.invalid", unrelated.local_addr().unwrap());
    let response = UpstreamResponse::exchange_with_dns(
        &shared,
        builder,
        grant(&target),
        Arc::<Loopback>::clone(&resolver),
    )
    .await
    .unwrap();
    assert_eq!(response.status, 200);
    assert!(resolver.resolved.load(Ordering::SeqCst));
    assert!(unrelated.accept().now_or_never().is_none());
    assert!(origin.accept().now_or_never().is_none());
    let heads = proxy.heads.lock().unwrap();
    let [post] = heads.as_slice() else {
        panic!("expected exactly one forwarded request");
    };
    assert!(post.starts_with(&format!("POST {target}/oauth/token HTTP/1.1\r\n")));
    assert!(post.contains("proxy-authorization: Basic dXNlcjrvv70=\r\n"));
}

#[tokio::test]
async fn bypass_undialable_endpoint() {
    let origin = serve(reply(&["200 OK", "content-length: 0"], b""), Duration::ZERO).await;
    let policy = resolve_httpx(&BTreeMap::from([
        ("ALL_PROXY".to_owned(), "http://proxy host".to_owned()),
        ("NO_PROXY".to_owned(), "127.0.0.1".to_owned()),
    ]));
    let shared = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let request = grant(origin.base.as_str());
    let response = UpstreamResponse::from_exchange(&shared, base_builder(), request)
        .await
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(origin.heads.lock().unwrap().len(), 1);
}
