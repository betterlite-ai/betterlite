#![cfg(test)]

use std::collections::BTreeSet;
use std::fs::{self, read_to_string};
use std::iter::repeat_with;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Extension;
use axum::Router;
use axum::body::Body;
use axum::http::Request;
use axum::middleware::from_fn_with_state;
use axum::routing::get;
use betterlite_config::sections::admission_control::Settings as AdmissionSettings;
use http_body::Body as _;
use hyper_util::server::graceful::GracefulShutdown;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rcgen::{CertificateParams, KeyPair};
use rstest::rstest;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use tempfile::{TempDir, tempdir};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, Semaphore};
use tokio::task::{JoinSet, yield_now};
use tokio::time::{advance, sleep, timeout};
use tokio_rustls::TlsConnector;
use tower::Layer as _;
use tower::ServiceExt as _;

use super::gate::admit;
use super::{ListenerOptions, Listening, RequestLimit, RequestScheme, TlsFiles};
use crate::admission_control::in_flight::InFlightRequests;
use crate::admission_control::{AdmissionControl, AdmissionStack};
use crate::health_readiness::shutdown_state::{InFlightCounter, ShutdownState};
use crate::server::connections::{serve_connection, serve_until_stopped};
use crate::server::tests::log_file;

const WAIT: Duration = Duration::from_secs(10);
const PLAIN: &[u8] = b"GET / HTTP/1.1\r\nhost: localhost\r\n\r\n";
const SLOW: &[u8] = b"GET /slow HTTP/1.1\r\nhost: localhost\r\n\r\n";
const UPGRADE: &[u8] = b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: upgrade\r\nupgrade: websocket\r\nsec-websocket-key: dGhlIHNhbXBsZSBub25jZQ==\r\nsec-websocket-version: 13\r\n\r\n";
const UNAVAILABLE: &str = "HTTP/1.1 503 Service Unavailable\r\n";
const ENCRYPTED: &str =
    "-----BEGIN ENCRYPTED PRIVATE KEY-----\nAAAA\n-----END ENCRYPTED PRIVATE KEY-----\n";

// one run of the production accept loop over a small router, stopped through its flag
struct Served {
    address: SocketAddr,
    stopping: Arc<AtomicBool>,
    shutdown: Arc<ShutdownState>,
    serving: JoinSet<()>,
    slots: Arc<Semaphore>,
}

async fn serve(
    options: &ListenerOptions,
    application: Router,
    in_flight: Arc<InFlightRequests>,
) -> Served {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let listening = Listening::prepare(options, Arc::clone(&in_flight))
        .await
        .unwrap();
    let slots = Arc::clone(&listening.gate.slots);
    let counter: Arc<dyn InFlightCounter> = in_flight;
    let shutdown = Arc::new(ShutdownState::new(counter, Duration::from_secs(1)));
    let stopping = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stopping);
    let state = Arc::clone(&shutdown);
    let mut serving = JoinSet::new();
    serving.spawn(async move {
        serve_until_stopped(listener, application, listening, &flag, &state).await;
    });
    Served {
        address,
        stopping,
        shutdown,
        serving,
        slots,
    }
}

fn in_flight() -> Arc<InFlightRequests> {
    Arc::new(InFlightRequests::new(Arc::default()))
}

const fn keep_alive(seconds: i64) -> ListenerOptions {
    ListenerOptions {
        keep_alive_seconds: seconds,
        limit_concurrency: None,
        max_requests: None,
        tls: None,
    }
}

const fn limited(limit: usize) -> ListenerOptions {
    ListenerOptions {
        keep_alive_seconds: 5,
        limit_concurrency: NonZeroUsize::new(limit),
        max_requests: None,
        tls: None,
    }
}

const fn recycled(limit: i64, jitter: u64) -> ListenerOptions {
    ListenerOptions {
        keep_alive_seconds: 5,
        limit_concurrency: None,
        max_requests: Some(RequestLimit { limit, jitter }),
        tls: None,
    }
}

const fn secured(files: TlsFiles) -> ListenerOptions {
    ListenerOptions {
        keep_alive_seconds: 5,
        limit_concurrency: None,
        max_requests: None,
        tls: Some(files),
    }
}

#[derive(Default)]
struct Slow {
    entered: Notify,
    release: Notify,
}

async fn slow(request: Arc<Slow>) -> &'static str {
    request.entered.notify_one();
    request.release.notified().await;
    "slow"
}

