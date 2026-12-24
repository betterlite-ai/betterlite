use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{CONTENT_TYPE, HOST as HOST_HEADER};
use http::request::Builder;
use http::{Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1::{SendRequest, handshake};
use hyper::upgrade;
use hyper_util::rt::TokioIo;
use rstest::rstest;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tempfile::tempdir;
use tokio::io::AsyncReadExt as _;
use tokio::net::TcpStream;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

use crate::insights_http::error::InsightsHttpError;
use crate::insights_http::origin::{
    BODY_LIMIT, COUNT_PATH, Endpoint, MESSAGES_PATH, RECORD_LIMIT, Reply,
};
use crate::insights_http::pair::{PeerInput, ProxyPair};
use crate::insights_http::transport::{
    AnthropicFixture, CONNECTION_LIMIT, HEADER_LIMIT, HOST, ORIGIN,
};

type Connections = JoinSet<Result<(), hyper::Error>>;

const COUNT_BODY: &[u8] =
    br#"{"model":"claude-sonnet-4-20250514","messages":[{"role":"user","content":"hi"}]}"#;
const COUNT_REPLY: &[u8] = br#"{"input_tokens":5000}"#;

enum Probe {
    Authority(&'static str),
    Route(Method, &'static str),
    Body(usize, StatusCode),
    Headers,
    Records,
    Connections,
    Idle,
}

fn trusted(environment: &BTreeMap<String, String>) -> RootCertStore {
    let mut roots = RootCertStore::empty();
    let authority = CertificateDer::from_pem_file(&environment["SSL_CERT_FILE"]).unwrap();
    roots.add(authority).unwrap();
    roots
}

async fn connect(
    fixture: &AnthropicFixture,
    authority: &str,
    connections: &mut Connections,
) -> Response<Incoming> {
    let stream = TcpStream::connect(fixture.address).await.unwrap();
    let (mut sender, connection) = handshake(TokioIo::new(stream)).await.unwrap();
    connections.spawn(connection.with_upgrades());
    let request = Request::builder()
        .method(Method::CONNECT)
        .uri(authority)
        .header(HOST_HEADER, authority)
        .body(Full::new(Bytes::new()))
        .unwrap();
    sender.send_request(request).await.unwrap()
}

async fn origin(
    fixture: &AnthropicFixture,
    roots: RootCertStore,
    name: &'static str,
    connections: &mut Connections,
) -> Result<SendRequest<Full<Bytes>>, io::Error> {
    let response = connect(fixture, ORIGIN, connections).await;
    assert_eq!(response.status(), StatusCode::OK);
    let upgraded = upgrade::on(response).await.unwrap();
    let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tls = TlsConnector::from(Arc::new(config))
        .connect(ServerName::try_from(name).unwrap(), TokioIo::new(upgraded))
        .await?;
    let (sender, connection) = handshake(TokioIo::new(tls)).await.unwrap();
    connections.spawn(connection);
    Ok(sender)
}

fn origin_request(method: Method, path: &str) -> Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header(HOST_HEADER, HOST)
        .header("x-api-key", "sk-ant-fixture")
        .header("anthropic-version", "2023-06-01")
        .header(CONTENT_TYPE, "application/json")
}

async fn exchange(
    sender: &mut SendRequest<Full<Bytes>>,
    request: Builder,
    body: Bytes,
) -> (StatusCode, Bytes) {
    sender.ready().await.unwrap();
    let response = sender
        .send_request(request.body(Full::new(body)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    (
        status,
        response.into_body().collect().await.unwrap().to_bytes(),
    )
}

async fn tunnel(
    fixture: &AnthropicFixture,
    connections: &mut Connections,
) -> SendRequest<Full<Bytes>> {
    let roots = trusted(&fixture.environment().unwrap());
    origin(fixture, roots, HOST, connections).await.unwrap()
}

async fn scripted_count(fixture: &AnthropicFixture, mut sender: SendRequest<Full<Bytes>>) {
    fixture.exchanges.lock().unwrap().counts.push_back(Reply {
        status: StatusCode::OK,
        content_type: "application/json",
        body: Bytes::from_static(COUNT_REPLY),
    });
    sender.ready().await.unwrap();
    let request = origin_request(Method::POST, COUNT_PATH)
        .body(Full::new(Bytes::from_static(COUNT_BODY)))
        .unwrap();
    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body, Bytes::from_static(COUNT_REPLY));
    let state = fixture.exchanges.lock().unwrap();
    assert_eq!(state.recorded.len(), 1);
    let recorded = state.recorded.first().unwrap();
    assert_eq!(recorded.endpoint, Endpoint::CountTokens);
    assert_eq!(recorded.headers["x-api-key"], "sk-ant-fixture");
    assert_eq!(recorded.headers["anthropic-version"], "2023-06-01");
    assert_eq!(recorded.body, Bytes::from_static(COUNT_BODY));
}

#[rstest]
#[case::fixture_authority(true, "api.anthropic.com")]
#[case::unknown_authority(false, "api.anthropic.com")]
#[case::other_name(true, "example.com")]
#[tokio::test]
async fn connect_origin_tls(#[case] trust_fixture: bool, #[case] name: &'static str) {
    let fixture = AnthropicFixture::start().await.unwrap();
    let environment = fixture.environment().unwrap();
    assert_eq!(
        environment["HTTPS_PROXY"],
        format!("http://{}", fixture.address)
    );
    assert_eq!(environment["NO_PROXY"], "127.0.0.1,localhost");
    let roots = if trust_fixture {
        trusted(&environment)
    } else {
        RootCertStore::empty()
    };
    let mut connections = JoinSet::new();
    let opened = origin(&fixture, roots, name, &mut connections).await;
    if trust_fixture && name == HOST {
        scripted_count(&fixture, opened.unwrap()).await;
    } else {
        assert_eq!(opened.unwrap_err().kind(), ErrorKind::InvalidData);
        assert!(fixture.exchanges.lock().unwrap().recorded.is_empty());
    }
    connections.shutdown().await;
    fixture.stop().await.unwrap();
}

// `filler` unscripted counts go first, so a probe can meet the record limit
async fn refused_request(
    fixture: &AnthropicFixture,
    filler: usize,
    request: Builder,
    expected: StatusCode,
    connections: &mut Connections,
) {
    let mut sender = tunnel(fixture, connections).await;
    for _ in 0..filler {
        let count = origin_request(Method::POST, COUNT_PATH);
        let (status, _) = exchange(&mut sender, count, Bytes::from_static(COUNT_BODY)).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
    }
    let (status, _) = exchange(&mut sender, request, Bytes::from_static(COUNT_BODY)).await;
    assert_eq!(status, expected);
    assert_eq!(fixture.exchanges.lock().unwrap().recorded.len(), filler);
}

// a body of exactly the limit is kept whole, one byte more is refused before it is recorded
async fn body_limit(
    fixture: &AnthropicFixture,
    extra: usize,
    expected: StatusCode,
    connections: &mut Connections,
) {
    let size = BODY_LIMIT.checked_add(extra).unwrap();
    let mut sender = tunnel(fixture, connections).await;
    let messages = origin_request(Method::POST, MESSAGES_PATH);
    let (status, _) = exchange(&mut sender, messages, Bytes::from(vec![b' '; size])).await;
    assert_eq!(status, expected);
    let kept: Vec<usize> = fixture
        .exchanges
        .lock()
        .unwrap()
        .recorded
        .iter()
        .map(|recorded| recorded.body.len())
        .collect();
    assert_eq!(kept, if extra == 0 { vec![size] } else { Vec::new() });
}

async fn connection_limit(fixture: &AnthropicFixture, connections: &mut Connections) {
    let mut held = Vec::new();
    for _ in 0..CONNECTION_LIMIT {
        held.push(TcpStream::connect(fixture.address).await.unwrap());
    }
    let mut refused = TcpStream::connect(fixture.address).await.unwrap();
    let mut byte = [0_u8; 1];
    let read = timeout(Duration::from_secs(2), refused.read(&mut byte)).await;
    assert_eq!(read.unwrap().unwrap(), 0);
    // the sockets that got a slot are still served
    let (mut sender, connection) = handshake(TokioIo::new(held.swap_remove(0))).await.unwrap();
    connections.spawn(connection.with_upgrades());
    let request = Request::builder()
        .method(Method::CONNECT)
        .uri(ORIGIN)
        .header(HOST_HEADER, ORIGIN)
        .body(Full::new(Bytes::new()))
        .unwrap();
    assert_eq!(
        sender.send_request(request).await.unwrap().status(),
        StatusCode::OK
    );
}

async fn idle_connect(fixture: &AnthropicFixture) {
    let mut idle = TcpStream::connect(fixture.address).await.unwrap();
    let mut byte = [0_u8; 1];
    let read = timeout(Duration::from_secs(10), idle.read(&mut byte)).await;
    assert_eq!(read.unwrap().unwrap(), 0);
}

#[rstest]
#[case::other_host(Probe::Authority("example.com:443"))]
#[case::other_port(Probe::Authority("api.anthropic.com:80"))]
#[case::other_path(Probe::Route(Method::POST, "/v1/models"))]
#[case::other_method(Probe::Route(Method::GET, MESSAGES_PATH))]
#[case::body_at_limit(Probe::Body(0, StatusCode::NOT_IMPLEMENTED))]
#[case::body_over_limit(Probe::Body(1, StatusCode::PAYLOAD_TOO_LARGE))]
#[case::headers_over_limit(Probe::Headers)]
#[case::record_limit(Probe::Records)]
#[case::connection_limit(Probe::Connections)]
#[case::idle_connect(Probe::Idle)]
#[tokio::test]
async fn fixture_limits(#[case] probe: Probe) {
    let fixture = AnthropicFixture::start().await.unwrap();
    let mut connections = JoinSet::new();
    match probe {
        Probe::Authority(authority) => {
            let response = connect(&fixture, authority, &mut connections).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
        Probe::Route(method, path) => {
            let request = origin_request(method, path);
            let refused = StatusCode::NOT_FOUND;
            refused_request(&fixture, 0, request, refused, &mut connections).await;
        }
        Probe::Body(extra, expected) => {
            body_limit(&fixture, extra, expected, &mut connections).await;
        }
        Probe::Headers => {
            let padding = "p".repeat(HEADER_LIMIT);
            let request = origin_request(Method::POST, MESSAGES_PATH).header("x-padding", padding);
            let refused = StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE;
            refused_request(&fixture, 0, request, refused, &mut connections).await;
        }
        Probe::Records => {
            let request = origin_request(Method::POST, COUNT_PATH);
            let refused = StatusCode::SERVICE_UNAVAILABLE;
            refused_request(&fixture, RECORD_LIMIT, request, refused, &mut connections).await;
        }
        Probe::Connections => connection_limit(&fixture, &mut connections).await,
        Probe::Idle => idle_connect(&fixture).await,
    }
    connections.shutdown().await;
    fixture.stop().await.unwrap();
}

fn running(config: &Path) -> usize {
    let wanted = config.to_str().unwrap().as_bytes();
    fs::read_dir("/proc")
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            fs::read(entry.path().join("cmdline")).is_ok_and(|cmdline| {
                cmdline
                    .split(|byte| *byte == 0)
                    .any(|argument| argument == wanted)
            })
        })
        .count()
}

fn assert_stops_on_drop(pair: ProxyPair) {
    let processes =
        [pair.litellm.child.id(), pair.betterlite.child.id()].map(|id| format!("/proc/{id}"));
    assert!(processes.iter().all(|process| Path::new(process).exists()));
    let folders = [
        pair.litellm_dir.path().to_owned(),
        pair.betterlite_dir.path().to_owned(),
    ];
    drop(pair);
    assert!(processes.iter().all(|process| !Path::new(process).exists()));
    assert!(folders.iter().all(|folder| !folder.exists()));
}

#[rstest]
#[case::started(true)]
#[case::betterlite_refused(false)]
fn pair_cleanup(#[case] betterlite_starts: bool) {
    let binary = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/betterlite");
    // edited test shards run this package without building the gateway binary; transport-tests builds it
    if !binary.exists() {
        return;
    }
    let configs = tempdir().unwrap();
    let litellm_config = configs.path().join("litellm.yaml");
    let betterlite_config = configs.path().join("betterlite.yaml");
    fs::write(&litellm_config, "model_list: []\n").unwrap();
    if betterlite_starts {
        fs::write(&betterlite_config, "model_list: []\n").unwrap();
    }
    let environment = BTreeMap::new();
    let started = ProxyPair::start(
        &PeerInput {
            config_path: &litellm_config,
            env: &environment,
        },
        &PeerInput {
            config_path: &betterlite_config,
            env: &environment,
        },
    );
    match started {
        Ok(pair) => {
            assert!(betterlite_starts);
            assert_stops_on_drop(pair);
        }
        Err(error) => {
            assert!(!betterlite_starts);
            assert!(matches!(error, InsightsHttpError::Startup(_)));
        }
    }
    assert_eq!(running(&litellm_config), 0);
    assert_eq!(running(&betterlite_config), 0);
}
