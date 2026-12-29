#![cfg(test)]

use std::collections::BTreeMap;
use std::env;
use std::fmt::Debug;
use std::fs::{self, File};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::proxy::bypass::resolve_httpx;
use betterlite_config::types::ProxyTrust;
use betterlite_test_ports::full_listener::FullListener;
use futures_util::{FutureExt as _, StreamExt as _, stream};
use rcgen::generate_simple_self_signed;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue};
use reqwest::{Certificate, ClientBuilder, Method, Request, Url};
use rstest::rstest;
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use secrecy::SecretString;
use tempfile::NamedTempFile;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream as Connection};
use tokio::task::{JoinSet, yield_now};
use tokio::time::{advance, sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tracing::subscriber::set_default;

use crate::error::HttpError;
use crate::proxy::limits::{HTTP1_PARSER_CEILING, TransportLimits};
use crate::proxy::outbound::{OutboundRequest, RequestBody};
use crate::proxy::transport_error::TransportError;
use crate::proxy::{JsonPost, ProxiedClient, UpstreamResponse, base_builder};

// nothing listens on port 1, so a request that skips its proxy fails at once
const CLOSED: &str = "http://127.0.0.1:1/v1/models";

// past basic_auth the password lives only as base64 in Proxy-Authorization, so a leak can skip the plaintext
const LEAKS: [&str; 3] = ["secret", "dXNlcjpzZWNyZXQ=", "dXNAZXI6cEBzczpzZWNyZXQ="];

fn proxy_certificate(host: &str) -> (TlsAcceptor, String) {
    let signed = generate_simple_self_signed(vec![host.to_owned()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(signed.signing_key.serialize_der());
    let cert = signed.cert.der();
    let mut server = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], PrivateKeyDer::Pkcs8(key))
        .unwrap();
    server.alpn_protocols = vec![b"http/1.1".to_vec()];
    (TlsAcceptor::from(Arc::new(server)), signed.cert.pem())
}

async fn connect_head<Socket>(stream: &mut Socket) -> String
where
    Socket: AsyncRead + Unpin,
{
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        assert!(head.len() < 8192);
        head.push(stream.read_u8().await.unwrap());
    }
    String::from_utf8(head).unwrap()
}

async fn proxy_tunnel(listener: &TcpListener, tls: TlsAcceptor) -> Option<String> {
    let (socket, _) = listener.accept().await.unwrap();
    let mut record = [0_u8; 1];
    assert_eq!(socket.peek(&mut record).await.unwrap(), 1);
    // A plaintext CONNECT would start with C instead of a TLS handshake record.
    assert_eq!(record, [22]);
    let mut stream = tls.accept(socket).await.ok()?;
    let head = connect_head(&mut stream).await;
    stream
        .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
        .await
        .unwrap();
    Some(head)
}

fn exchange_client(address: SocketAddr, roots: &[String]) -> (ProxiedClient, NamedTempFile) {
    let file = NamedTempFile::new().unwrap();
    fs::write(file.path(), roots.concat()).unwrap();
    let environment = BTreeMap::from([
        (
            "HTTPS_PROXY".to_owned(),
            format!("https://user:secret@{address}"),
        ),
        ("NO_PROXY".to_owned(), "api.openai.com".to_owned()),
        (
            "SSL_CERT_FILE".to_owned(),
            file.path().to_str().unwrap().to_owned(),
        ),
    ]);
    let policy = Arc::new(resolve_httpx(&environment));
    let certificates = roots
        .iter()
        .map(|pem| Certificate::from_pem(pem.as_bytes()).unwrap());
    let builder = base_builder().http1_only().tls_certs_only(certificates);
    let client = ProxiedClient::build(builder, &policy, TransportLimits::DEFAULT).unwrap();
    (client, file)
}

fn exchange_post() -> OutboundRequest {
    let mut headers = HeaderMap::new();
    headers.insert("accept-encoding", HeaderValue::from_static("gzip, deflate"));
    OutboundRequest {
        method: Method::POST,
        url: Url::parse("https://auth.openai.com/oauth/token").unwrap(),
        query: Vec::new(),
        headers,
        body: RequestBody::Json(b"{}".to_vec()),
        deadline: Duration::from_secs(10),
    }
}

enum Dispatch {
    Shared,
    Exchange,
}