// the handler answers with the scheme the listener put on the request
fn scheme_router() -> Router {
    Router::new().route(
        "/",
        get(|Extension(scheme): Extension<RequestScheme>| async move {
            match scheme {
                RequestScheme::Http => "http",
                RequestScheme::Https => "https",
            }
        }),
    )
}

// GET / answers at once, GET /slow says when it started and waits for the test to release it
fn application(entered: &Arc<Slow>) -> Router {
    let reached = Arc::clone(entered);
    Router::new()
        .route("/", get(|| async { "ok" }))
        .route("/slow", get(move || slow(Arc::clone(&reached))))
}

// one response off a kept-alive connection: the head, then content-length bytes of body
async fn read_response<Reader>(reader: &mut Reader) -> String
where
    Reader: AsyncRead + Unpin + Send,
{
    timeout(WAIT, async {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(reader.read_u8().await.unwrap());
        }
        let text = String::from_utf8(head).unwrap();
        let length: usize = text
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .map_or(0, |value| value.parse().unwrap());
        let mut body = vec![0_u8; length];
        reader.read_exact(&mut body).await.unwrap();
        format!("{text}{}", String::from_utf8(body).unwrap())
    })
    .await
    .unwrap()
}

async fn exchange(client: &mut TcpStream, request: &[u8]) -> String {
    client.write_all(request).await.unwrap();
    read_response(client).await
}

// a read that ends or fails means the server closed the connection; one still waiting means it is open
async fn closed_within(client: &mut TcpStream, wait: Duration) -> bool {
    let mut byte = [0_u8; 1];
    matches!(
        timeout(wait, client.read(&mut byte)).await,
        Ok(Ok(0) | Err(_))
    )
}

async fn read_to_close(client: &mut TcpStream) -> String {
    let mut raw = String::new();
    timeout(WAIT, client.read_to_string(&mut raw))
        .await
        .unwrap()
        .unwrap();
    raw
}

