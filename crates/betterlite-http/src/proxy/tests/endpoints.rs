#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::proxy::bypass::resolve_httpx;
use futures_util::FutureExt as _;
use rcgen::generate_simple_self_signed;
use reqwest::header::HeaderMap;
use reqwest::{Certificate, ClientBuilder, Method, Url};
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
use crate::proxy::outbound::{OutboundRequest, RequestBody};
use crate::proxy::routing::exchange_with_dns;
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
    assert!(matches!(provider, Err(TransportError::Connect(_))));
    assert!(origin.accept().now_or_never().is_none());
}

#[rstest]
#[case::bad_port("proxy:bad")]
#[case::unknown_bidi("http://\u{088f}.example")]
#[case::scope("http://[fe80::1%\u{3bb}]:3128")]
#[tokio::test]
async fn unused_invalid_proxy(#[case] proxy: &str) {
    let shared = client("HTTP_PROXY", proxy);
    rejected(&shared, "https").await;
}

fn loopback_tls() -> (TlsAcceptor, ClientBuilder) {
    let signed = generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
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
#[case::too_long(&format!("http://{}", "a".repeat(65_529)))]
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

#[tokio::test]
async fn scoped_tls_never_connects() {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = proxy.local_addr().unwrap().port();
    let shared = client(
        "HTTP_PROXY",
        &format!("https://[::ffff:127.0.0.1%1]:{port}"),
    );
    rejected(&shared, "http").await;
    assert!(proxy.accept().now_or_never().is_none());
}

#[tokio::test]
async fn provider_connects_to_short_ip() {
    let proxy = serve(
        reply(
            &["407 Proxy Authentication Required", "content-length: 0"],
            b"",
        ),
        Duration::ZERO,
    )
    .await;
    let port = proxy.base.port().unwrap();
    let shared = client("HTTPS_PROXY", &format!("http://us@er:pw:1@127.1:{port}"));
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
            .any(|line| line.eq_ignore_ascii_case("proxy-authorization: Basic dXNAZXI6cHc6MQ=="))
    );
}

struct Loopback {
    host: &'static str,
    address: SocketAddr,
}

#[async_trait]
impl Resolve for Loopback {
    async fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        assert_eq!(host, self.host);
        assert_eq!(port, self.address.port());
        Ok(vec![self.address])
    }
}

#[rstest]
#[case::rtl("3proxy.\u{645}\u{62b}\u{627}\u{644}", "3proxy.xn--mgbh0fb")]
#[case::scope("[fe80::1%eth0]", "fe80::1%eth0")]
#[case::short("127.1", "127.1")]
#[tokio::test]
async fn exchange_uses_raw_host(#[case] input: &str, #[case] host: &'static str) {
    let proxy = serve(reply(&["200 OK", "content-length: 0"], b""), Duration::ZERO).await;
    let address = proxy.base.authority().parse::<SocketAddr>().unwrap();
    let value = format!("http://user:%FF@{input}:{}", address.port());
    let shared = client("HTTP_PROXY", &value);
    let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = format!("http://{}", origin.local_addr().unwrap());
    let resolver = Loopback { host, address };
    let response = exchange_with_dns(&shared, base_builder(), grant(&target), resolver)
        .await
        .unwrap();
    assert_eq!(response.status, 200);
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