#[rstest]
#[case::trusted(
    "127.0.0.1",
    true,
    Some("CONNECT auth.openai.com:443 HTTP/1.1"),
    Dispatch::Exchange
)]
#[case::untrusted("127.0.0.1", false, None, Dispatch::Exchange)]
#[case::wrong_host("localhost", true, None, Dispatch::Exchange)]
#[case::shared(
    "127.0.0.1",
    true,
    Some("CONNECT auth.openai.com:443 HTTP/1.1"),
    Dispatch::Shared
)]
#[tokio::test]
async fn exchange_proxy_tls(
    #[case] host: &str,
    #[case] trusted: bool,
    #[case] expected: Option<&str>,
    #[case] transport: Dispatch,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tls, certificate) = proxy_certificate(host);
    let root = if trusted {
        certificate
    } else {
        proxy_certificate(host).1
    };
    let (client, _roots) = exchange_client(listener.local_addr().unwrap(), &[root]);
    let request = exchange_post();
    let send = async {
        match transport {
            Dispatch::Shared => client.send_buffered(request).await,
            Dispatch::Exchange => UpstreamResponse::from_exchange(&client, request).await,
        }
    };
    let (result, observed) = timeout(Duration::from_secs(5), async {
        tokio::join!(send, proxy_tunnel(&listener, tls))
    })
    .await
    .unwrap();
    assert!(
        matches!(result, Err(TransportError::Connect(_))),
        "{result:?}"
    );
    assert_eq!(
        observed.as_deref().and_then(|head| head.lines().next()),
        expected
    );
    if let Some(head) = observed {
        verify_connect_headers(&head);
    }
}

fn verify_connect_headers(head: &str) {
    assert!(
        head.lines()
            .any(|line| line.eq_ignore_ascii_case("Accept: */*"))
    );
    assert!(
        head.lines()
            .any(|line| line.eq_ignore_ascii_case("Host: auth.openai.com:443"))
    );
    let authorization = head.lines().find_map(|line| {
        let (key, value) = line.split_once(": ")?;
        key.eq_ignore_ascii_case("proxy-authorization")
            .then_some(value)
    });
    assert_eq!(authorization, Some("Basic dXNlcjpzZWNyZXQ="));
}

async fn read_exchange_post<Socket>(stream: &mut Socket) -> String
where
    Socket: AsyncRead + Unpin,
{
    let head = connect_head(stream).await;
    assert!(head.starts_with("POST /oauth/token HTTP/1.1\r\n"));
    let mut body = [0_u8; 2];
    stream.read_exact(&mut body).await.unwrap();
    assert_eq!(&body, b"{}");
    head
}

async fn delayed_tunnel(
    listener: &TcpListener,
    proxy: TlsAcceptor,
    origin: TlsAcceptor,
    delay: Duration,
    status: u16,
) {
    let (socket, _) = listener.accept().await.unwrap();
    yield_now().await;
    advance(Duration::from_secs(6)).await;
    let mut tunnel = proxy.accept(socket).await.unwrap();
    verify_connect_headers(&connect_head(&mut tunnel).await);
    let fields = "X-Test: a\r\n".repeat(101);
    let answer = format!("HTTP/1.1 {status} Connection Established\r\n{fields}\r\n");
    tunnel.write_all(answer.as_bytes()).await.unwrap();
    let mut stream = origin.accept(tunnel).await.unwrap();
    assert_eq!(
        stream.get_ref().1.alpn_protocol(),
        Some(b"http/1.1".as_slice())
    );
    let sent = read_exchange_post(&mut stream).await;
    assert!(
        sent.lines()
            .any(|line| line.eq_ignore_ascii_case("Host: auth.openai.com"))
    );
    assert!(!sent.to_ascii_lowercase().contains("proxy-authorization"));
    advance(delay).await;
    let data = b"\x1f\x8b\x08\x00\x00\x00\x00\x00\x02\xff\xab\x56\x2a\xc9\xcf\x4e\xcd\x53\xb2\x52\x4a\x4c\x4e\x4e\x2d\x28\x49\x4d\x51\xaa\x05\x00\x1c\xef\x2a\x60\x14\x00\x00\x00";
    let header = format!(
        "HTTP/1.1 200 OK\r\n{fields}Content-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
        data.len()
    );
    let mut reply = header.into_bytes();
    reply.extend_from_slice(data);
    let _written = stream.write_all(&reply).await;
}

#[rstest]
#[case::inside(200, 3, false)]
#[case::combined(200, 6, true)]
#[case::no_content(204, 3, false)]
#[case::upper_success(299, 3, false)]
#[tokio::test(start_paused = true)]
async fn exchange_proxy_deadline(#[case] status: u16, #[case] seconds: u64, #[case] expired: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (proxy, proxy_root) = proxy_certificate("127.0.0.1");
    let (origin, origin_root) = proxy_certificate("auth.openai.com");
    let (client, _roots) =
        exchange_client(listener.local_addr().unwrap(), &[proxy_root, origin_root]);
    let request = exchange_post();
    let (result, ()) = tokio::join!(
        UpstreamResponse::from_exchange(&client, request),
        delayed_tunnel(
            &listener,
            proxy,
            origin,
            Duration::from_secs(seconds),
            status
        )
    );
    if expired {
        assert!(
            matches!(result, Err(TransportError::Deadline(_))),
            "{result:?}"
        );
    } else {
        let response = result.unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, br#"{"token":"accepted"}"#);
    }
}