fn identity(folder: &TempDir) -> (TlsFiles, CertificateDer<'static>) {
    let key = KeyPair::generate().unwrap();
    let certificate = CertificateParams::new(vec!["localhost".to_owned()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    let files = TlsFiles {
        certfile: folder.path().join("cert.pem"),
        keyfile: folder.path().join("key.pem"),
    };
    fs::write(&files.certfile, certificate.pem()).unwrap();
    fs::write(&files.keyfile, key.serialize_pem()).unwrap();
    (files, certificate.der().clone())
}

#[tokio::test]
async fn two_requests_share_one_connection_with_no_connection_header() {
    let served = serve(
        &ListenerOptions::default(),
        application(&Arc::default()),
        in_flight(),
    )
    .await;
    let mut client = TcpStream::connect(served.address).await.unwrap();
    let first = exchange(&mut client, PLAIN).await;
    let second = exchange(&mut client, PLAIN).await;
    assert!(first.starts_with("HTTP/1.1 200 OK\r\n"), "{first}");
    assert!(!first.contains("\r\nconnection:"), "{first}");
    assert!(second.starts_with("HTTP/1.1 200 OK\r\n"), "{second}");
    assert!(!second.contains("\r\nconnection:"), "{second}");
    assert!(second.ends_with("\r\n\r\nok"), "{second}");
}

// real time: a paused clock would advance while the test waits on the socket and fire the idle timer early
#[tokio::test]
async fn an_idle_connection_closes_after_the_keep_alive_timeout() {
    let served = serve(&keep_alive(1), application(&Arc::default()), in_flight()).await;
    let mut client = TcpStream::connect(served.address).await.unwrap();
    exchange(&mut client, PLAIN).await;
    assert!(!closed_within(&mut client, Duration::from_millis(500)).await);
    assert!(closed_within(&mut client, Duration::from_secs(3)).await);
}

#[rstest]
#[case::zero(0)]
#[case::negative(-1)]
#[tokio::test]
async fn a_keep_alive_of_zero_or_less_closes_after_each_response(#[case] seconds: i64) {
    let served = serve(
        &keep_alive(seconds),
        application(&Arc::default()),
        in_flight(),
    )
    .await;
    let mut client = TcpStream::connect(served.address).await.unwrap();
    let answer = exchange(&mut client, PLAIN).await;
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    assert!(answer.contains("\r\nconnection: close\r\n"), "{answer}");
    assert!(closed_within(&mut client, WAIT).await);
}

// hyper adds the keep-alive to the clock on a connection's first read, so the largest value must not overflow it
#[tokio::test]
async fn the_largest_keep_alive_serves_and_keeps_the_connection() {
    let served = serve(
        &keep_alive(i64::MAX),
        application(&Arc::default()),
        in_flight(),
    )
    .await;
    let mut client = TcpStream::connect(served.address).await.unwrap();
    let answer = exchange(&mut client, PLAIN).await;
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    assert!(!closed_within(&mut client, Duration::from_millis(300)).await);
}

#[tokio::test]
async fn a_client_asking_to_close_is_answered_and_closed() {
    let served = serve(
        &ListenerOptions::default(),
        application(&Arc::default()),
        in_flight(),
    )
    .await;
    let mut client = TcpStream::connect(served.address).await.unwrap();
    let request = b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n";
    let answer = exchange(&mut client, request).await;
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    assert!(answer.contains("\r\nconnection: close\r\n"), "{answer}");
    assert!(closed_within(&mut client, WAIT).await);
}

#[tokio::test]
async fn stopping_closes_idle_connections_and_lets_in_flight_ones_finish() {
    let request = Arc::new(Slow::default());
    let mut served = serve(&keep_alive(5), application(&request), in_flight()).await;
    let mut idle = TcpStream::connect(served.address).await.unwrap();
    exchange(&mut idle, PLAIN).await;
    let mut busy = TcpStream::connect(served.address).await.unwrap();
    busy.write_all(SLOW).await.unwrap();
    timeout(WAIT, request.entered.notified()).await.unwrap();
    served.stopping.store(true, Ordering::Release);
    assert!(closed_within(&mut idle, Duration::from_secs(1)).await);
    request.release.notify_one();
    let answer = read_response(&mut busy).await;
    assert!(closed_within(&mut busy, Duration::from_secs(1)).await);
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
    assert!(answer.contains("\r\nconnection: close\r\n"), "{answer}");
    assert!(answer.ends_with("\r\n\r\nslow"), "{answer}");
    timeout(WAIT, served.serving.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_limit_of_one_answers_every_request_with_uvicorns_503() {
    let (_folder, path, _guard) = log_file();
    let served = serve(&limited(1), application(&Arc::default()), in_flight()).await;
    let mut first = TcpStream::connect(served.address).await.unwrap();
    first.write_all(PLAIN).await.unwrap();
    let raw = read_to_close(&mut first).await;
    let mut second = TcpStream::connect(served.address).await.unwrap();
    second.write_all(PLAIN).await.unwrap();
    let again = read_to_close(&mut second).await;
    assert!(raw.starts_with(UNAVAILABLE), "{raw}");
    assert!(
        raw.contains("\r\ncontent-type: text/plain; charset=utf-8\r\n"),
        "{raw}"
    );
    assert!(raw.contains("\r\ncontent-length: 19\r\n"), "{raw}");
    assert!(raw.contains("\r\nconnection: close\r\n"), "{raw}");
    assert!(raw.ends_with("\r\n\r\nService Unavailable"), "{raw}");
    assert!(again.starts_with(UNAVAILABLE), "{again}");
    let written = read_to_string(path).unwrap();
    assert!(written.contains("Exceeded concurrency limit."), "{written}");
}

#[tokio::test]
async fn a_limit_of_two_answers_a_second_connection_503_while_one_is_slow() {
    let request = Arc::new(Slow::default());
    let served = serve(&limited(2), application(&request), in_flight()).await;
    let mut busy = TcpStream::connect(served.address).await.unwrap();
    busy.write_all(SLOW).await.unwrap();
    timeout(WAIT, request.entered.notified()).await.unwrap();
    let mut second = TcpStream::connect(served.address).await.unwrap();
    second.write_all(PLAIN).await.unwrap();
    let refused = read_to_close(&mut second).await;
    assert!(refused.starts_with(UNAVAILABLE), "{refused}");
    request.release.notify_one();
    let answer = read_response(&mut busy).await;
    assert!(answer.ends_with("\r\n\r\nslow"), "{answer}");
}

// the open connection is the only one, so the 503 comes from B022's in-flight count alone
#[tokio::test]
async fn in_flight_requests_at_the_limit_answer_503() {
    let requests = in_flight();
    let registry = Arc::default();
    let settings = AdmissionSettings { limits: None };
    let stack = AdmissionStack {
        admission: Arc::new(AdmissionControl::from_settings(&settings, registry)),
        in_flight: Arc::clone(&requests),
    };
    let tracked = stack.wrap(application(&Arc::default()));
    let held = tracked
        .clone()
        .oneshot(Request::get("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let also_held = tracked
        .clone()
        .oneshot(Request::get("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let served = serve(&limited(2), tracked, Arc::clone(&requests)).await;
    let mut refused = TcpStream::connect(served.address).await.unwrap();
    refused.write_all(PLAIN).await.unwrap();
    let raw = read_to_close(&mut refused).await;
    assert!(raw.starts_with(UNAVAILABLE), "{raw}");
    drop((held, also_held));
    let mut admitted = TcpStream::connect(served.address).await.unwrap();
    let answer = exchange(&mut admitted, PLAIN).await;
    assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
}

#[tokio::test]
async fn a_websocket_upgrade_is_not_limited() {
    let served = serve(&limited(1), application(&Arc::default()), in_flight()).await;
    let mut client = TcpStream::connect(served.address).await.unwrap();
    client.write_all(UPGRADE).await.unwrap();
    let raw = read_response(&mut client).await;
    assert!(raw.starts_with("HTTP/1.1 200 OK\r\n"), "{raw}");
}

#[tokio::test]
async fn max_requests_of_two_stops_the_loop_after_two_responses() {
    let (_folder, path, _guard) = log_file();
    let mut served = serve(&recycled(2, 0), application(&Arc::default()), in_flight()).await;
    let mut client = TcpStream::connect(served.address).await.unwrap();
    let mut upgrading = TcpStream::connect(served.address).await.unwrap();
    let upgrade = exchange(&mut upgrading, UPGRADE).await;
    assert!(upgrade.ends_with("\r\n\r\nok"));
    exchange(&mut client, PLAIN).await;
    sleep(Duration::from_millis(300)).await;
    assert!(served.serving.try_join_next().is_none());
    assert!(!served.shutdown.is_shutting_down());
    exchange(&mut client, PLAIN).await;
    timeout(WAIT, served.serving.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(served.shutdown.is_shutting_down());
    let written = read_to_string(path).unwrap();
    let line = "Maximum request limit of 2 exceeded. Terminating process.";
    assert!(written.contains(line), "{written}");
}

#[rstest]
#[case::zero(0)]
#[case::negative(-3)]
#[tokio::test]
async fn a_request_limit_of_zero_or_less_stops_at_the_first_tick(#[case] limit: i64) {
    let mut served = serve(
        &recycled(limit, 0),
        application(&Arc::default()),
        in_flight(),
    )
    .await;
    timeout(WAIT, served.serving.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(served.shutdown.is_shutting_down());
}

#[test]
fn the_drawn_limit_stays_within_limit_and_limit_plus_jitter() {
    let settings = RequestLimit {
        limit: 10,
        jitter: 3,
    };
    let mut random = StdRng::seed_from_u64(42);
    let drawn: BTreeSet<i128> = repeat_with(|| settings.draw(&mut random))
        .take(200)
        .collect();
    assert_eq!(drawn, BTreeSet::from([10, 11, 12, 13]));
}

#[tokio::test]
async fn https_serves_the_pem_files_and_tags_each_request_https() {
    let folder = tempdir().unwrap();
    let (files, certificate) = identity(&folder);
    let served = serve(&secured(files), scheme_router(), in_flight()).await;
    let _stalled = TcpStream::connect(served.address).await.unwrap();
    let mut invalid = TcpStream::connect(served.address).await.unwrap();
    invalid.write_all(PLAIN).await.unwrap();
    let mut data = Vec::new();
    let _closed = timeout(WAIT, invalid.read_to_end(&mut data)).await.unwrap();
    assert!(!data.starts_with(b"HTTP"));
    let mut roots = RootCertStore::empty();
    roots.add(certificate).unwrap();
    let mut config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let tcp = TcpStream::connect(served.address).await.unwrap();
    let name = ServerName::try_from("localhost").unwrap();
    let mut client = TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .unwrap();
    assert!(client.get_ref().1.alpn_protocol().is_none());
    for _ in 0..2_u8 {
        client.write_all(PLAIN).await.unwrap();
        let answer = read_response(&mut client).await;
        assert!(answer.starts_with("HTTP/1.1 200 OK\r\n"), "{answer}");
        assert!(!answer.contains("\r\nconnection:"), "{answer}");
        assert!(answer.ends_with("\r\n\r\nhttps"), "{answer}");
    }
}

#[tokio::test]
async fn a_plain_connection_tags_each_request_http() {
    let served = serve(&keep_alive(5), scheme_router(), in_flight()).await;
    let mut client = TcpStream::connect(served.address).await.unwrap();
    let answer = exchange(&mut client, PLAIN).await;
    assert!(answer.ends_with("\r\n\r\nhttp"), "{answer}");
}

enum Broken {
    MissingKey,
    EmptyKey,
    EncryptedKey,
    MissingCertificate,
    EmptyCertificate,
    MismatchedKey,
}

#[rstest]
#[case::a_missing_key_file(Broken::MissingKey)]
#[case::an_empty_key_file(Broken::EmptyKey)]
#[case::a_mismatched_key(Broken::MismatchedKey)]
#[case::an_encrypted_key(Broken::EncryptedKey)]
#[case::a_missing_certificate_file(Broken::MissingCertificate)]
#[case::a_certificate_file_with_no_certificate(Broken::EmptyCertificate)]
#[tokio::test]
async fn an_unusable_tls_file_fails_naming_its_path(#[case] broken: Broken) {
    let folder = tempdir().unwrap();
    let (files, _certificate) = identity(&folder);
    let named = match broken {
        Broken::MissingKey => {
            fs::remove_file(&files.keyfile).unwrap();
            files.keyfile.clone()
        }
        Broken::EmptyKey => {
            fs::write(&files.keyfile, "").unwrap();
            files.keyfile.clone()
        }
        Broken::EncryptedKey => {
            fs::write(&files.keyfile, ENCRYPTED).unwrap();
            files.keyfile.clone()
        }
        Broken::MismatchedKey => {
            fs::write(&files.keyfile, KeyPair::generate().unwrap().serialize_pem()).unwrap();
            files.keyfile.clone()
        }
        Broken::MissingCertificate => {
            fs::remove_file(&files.certfile).unwrap();
            files.certfile.clone()
        }
        Broken::EmptyCertificate => {
            fs::write(&files.certfile, "").unwrap();
            files.certfile.clone()
        }
    };
    let Err(error) = Listening::prepare(&secured(files), in_flight()).await else {
        panic!("an unusable TLS file still made a listener");
    };
    let message = error.to_string();
    assert!(message.contains(&named.display().to_string()), "{message}");
}

#[test]
fn defaults_match_uvicorn() {
    assert_eq!(ListenerOptions::default(), keep_alive(5));
}

#[tokio::test]
async fn http_10_without_keep_alive_closes_after_one_response() {
    let served = serve(&keep_alive(5), scheme_router(), in_flight()).await;
    let mut client = TcpStream::connect(served.address).await.unwrap();
    client.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
    let raw = read_to_close(&mut client).await;
    assert!(raw.starts_with("HTTP/1.0 200 OK"), "{raw}");
    assert!(raw.ends_with("\r\n\r\nhttp"), "{raw}");
}

#[tokio::test]
async fn idle_connections_still_count_on_a_reused_socket() {
    let served = serve(&limited(2), scheme_router(), in_flight()).await;
    let mut first = TcpStream::connect(served.address).await.unwrap();
    let accepted = exchange(&mut first, PLAIN).await;
    assert!(accepted.ends_with("\r\n\r\nhttp"));
    let mut idle = TcpStream::connect(served.address).await.unwrap();
    let bypass = exchange(&mut idle, UPGRADE).await;
    assert!(bypass.ends_with("\r\n\r\nhttp"));
    let rejected = exchange(&mut first, PLAIN).await;
    assert!(rejected.starts_with(UNAVAILABLE), "{rejected}");
}

#[tokio::test]
async fn rejected_requests_count_toward_recycling() {
    let mut options = limited(1);
    options.max_requests = Some(RequestLimit {
        limit: 1,
        jitter: 0,
    });
    let mut served = serve(&options, scheme_router(), in_flight()).await;
    let mut client = TcpStream::connect(served.address).await.unwrap();
    let answer = exchange(&mut client, PLAIN).await;
    assert!(answer.starts_with(UNAVAILABLE));
    assert!(answer.ends_with("\r\n\r\nService Unavailable"));
    timeout(WAIT, served.serving.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(served.stopping.load(Ordering::Acquire));
    assert!(served.shutdown.is_shutting_down());
}

#[rstest]
#[case::post("POST", "upgrade", "websocket", "dGhlIHNhbXBsZSBub25jZQ==", "13")]
#[case::bad_connection(
    "GET",
    "upgrade\r\nconnection: keep-alive",
    "websocket",
    "dGhlIHNhbXBsZSBub25jZQ==",
    "13"
)]
#[case::bad_upgrade("GET", "upgrade", "other", "dGhlIHNhbXBsZSBub25jZQ==", "13")]
#[case::short_key("GET", "upgrade", "websocket", "YWJj", "13")]
#[case::wrong_version("GET", "upgrade", "websocket", "dGhlIHNhbXBsZSBub25jZQ==", "12")]
#[case::duplicate_version(
    "GET",
    "upgrade",
    "websocket",
    "dGhlIHNhbXBsZSBub25jZQ==",
    "13\r\nsec-websocket-version: 13"
)]
#[tokio::test]
async fn invalid_upgrades_still_count(
    #[case] method: &str,
    #[case] connection: &str,
    #[case] protocol: &str,
    #[case] key: &str,
    #[case] version: &str,
) {
    let served = serve(&limited(1), scheme_router(), in_flight()).await;
    let mut client = TcpStream::connect(served.address).await.unwrap();
    let request = format!(
        "{method} / HTTP/1.1\r\nhost: localhost\r\nconnection: {connection}\r\nupgrade: {protocol}\r\nsec-websocket-key: {key}\r\nsec-websocket-version: {version}\r\n\r\n"
    );
    let reply = exchange(&mut client, request.as_bytes()).await;
    assert!(reply.starts_with(UNAVAILABLE), "{reply}");
}

#[rstest]
#[case::off(0)]
#[case::on(1)]
#[tokio::test]
async fn first_header_read_has_a_timeout(#[case] seconds: i64) {
    let served = serve(&keep_alive(seconds), scheme_router(), in_flight()).await;
    let mut client = TcpStream::connect(served.address).await.unwrap();
    assert!(!closed_within(&mut client, Duration::from_millis(500)).await);
    assert!(closed_within(&mut client, Duration::from_secs(3)).await);
}

#[tokio::test]
async fn recycling_waits_for_the_body_to_drop_and_preserves_framing() {
    let listening = Listening::prepare(&recycled(2, 0), in_flight())
        .await
        .unwrap();
    let layer = from_fn_with_state(Arc::clone(&listening.gate), admit);
    let router = Router::new()
        .route("/", get(|| async { "stream" }))
        .route("/empty", get(|| async {}));
    let gated = layer.layer(router);
    let held = gated
        .clone()
        .oneshot(Request::get("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(held.body().size_hint().exact(), Some(6));
    assert!(!held.body().is_end_stream());
    let empty = gated
        .oneshot(Request::get("/empty").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert!(empty.body().is_end_stream());
    drop(empty);
    assert_eq!(listening.limit_reached(), None);
    drop(held);
    assert_eq!(listening.limit_reached(), Some(2));
}

#[tokio::test]
async fn the_connection_cap_releases_slots_after_close() {
    let served = serve(&keep_alive(5), scheme_router(), in_flight()).await;
    assert_eq!(served.slots.available_permits(), 1024);
    let reserved = served.slots.try_acquire_many(1023).unwrap();
    let mut last = TcpStream::connect(served.address).await.unwrap();
    let response = exchange(&mut last, PLAIN).await;
    assert!(response.ends_with("\r\n\r\nhttp"));
    let mut excess = TcpStream::connect(served.address).await.unwrap();
    assert!(closed_within(&mut excess, Duration::from_secs(1)).await);
    drop(last);
    let free = timeout(WAIT, served.slots.acquire())
        .await
        .unwrap()
        .unwrap();
    drop((free, reserved));
    assert_eq!(served.slots.available_permits(), 1024);
}

#[tokio::test(start_paused = true)]
async fn incomplete_tls_handshakes_expire_after_sixty_seconds() {
    let folder = tempdir().unwrap();
    let (files, _certificate) = identity(&folder);
    let listening = Listening::prepare(&secured(files), in_flight())
        .await
        .unwrap();
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let _client = TcpStream::connect(socket.local_addr().unwrap())
        .await
        .unwrap();
    let (stream, remote) = socket.accept().await.unwrap();
    let shutdown = GracefulShutdown::new();
    let mut tasks = JoinSet::new();
    tasks.spawn(serve_connection(
        listening,
        scheme_router(),
        stream,
        remote,
        shutdown.watcher(),
    ));
    yield_now().await;
    advance(Duration::from_secs(59)).await;
    assert!(tasks.try_join_next().is_none());
    timeout(Duration::from_millis(1500), tasks.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