fn direct_exchange(
    address: SocketAddr,
    roots: &NamedTempFile,
    bypass: bool,
) -> (ProxiedClient, OutboundRequest) {
    let path = roots.path().to_str().unwrap().to_owned();
    let mut env = BTreeMap::from([
        ("SSL_CERT_FILE".to_owned(), path),
        ("HTTP_PROXY".to_owned(), "http://:8080".to_owned()),
    ]);
    if bypass {
        env.insert("HTTPS_PROXY".to_owned(), "https://127.0.0.1:1".to_owned());
        env.insert("NO_PROXY".to_owned(), address.to_string());
    }
    let client = ProxiedClient::outbound(&Arc::new(resolve_httpx(&env))).unwrap();
    let mut request = exchange_post();
    request.url = Url::parse(&format!("https://{address}/oauth/token")).unwrap();
    (client, request)
}

#[rstest]
#[case::bypass(true)]
#[case::direct(false)]
#[tokio::test]
async fn missing_exchange_roots(#[case] bypass: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let file = NamedTempFile::new().unwrap();
    let (client, request) = direct_exchange(listener.local_addr().unwrap(), &file, bypass);
    file.close().unwrap();
    let error = timeout(
        Duration::from_secs(3),
        UpstreamResponse::from_exchange(&client, request),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(matches!(error, TransportError::Connect(_)));
    assert!(format!("{error:?}").contains("ReadCa"));
    assert!(listener.accept().now_or_never().is_none());
}

const GZIP_OAUTH: &str = "1f8b08000000000002ffab564a2d2aca2f52b252cacc2b4bccc94c894fcec94ccd2b51d2514ace4f49058a17a596e567a7a628d50200ed1cb6b02b000000";
const ZLIB_OAUTH: &str = "789cab564a2d2aca2f52b252cacc2b4bccc94c894fcec94ccd2b51d2514ace4f49058a17a596e567a7a628d5020050030f23";
const RAW_OAUTH: &str =
    "ab564a2d2aca2f52b252cacc2b4bccc94c894fcec94ccd2b51d2514ace4f49058a17a596e567a7a628d50200";
const STACKED_OAUTH: &str = "789c93efe6600001a6ffabc3bc74b54ee9076d0a3a7546dbfbcc499f4eff73277dce6a075e0af43ae7efc9da25be74dad3f4e5cb34ae3231bc95d9b6411ba80b00df58187c";

enum Decoding {
    Json,
    Encoded,
    Failed,
}

async fn oauth_reply(listener: TcpListener, tls: TlsAcceptor, encoding: &str, bytes: &[u8]) {
    let (socket, _) = listener.accept().await.unwrap();
    let mut stream = tls.accept(socket).await.unwrap();
    let _head = read_exchange_post(&mut stream).await;
    let response = reply(
        &[
            "401 Unauthorized",
            &format!("content-encoding: {encoding}"),
            &format!("content-length: {}", bytes.len()),
        ],
        bytes,
    );
    stream.write_all(&response).await.unwrap();
}

#[rstest]
#[case::bypass(true, "gzip", GZIP_OAUTH, Decoding::Json)]
#[case::direct(false, "deflate", ZLIB_OAUTH, Decoding::Json)]
#[case::mixed(true, "GZip", GZIP_OAUTH, Decoding::Encoded)]
#[case::stacked(false, "gzip, deflate", STACKED_OAUTH, Decoding::Encoded)]
#[case::raw(false, "deflate", RAW_OAUTH, Decoding::Failed)]
#[tokio::test]
async fn compressed_oauth(
    #[case] bypass: bool,
    #[case] encoding: &str,
    #[case] data: &str,
    #[case] expected: Decoding,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (tls, certificate) = proxy_certificate("127.0.0.1");
    let file = NamedTempFile::new().unwrap();
    fs::write(file.path(), certificate).unwrap();
    let (client, request) = direct_exchange(listener.local_addr().unwrap(), &file, bypass);
    let bytes = hex::decode(data).unwrap();
    let serve = oauth_reply(listener, tls, encoding, &bytes);
    let (response, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(UpstreamResponse::from_exchange(&client, request), serve)
    })
    .await
    .unwrap();
    let body = match expected {
        Decoding::Json => br#"{"error":"invalid_client","code":"revoked"}"#.as_slice(),
        Decoding::Encoded => bytes.as_slice(),
        Decoding::Failed => {
            assert!(
                matches!(response, Err(TransportError::Body(_))),
                "{response:?}"
            );
            return;
        }
    };
    let actual = response.unwrap();
    assert_eq!(actual.status, 401);
    assert_eq!(actual.body, body);
}

#[tokio::test]
async fn exchange_mock_skips_proxy() {
    let environment =
        BTreeMap::from([("HTTPS_PROXY".to_owned(), "https://127.0.0.1:1".to_owned())]);
    let mut client = ProxiedClient::outbound(&Arc::new(resolve_httpx(&environment))).unwrap();
    client.network_mock = true;
    let actual = UpstreamResponse::from_exchange(&client, exchange_post())
        .await
        .unwrap();
    assert_eq!(actual.status, 200);
}

#[rstest]
#[case::http("HTTP_PROXY")]
#[case::all("ALL_PROXY")]
#[tokio::test]
async fn forwarded_accept(#[case] mount: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let policy = resolve_httpx(&BTreeMap::from([(mount.to_owned(), proxy)]));
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let mut request = Request::new(Method::GET, Url::parse(CLOSED).unwrap());
    let accept = HeaderValue::from_static("application/octet-stream");
    request.headers_mut().insert(ACCEPT, accept);
    let serve = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let head = connect_head(&mut socket).await;
        socket
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
        head.to_ascii_lowercase()
    };
    let (result, head) = timeout(Duration::from_secs(5), async {
        tokio::join!(client.execute(request), serve)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().status(), 204);
    assert!(head.starts_with("get http://127.0.0.1:1/v1/models http/1.1"));
    assert!(head.contains("\r\naccept: application/octet-stream\r\n"));
    assert!(!head.contains("accept: */*"));
}

#[tokio::test]
async fn exchange_verifies_origin_after_204() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (proxy, proxy_root) = proxy_certificate("127.0.0.1");
    let (origin, wrong_root) = proxy_certificate("another.example");
    let (client, _roots) =
        exchange_client(listener.local_addr().unwrap(), &[proxy_root, wrong_root]);
    let handshake = async {
        let (socket, _) = listener.accept().await.unwrap();
        let mut tunnel = proxy.accept(socket).await.unwrap();
        verify_connect_headers(&connect_head(&mut tunnel).await);
        tunnel
            .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
            .await
            .unwrap();
        origin.accept(tunnel).await.unwrap_err();
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(
            UpstreamResponse::from_exchange(&client, exchange_post()),
            handshake
        )
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(TransportError::Connect(_))));
}

#[tokio::test]
async fn exchange_proxy_rejects_300() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let environment = BTreeMap::from([("ALL_PROXY".to_owned(), proxy)]);
    let client = ProxiedClient::outbound(&Arc::new(resolve_httpx(&environment))).unwrap();
    let handle = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let text = connect_head(&mut socket).await;
        assert!(text.starts_with("CONNECT auth.openai.com:443 HTTP/1.1\r\n"));
        assert!(!text.to_ascii_lowercase().contains("proxy-authorization"));
        socket
            .write_all(b"HTTP/1.1 300 Multiple Choices\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        assert_eq!(socket.read(&mut [0_u8; 1]).await.unwrap(), 0);
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(
            UpstreamResponse::from_exchange(&client, exchange_post()),
            handle
        )
    })
    .await
    .unwrap();
    let Err(TransportError::Connect(error)) = result else {
        panic!("CONNECT 300 should fail before the origin handshake");
    };
    assert!(format!("{error:?}").contains("300"));
}

async fn answer(listener: &TcpListener) -> String {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
    stream.write_all(reply).await.unwrap();
    let text = String::from_utf8(head).unwrap();
    let request_line = text.lines().next().unwrap().to_owned();
    let authorization = text
        .lines()
        .find_map(|line| line.strip_prefix("proxy-authorization: "))
        .unwrap_or("none");
    format!("{request_line}|{authorization}")
}

#[rstest]
#[case::forwards_absolute_form(&[("HTTP_PROXY", "http://us%40er:p%40ss%3Asecret@LISTENER")], CLOSED, "GET http://127.0.0.1:1/v1/models HTTP/1.1|Basic dXNAZXI6cEBzczpzZWNyZXQ=")]
#[case::forwards_without_credentials(&[("HTTP_PROXY", "LISTENER")], CLOSED, "GET http://127.0.0.1:1/v1/models HTTP/1.1|none")]
#[case::scheme_proxy_beats_all_proxy(&[("ALL_PROXY", "http://127.0.0.1:1"), ("HTTP_PROXY", "LISTENER")], CLOSED, "GET http://127.0.0.1:1/v1/models HTTP/1.1|none")]
#[case::bypassed_host_goes_direct(&[("HTTP_PROXY", "http://user:secret@127.0.0.1:1"), ("NO_PROXY", "127.0.0.1")], "http://LISTENER/v1/models", "GET /v1/models HTTP/1.1|none")]
#[case::unsupported_scheme_fails_by_name(&[("HTTP_PROXY", "socks5://user:secret@LISTENER")], CLOSED, "error|the proxy for this request uses socks5://, and only http:// proxies are supported")]
#[case::invalid_url_fails_by_name(&[("HTTP_PROXY", "http://user:secret@LISTENER:99999")], CLOSED, "error|the http proxy URL is not valid")]
#[case::dropped_proxy_warns_without_password(&[("AIOHTTP_TRUST_ENV", "true"), ("DISABLE_AIOHTTP_TRUST_ENV", "true"), ("HTTP_PROXY", "https://user:secret@127.0.0.1:1")], "http://LISTENER/v1/models", "GET /v1/models HTTP/1.1|none warned")]
#[tokio::test]
async fn http_proxies_proxy_policy_tests_behavior(
    #[case] variables: &[(&str, &str)],
    #[case] target: &str,
    #[case] expected: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let environment = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.replace("LISTENER", &address)))
        .collect();
    let case = thread::current().name().unwrap().replace("::", "-");
    let log_path = env::temp_dir().join(format!("betterlite-proxy-{}-{case}", process::id()));
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(Arc::new(File::create(&log_path).unwrap()))
        .finish();
    let _guard = set_default(subscriber);
    let trust = ProxyTrust::default();
    let policy = Arc::new(ProxyPolicy::resolve(&trust, &environment).unwrap());
    let client =
        ProxiedClient::build(ClientBuilder::new(), &policy, TransportLimits::DEFAULT).unwrap();
    let url = Url::parse(&target.replace("LISTENER", &address)).unwrap();
    let request = Request::new(Method::GET, url);
    let (mut observed, error_debug) = if expected.starts_with("error|") {
        let error = client.execute(request).await.unwrap_err();
        (format!("error|{error}"), format!("{error:?}"))
    } else {
        let proxy_side = async { Ok::<_, HttpError>(answer(&listener).await) };
        let (_response, exchange) = tokio::try_join!(client.execute(request), proxy_side).unwrap();
        (exchange, String::new())
    };
    let debug = format!("{client:?}{error_debug}");
    let written = fs::read_to_string(&log_path).unwrap();
    fs::remove_file(&log_path).unwrap();
    if written.contains("proxy setting ignored") {
        observed.push_str(" warned");
    }
    assert_eq!(observed, expected);
    let leaked: Vec<&str> = LEAKS
        .into_iter()
        .filter(|leak| written.contains(leak) || debug.contains(leak))
        .collect();
    assert_eq!(leaked, Vec::<&str>::new());
}

async fn reply_after(listener: TcpListener, delay: Duration) -> String {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut received = Vec::new();
    while !received.ends_with(b"\r\n\r\n{}") {
        received.push(stream.read_u8().await.unwrap());
    }
    sleep(delay).await;
    let reply = b"HTTP/1.1 201 Created\r\nx-request-id: r1\r\ncontent-length: 5\r\nconnection: close\r\n\r\nhello";
    let _written = stream.write_all(reply).await;
    String::from_utf8(received).unwrap()
}

#[rstest]
#[case::body_at_the_limit(5, Duration::ZERO, "201 hello")]
#[case::body_over_the_limit(4, Duration::ZERO, "the response body is larger than 4 bytes")]
#[case::slower_than_the_timeout(5, Duration::from_secs(2), "the request timed out")]
#[tokio::test(start_paused = true)]
async fn posts_json_with_a_bearer_key_and_bounded_answer(
    #[case] body_limit: usize,
    #[case] delay: Duration,
    #[case] expected: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let client = ProxiedClient::outbound(&policy).unwrap();
    let post = JsonPost {
        url: Url::parse(&format!("http://{address}/v1/chat/completions")).unwrap(),
        authorization: SecretString::from("Bearer sk-test"),
        headers: vec![("OpenAI-Organization", "org-1".to_owned())],
        body: b"{}".to_vec(),
        timeout: Duration::from_millis(300),
        body_limit,
    };
    let (sent, answered) = tokio::join!(reply_after(listener, delay), client.post_json(post));
    assert!(sent.contains("POST /v1/chat/completions HTTP/1.1"));
    assert!(sent.contains("authorization: Bearer sk-test"));
    assert!(sent.contains("openai-organization: org-1"));
    assert!(sent.contains("content-type: application/json"));
    assert!(sent.contains("accept: application/json"));
    let observed = answered.map_or_else(
        |error| error.to_string(),
        |response| {
            assert_eq!(response.headers.get("x-request-id").unwrap(), "r1");
            format!(
                "{} {}",
                response.status,
                String::from_utf8(response.body).unwrap()
            )
        },
    );
    assert_eq!(observed, expected);
}

#[test]
fn the_authorization_value_is_marked_sensitive() {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let client = ProxiedClient::outbound(&policy).unwrap();
    let post = JsonPost {
        url: Url::parse(CLOSED).unwrap(),
        authorization: SecretString::from("Basic dXNlcjpwYXNz"),
        headers: Vec::new(),
        body: Vec::new(),
        timeout: Duration::from_secs(5),
        body_limit: 1,
    };
    let request = client.json_request(post, "application/json").unwrap();
    let value = request.headers().get("authorization").unwrap();
    assert_eq!(value.to_str().unwrap(), "Basic dXNlcjpwYXNz");
    assert!(value.is_sensitive());
}

#[tokio::test]
async fn reports_a_refused_connection_as_a_failed_request() {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let client = ProxiedClient::outbound(&policy).unwrap();
    let post = JsonPost {
        url: Url::parse(CLOSED).unwrap(),
        authorization: SecretString::from("Bearer sk-test"),
        headers: Vec::new(),
        body: Vec::new(),
        timeout: Duration::from_secs(5),
        body_limit: 1,
    };
    let error = client.post_json(post).await.unwrap_err();
    assert!(matches!(error, HttpError::Request(_)), "{error:?}");
}

pub(crate) struct Server {
    pub(crate) base: Url,
    pub(crate) heads: Arc<Mutex<Vec<String>>>,
    pub(crate) connections: Arc<AtomicUsize>,
    _full: Option<FullListener>,
    _tasks: JoinSet<()>,
}

pub(crate) fn reply(head: &[&str], body: &[u8]) -> Vec<u8> {
    let mut bytes = format!("HTTP/1.1 {}\r\n\r\n", head.join("\r\n")).into_bytes();
    bytes.extend_from_slice(body);
    bytes
}

// content-length is the compressed size, as on the wire
fn encoded(encoding: &str, body_hex: &str) -> Vec<u8> {
    let body = hex::decode(body_hex).unwrap();
    reply(
        &[
            "200 OK",
            &format!("content-encoding: {encoding}"),
            &format!("content-length: {}", body.len()),
        ],
        &body,
    )
}

const GZIP_OK: &str = "1f8b08000000000002ffcbcf060047dddc7902000000";
const DEFLATE_OK: &str = "789ccbcf0600014b00db";
const GZIP_4096_ZEROS: &str =
    "1f8b08000000000002ffedc1010d000000c2a0f74f6d0f0714000000f06e11001cc700100000";

fn header_end(buffer: &[u8]) -> Option<usize> {
    buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|start| start.saturating_add(4))
}

async fn fill(stream: &mut Connection, buffer: &mut Vec<u8>) -> bool {
    let mut chunk = [0_u8; 4096];
    let read = stream.read(&mut chunk).await.unwrap_or(0);
    buffer.extend_from_slice(chunk.get(..read).unwrap_or_default());
    read > 0
}

async fn read_request(stream: &mut Connection, buffer: &mut Vec<u8>) -> Option<String> {
    let end = loop {
        if let Some(end) = header_end(buffer) {
            break end;
        }
        if !fill(stream, buffer).await {
            return None;
        }
    };
    let head = String::from_utf8(buffer.get(..end)?.to_vec()).ok()?;
    let length: usize = head
        .to_ascii_lowercase()
        .lines()
        .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
        .unwrap_or(0);
    let total = end.saturating_add(length);
    while buffer.len() < total {
        if !fill(stream, buffer).await {
            return None;
        }
    }
    let body = String::from_utf8(buffer.get(end..total)?.to_vec()).ok()?;
    buffer.drain(..total);
    Some(format!("{head}{body}"))
}

async fn converse(
    mut stream: Connection,
    heads: Arc<Mutex<Vec<String>>>,
    answer: Vec<u8>,
    delay: Duration,
) {
    let closes = str::from_utf8(&answer).is_ok_and(|text| text.contains("connection: close"));
    let mut buffer = Vec::new();
    while let Some(request) = read_request(&mut stream, &mut buffer).await {
        heads.lock().unwrap().push(request);
        sleep(delay).await;
        if answer.is_empty() {
            return;
        }
        let _written = stream.write_all(&answer).await;
        if closes {
            return;
        }
    }
}

async fn accept_loop(
    listener: TcpListener,
    heads: Arc<Mutex<Vec<String>>>,
    connections: Arc<AtomicUsize>,
    answer: Vec<u8>,
    delay: Duration,
) {
    let mut open = JoinSet::new();
    while let Ok((stream, _)) = listener.accept().await {
        connections.fetch_add(1, Ordering::SeqCst);
        open.spawn(converse(stream, Arc::clone(&heads), answer.clone(), delay));
    }
}

// Answers every request on a connection with `answer` after `delay`; an empty answer closes the connection unanswered.
pub(crate) async fn serve(answer: Vec<u8>, delay: Duration) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
    let heads: Arc<Mutex<Vec<String>>> = Arc::default();
    let connections = Arc::new(AtomicUsize::new(0));
    let mut tasks = JoinSet::new();
    tasks.spawn(accept_loop(
        listener,
        Arc::clone(&heads),
        Arc::clone(&connections),
        answer,
        delay,
    ));
    Server {
        base,
        heads,
        connections,
        _full: None,
        _tasks: tasks,
    }
}

// A listener whose accept queue is full, so a further connect hangs instead of failing.
fn saturated() -> Server {
    let full = FullListener::bind().unwrap();
    Server {
        base: Url::parse(&format!("http://{}/", full.address)).unwrap(),
        heads: Arc::default(),
        connections: Arc::default(),
        _full: Some(full),
        _tasks: JoinSet::new(),
    }
}

pub(crate) fn kind<T>(value: &T) -> String
where
    T: Debug + ?Sized,
{
    format!("{value:?}")
        .chars()
        .take_while(|letter| letter.is_alphanumeric())
        .collect()
}

pub(crate) fn default_client() -> ProxiedClient {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    ProxiedClient::build(base_builder(), &policy, TransportLimits::DEFAULT).unwrap()
}

fn big_header(size: usize) -> String {
    format!("x-big: {}", "a".repeat(size))
}

async fn exchange(client: &ProxiedClient, base: &Url, index: usize, deadline: Duration) -> String {
    let mut headers = HeaderMap::new();
    let bearer = HeaderValue::try_from(format!("Bearer key-{index}")).unwrap();
    headers.insert(AUTHORIZATION, bearer);
    let request = OutboundRequest {
        method: Method::POST,
        url: base.clone(),
        query: Vec::new(),
        headers,
        body: RequestBody::Json(b"{}".to_vec()),
        deadline,
    };
    match client.send_buffered(request).await {
        Ok(response) => format!(
            "{}:{}",
            response.status,
            String::from_utf8(response.body).unwrap()
        ),
        Err(error) => kind(&error),
    }
}

struct Run {
    requests: usize,
    limits: TransportLimits,
    deadline: Duration,
}

const ONE: Run = Run {
    requests: 1,
    limits: TransportLimits::DEFAULT,
    deadline: Duration::from_secs(5),
};

#[rstest]
#[case::reuses_one_connection_without_sharing_credentials_or_cookies(Some(reply(&["200 OK", "content-length: 2", "set-cookie: sid=1"], b"ok")), Duration::ZERO, Run { requests: 3, ..ONE }, "200:ok 200:ok 200:ok conn=1")]
#[case::body_at_the_limit(Some(reply(&["200 OK", "content-length: 5"], b"hello")), Duration::ZERO, Run { limits: TransportLimits { body_bytes: 5, ..TransportLimits::DEFAULT }, ..ONE }, "200:hello conn=1")]
#[case::declared_length_over_the_limit(Some(reply(&["200 OK", "content-length: 6"], b"hellos")), Duration::ZERO, Run { limits: TransportLimits { body_bytes: 5, ..TransportLimits::DEFAULT }, ..ONE }, "BodyTooLarge conn=1")]
#[case::chunked_body_over_the_limit(Some(reply(&["200 OK", "transfer-encoding: chunked"], b"3\r\nabc\r\n3\r\ndef\r\n0\r\n\r\n")), Duration::ZERO, Run { limits: TransportLimits { body_bytes: 5, ..TransportLimits::DEFAULT }, ..ONE }, "BodyTooLarge conn=1")]
#[case::error_body_over_the_limit(Some(reply(&["500 Error", "content-length: 6"], b"hellos")), Duration::ZERO, Run { limits: TransportLimits { body_bytes: 5, ..TransportLimits::DEFAULT }, ..ONE }, "BodyTooLarge conn=1")]
#[case::headers_at_the_limit(Some(reply(&["200 OK", "content-length: 2", "x-a: 1234567890"], b"ok")), Duration::ZERO, Run { limits: TransportLimits { header_bytes: 28, ..TransportLimits::DEFAULT }, ..ONE }, "200:ok conn=1")]
#[case::headers_over_the_limit(Some(reply(&["200 OK", "content-length: 2", "x-a: 1234567890"], b"ok")), Duration::ZERO, Run { limits: TransportLimits { header_bytes: 27, ..TransportLimits::DEFAULT }, ..ONE }, "HeadersTooLarge conn=1")]
#[case::headers_over_the_limit_below_the_parser_ceiling(Some(reply(&["200 OK", "content-length: 2", &big_header(HTTP1_PARSER_CEILING - 20_000)], b"ok")), Duration::ZERO, ONE, "HeadersTooLarge conn=1")]
#[case::headers_past_the_parser_ceiling(Some(reply(&["200 OK", "content-length: 2", &big_header(HTTP1_PARSER_CEILING * 2)], b"ok")), Duration::ZERO, ONE, "Request conn=1")]
#[case::body_shorter_than_its_length(Some(reply(&["200 OK", "content-length: 10", "connection: close"], b"abc")), Duration::ZERO, ONE, "Body conn=1")]
#[case::conflicting_lengths(Some(reply(&["200 OK", "content-length: 2", "content-length: 3"], b"ok")), Duration::ZERO, ONE, "Request conn=1")]
#[case::malformed_chunk_encoding(Some(reply(&["200 OK", "transfer-encoding: chunked", "connection: close"], b"zz\r\nabc")), Duration::ZERO, ONE, "Body conn=1")]
#[case::total_deadline(Some(reply(&["200 OK", "content-length: 2"], b"ok")), Duration::from_secs(2), Run { deadline: Duration::from_millis(300), ..ONE }, "Deadline conn=1")]
#[case::read_timeout_on_a_stalled_body(Some(reply(&["200 OK", "content-length: 10"], b"abc")), Duration::ZERO, Run { limits: TransportLimits { read_timeout: Duration::from_millis(300), ..TransportLimits::DEFAULT }, ..ONE }, "Deadline conn=1")]
#[case::gzip_body_is_decoded(Some(encoded("gzip", GZIP_OK)), Duration::ZERO, ONE, "200:ok conn=1")]
#[case::deflate_body_is_decoded(
    Some(encoded("deflate", DEFLATE_OK)),
    Duration::ZERO,
    ONE,
    "200:ok conn=1"
)]
#[case::gzip_body_inflating_past_the_limit(Some(encoded("gzip", GZIP_4096_ZEROS)), Duration::ZERO, Run { limits: TransportLimits { body_bytes: 64, ..TransportLimits::DEFAULT }, ..ONE }, "BodyTooLarge conn=1")]
#[case::connect_timeout(None, Duration::ZERO, Run { limits: TransportLimits { connect_timeout: Duration::from_millis(300), ..TransportLimits::DEFAULT }, ..ONE }, "ConnectTimeout conn=0")]
#[case::no_retry_after_a_dropped_connection(
    Some(Vec::new()),
    Duration::ZERO,
    ONE,
    "Request conn=1"
)]
#[tokio::test]
async fn http_pool_tests_behavior(
    #[case] scripted: Option<Vec<u8>>,
    #[case] delay: Duration,
    #[case] run: Run,
    #[case] expected: &str,
) {
    let server = match scripted {
        Some(bytes) => serve(bytes, delay).await,
        None => saturated(),
    };
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let client = ProxiedClient::build(base_builder(), &policy, run.limits).unwrap();
    let observed: Vec<String> = stream::iter(0..run.requests)
        .then(|index| exchange(&client, &server.base, index, run.deadline))
        .collect()
        .await;
    let summary = format!(
        "{} conn={}",
        observed.join(" "),
        server.connections.load(Ordering::SeqCst)
    );
    assert_eq!(summary, expected);
    let heads = server.heads.lock().unwrap().clone();
    let malformed: Vec<&String> = heads
        .iter()
        .enumerate()
        .filter(|(index, head)| {
            let lower = head.to_ascii_lowercase();
            !head.contains(&format!("Bearer key-{index}"))
                || lower.matches("authorization:").count() != 1
                || lower.contains("\r\ncookie:")
        })
        .map(|(_, head)| head)
        .collect();
    assert_eq!(malformed, Vec::<&String>::new());
}

#[rstest]
fn replays_the_proxy_policy_corpus(#[files("fuzz/corpus/proxy_policy/*")] path: PathBuf) {
    let text = fs::read_to_string(path).unwrap();
    let (proxy, no_proxy) = text.split_once('\n').unwrap_or((&text, ""));
    let environment = BTreeMap::from([
        ("HTTPS_PROXY".to_owned(), proxy.to_owned()),
        ("NO_PROXY".to_owned(), no_proxy.to_owned()),
    ]);
    let trust = ProxyTrust::default();
    let policy = Arc::new(ProxyPolicy::resolve(&trust, &environment).unwrap());
    let target = Url::parse("https://api.example.com/v1").unwrap();
    let _route = policy.route(&target);
    let httpx = resolve_httpx(&environment);
    let _exchange = httpx.route(&target);
    ProxiedClient::build(ClientBuilder::new(), &policy, TransportLimits::DEFAULT).unwrap();
}
