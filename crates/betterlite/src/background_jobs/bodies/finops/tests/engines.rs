use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_logging::finops::focus::destinations::factory::DestinationProvider as _;
use betterlite_logging::finops::focus::destinations::factory::error::FactoryError;
use betterlite_logging::finops::focus::destinations::factory::resolve::DestinationOverrides;
use betterlite_logging::finops::focus::engine::{ExportError, ExportSettings};
use betterlite_logging::focus_records::destinations::FocusTimeWindow;
use betterlite_logging::focus_records::transformer::UsageRow;
use betterlite_logging::mavvrik_delivery::validation::ValidationError;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_spend::finops::focus::export::FocusEngineFactory as _;
use betterlite_server_spend::finops::mavvrik::export::{
    MavvrikEngineFactory as _, MavvrikExporter as _, MavvrikFocusLogger, MavvrikLoggerDeps,
};
use betterlite_server_spend::finops::mavvrik::schedule::initialize_mavvrik_export_job;
use chrono::{NaiveDate, TimeZone as _, Utc};
use rcgen::{CertificateParams, KeyPair};
use rust_decimal::Decimal;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_postgres::types::ToSql;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_util::task::TaskTracker;

use super::super::engines::{
    EngineParts, FocusEngines, MavvrikEngineError, MavvrikEngines, into_mavvrik,
};
use super::support::{Case, FixedClock, environment_from};

const USAGE_INSERT: &str = r#"INSERT INTO "LiteLLM_DailyUserSpend"
    (id, user_id, date, api_key, model, spend, created_at, updated_at)
    VALUES ($1, 'user-1', $2, $3, 'gpt-4o', 1.5, $4, $5)"#;

struct ScriptedResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl ScriptedResponse {
    fn new(status: u16, body: &[u8]) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: body.to_vec(),
        }
    }

    fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

struct CapturedRequest {
    method: String,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

fn body_text(request: &CapturedRequest) -> &str {
    from_utf8(&request.body).unwrap()
}

async fn read_head<S>(stream: &mut S) -> Vec<u8>
where
    S: AsyncRead + Unpin,
{
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    head
}

fn parse_head(head: &[u8]) -> (String, String, BTreeMap<String, String>) {
    let text = from_utf8(head).unwrap();
    let mut lines = text.split("\r\n");
    let request_line = lines.next().unwrap();
    let mut parts = request_line.split(' ');
    let method = String::from(parts.next().unwrap());
    let target = String::from(parts.next().unwrap());
    let headers = lines
        .filter(|line| !line.is_empty())
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    (method, target, headers)
}

async fn write_response<S>(stream: &mut S, response: &ScriptedResponse)
where
    S: AsyncWrite + Unpin,
{
    let status = response.status;
    let mut head = format!("HTTP/1.1 {status} OK\r\n");
    for (name, value) in &response.headers {
        write!(head, "{name}: {value}\r\n").unwrap();
    }
    let body_length = response.body.len();
    write!(head, "content-length: {body_length}\r\n").unwrap();
    head.push_str("connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(&response.body).await.unwrap();
    stream.flush().await.unwrap();
    stream.shutdown().await.unwrap();
}

async fn serve_connection<S>(mut stream: S, response: &ScriptedResponse) -> CapturedRequest
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let head = read_head(&mut stream).await;
    let (method, target, headers) = parse_head(&head);
    let length = headers
        .get("content-length")
        .map_or(0_usize, |value| value.parse::<usize>().unwrap());
    let mut body = vec![0_u8; length];
    stream.read_exact(&mut body).await.unwrap();
    write_response(&mut stream, response).await;
    CapturedRequest {
        method,
        target,
        headers,
        body,
    }
}

trait FixtureStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<S> FixtureStream for S where S: AsyncRead + AsyncWrite + Unpin + Send {}

async fn serve_requests(
    listener: TcpListener,
    acceptor: Option<TlsAcceptor>,
    responses: Vec<ScriptedResponse>,
) -> Vec<CapturedRequest> {
    let mut captured = Vec::with_capacity(responses.len());
    for response in responses {
        let Ok(Ok((socket, _))) = timeout(Duration::from_secs(10), listener.accept()).await else {
            break;
        };
        let stream: Box<dyn FixtureStream> = match acceptor.as_ref() {
            Some(tls) => Box::new(tls.accept(socket).await.unwrap()),
            None => Box::new(socket),
        };
        captured.push(serve_connection(stream, &response).await);
    }
    captured
}

async fn capture_requests(server: &mut JoinSet<Vec<CapturedRequest>>) -> Vec<CapturedRequest> {
    timeout(Duration::from_secs(60), server.join_next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

fn tls_acceptor() -> TlsAcceptor {
    let key = KeyPair::generate().unwrap();
    let params = CertificateParams::new(vec![String::from("localhost")]).unwrap();
    let certificate = params.self_signed(&key).unwrap();
    let server = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
        .unwrap();
    TlsAcceptor::from(Arc::new(server))
}

fn policy() -> Arc<ProxyPolicy> {
    Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap())
}

pub(super) fn plain_client() -> ProxiedClient {
    let route_policy = policy();
    ProxiedClient::outbound(&route_policy).unwrap()
}

fn resolving_client(hosts: &[(&str, SocketAddr)]) -> ProxiedClient {
    let mut builder = base_builder()
        .http1_only()
        .tls_danger_accept_invalid_certs(true);
    for &(host, address) in hosts {
        builder = builder.resolve(host, address);
    }
    let route_policy = policy();
    ProxiedClient::build(builder, &route_policy, TransportLimits::DEFAULT).unwrap()
}

pub(super) fn aws_chain(
    variables: &BTreeMap<String, String>,
    client: &ProxiedClient,
) -> AwsCredentialChain {
    AwsCredentialChain::from_environment(
        variables.clone(),
        client,
        Arc::new(SecretLookup::environment_only()),
    )
    .ok()
    .unwrap()
}

fn s3_environment(address: SocketAddr) -> BTreeMap<String, String> {
    let endpoint = format!("http://{address}");
    environment_from(&[
        ("FOCUS_S3_ENDPOINT_URL", endpoint.as_str()),
        ("FOCUS_S3_BUCKET_NAME", "focus-bucket"),
        ("FOCUS_S3_ACCESS_KEY", "test-access-key"),
        ("FOCUS_S3_SECRET_KEY", "test-secret-key"),
        ("FOCUS_S3_REGION_NAME", "us-east-1"),
    ])
}

fn mavvrik_environment() -> BTreeMap<String, String> {
    environment_from(&[
        ("MAVVRIK_API_KEY", "test-api-key"),
        ("MAVVRIK_API_ENDPOINT", "https://api.mavvrik.dev"),
        ("MAVVRIK_CONNECTION_ID", "conn-1"),
    ])
}

fn all_providers_environment() -> BTreeMap<String, String> {
    environment_from(&[
        ("FOCUS_S3_BUCKET_NAME", "focus-bucket"),
        ("FOCUS_GCS_BUCKET_NAME", "focus-gcs-bucket"),
        ("VANTAGE_API_KEY", "vantage-key"),
        ("VANTAGE_INTEGRATION_TOKEN", "vantage-token"),
        ("MAVVRIK_API_KEY", "test-api-key"),
        ("MAVVRIK_API_ENDPOINT", "https://api.mavvrik.dev"),
        ("MAVVRIK_CONNECTION_ID", "conn-1"),
    ])
}

fn mavvrik_responses(marker_epoch: i64) -> Vec<ScriptedResponse> {
    let register = format!(r#"{{"metricsMarker":{marker_epoch}}}"#);
    let upload_url = String::from(
        r#"{"url":"https://storage.googleapis.com/bucket/object?X-Goog-Signature=abc"}"#,
    );
    vec![
        ScriptedResponse::new(200_u16, register.as_bytes()),
        ScriptedResponse::new(200_u16, upload_url.as_bytes()),
        ScriptedResponse::new(201_u16, b"").with_header(
            "location",
            "https://storage.googleapis.com/upload/session-1",
        ),
        ScriptedResponse::new(200_u16, b""),
        ScriptedResponse::new(200_u16, b""),
    ]
}

fn export_settings(provider: &str, export_format: &str, prefix: &str) -> ExportSettings {
    ExportSettings {
        provider: provider.to_owned(),
        export_format: export_format.to_owned(),
        prefix: prefix.to_owned(),
        destination_config: DestinationOverrides::default(),
    }
}

fn daily_window() -> FocusTimeWindow {
    FocusTimeWindow {
        start_time: Utc.with_ymd_and_hms(2026, 1, 14, 0, 0, 0).unwrap(),
        end_time: Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap(),
        frequency: String::from("daily"),
    }
}

fn sample_usage_row() -> UsageRow {
    UsageRow {
        date: String::from("2026-01-14"),
        api_key: String::from("key-1"),
        spend: Decimal::new(15, 1),
        api_requests: 1_i64,
        user_id: Some(String::from("user-1")),
        model: Some(String::from("gpt-4o")),
        model_group: None,
        custom_llm_provider: None,
        team_id: None,
        team_alias: None,
        organization_id: None,
        organization_alias: None,
        user_email: None,
        api_key_alias: None,
    }
}

async fn insert_usage_row(store: &PostgresStore) {
    let id = String::from("spend-1");
    let date = String::from("2026-01-14");
    let api_key = String::from("key-1");
    let at = NaiveDate::from_ymd_opt(2026, 1, 14)
        .unwrap()
        .and_hms_opt(18, 0, 0)
        .unwrap();
    let params: [&(dyn ToSql + Sync); 5] = [&id, &date, &api_key, &at, &at];
    store
        .pool
        .as_ref()
        .unwrap()
        .get()
        .await
        .unwrap()
        .execute(USAGE_INSERT, &params)
        .await
        .unwrap();
}

fn assert_s3_parquet_put(request: &CapturedRequest) {
    assert_eq!(request.method, "PUT");
    assert_eq!(
        request.target,
        "/focus-bucket/focus-exports/date%3D2026-01-14/usage_20260114T000000Z_20260115T120000Z.parquet"
    );
    assert_eq!(
        request.header("content-type"),
        Some("application/octet-stream")
    );
    assert!(request.header("x-amz-content-sha256").is_some());
    assert!(request.header("authorization").is_some());
    assert!(request.body.starts_with(b"PAR1"));
}

async fn run_mavvrik_job(environment: &BTreeMap<String, String>, engines: MavvrikEngines) {
    let logger = MavvrikFocusLogger::new(
        environment,
        engines,
        MavvrikLoggerDeps {
            clock: Arc::new(FixedClock::at_fixed_now()),
            pod_lock: None,
            tasks: TaskTracker::new(),
        },
    )
    .ok()
    .unwrap();
    initialize_mavvrik_export_job(&logger).await.ok().unwrap();
}

fn assert_mavvrik_register(request: &CapturedRequest) {
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, "/metrics/agent/ai/conn-1");
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(request.header("x-api-key"), Some("test-api-key"));
    assert_eq!(body_text(request), r#"{"name":"conn-1"}"#);
}

fn assert_mavvrik_upload_url(request: &CapturedRequest) {
    assert_eq!(
        (
            request.method.as_str(),
            request.target.as_str(),
            request.header("content-type"),
            request.header("x-api-key"),
        ),
        (
            "GET",
            "/metrics/agent/ai/conn-1/upload-url?name=2026-01-14&type=metrics&datetime=2026-01-14",
            Some("application/json"),
            Some("test-api-key"),
        )
    );
    assert!(request.body.is_empty());
}

fn assert_mavvrik_session(request: &CapturedRequest) {
    assert_eq!(request.method, "POST");
    assert_eq!(request.target, "/bucket/object?X-Goog-Signature=abc");
    assert_eq!(request.header("content-type"), Some("application/gzip"));
    assert_eq!(request.header("x-goog-resumable"), Some("start"));
    assert!(request.header("x-api-key").is_none());
    assert_eq!(
        body_text(request),
        r#"{"contentEncoding":"gzip","contentDisposition":"attachment"}"#
    );
}

fn assert_mavvrik_chunk(request: &CapturedRequest) {
    assert_eq!(request.method, "PUT");
    assert_eq!(request.target, "/upload/session-1");
    assert_eq!(request.header("content-type"), Some("application/gzip"));
    assert!(request.header("x-api-key").is_none());
    let length = request.body.len();
    assert!(length > 2_usize);
    let last = length.checked_sub(1).unwrap();
    let range = format!("bytes 0-{last}/{length}");
    assert_eq!(request.header("content-range"), Some(range.as_str()));
    assert!(request.body.starts_with(&[0x1f_u8, 0x8b_u8]));
}

fn assert_mavvrik_marker(request: &CapturedRequest, marker_epoch: i64) {
    assert_eq!(request.method, "PATCH");
    assert_eq!(request.target, "/metrics/agent/ai/conn-1");
    assert_eq!(request.header("content-type"), Some("application/json"));
    assert_eq!(request.header("x-api-key"), Some("test-api-key"));
    assert_eq!(
        body_text(request),
        format!(r#"{{"metricsMarker":{marker_epoch}}}"#)
    );
}

fn assert_mavvrik_protocol(requests: &[CapturedRequest], marker_epoch: i64) {
    assert_eq!(requests.len(), 5);
    assert_mavvrik_register(&requests[0]);
    assert_mavvrik_upload_url(&requests[1]);
    assert_mavvrik_session(&requests[2]);
    assert_mavvrik_chunk(&requests[3]);
    assert_mavvrik_marker(&requests[4], marker_epoch);
}

fn rejected_provider(engines: &FocusEngines, provider: &str) -> String {
    let destination = engines
        .parts
        .destination_factory()
        .unwrap()
        .create(provider, "focus-exports", &DestinationOverrides::default())
        .unwrap();
    into_mavvrik(destination).err().unwrap().to_string()
}

#[tokio::test]
async fn finops_focus_engine_exports_to_s3() {
    let case = Case::new().await;
    insert_usage_row(&case.store).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut server = JoinSet::new();
    server.spawn(serve_requests(
        listener,
        None,
        vec![ScriptedResponse::new(200_u16, b"")],
    ));
    let env = s3_environment(address);
    let client = plain_client();
    let aws = aws_chain(&env, &client);
    let engines = FocusEngines {
        parts: EngineParts {
            environment: Arc::new(env),
            client: Arc::new(client),
            aws: Arc::new(aws),
            store: Arc::clone(&case.store),
        },
    };
    let engine = engines
        .create(export_settings("s3", "parquet", "focus-exports"))
        .unwrap();
    engine
        .export_window(&daily_window(), Some(10_i64))
        .await
        .unwrap();
    let requests = capture_requests(&mut server).await;
    assert_eq!(requests.len(), 1);
    assert_s3_parquet_put(&requests[0]);
    case.close().await;
}

#[test]
fn finops_focus_engine_refuses_an_unknown_provider() {
    let env = environment_from(&[]);
    let client = plain_client();
    let aws = aws_chain(&env, &client);
    let store = Arc::new(PostgresStore { pool: None });
    let engines = FocusEngines {
        parts: EngineParts {
            environment: Arc::new(env),
            client: Arc::new(client),
            aws: Arc::new(aws),
            store,
        },
    };
    let error = engines
        .create(export_settings("unknown", "parquet", "focus-exports"))
        .err()
        .unwrap();
    assert!(matches!(
        error,
        ExportError::Destination(FactoryError::UnsupportedProvider { provider })
            if provider == "unknown"
    ));
}

#[tokio::test]
async fn finops_mavvrik_engine_reads_the_marker_and_delivers() {
    let case = Case::new().await;
    insert_usage_row(&case.store).await;
    let marker_epoch = Utc
        .with_ymd_and_hms(2026, 1, 14, 0, 0, 0)
        .unwrap()
        .timestamp();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut server = JoinSet::new();
    server.spawn(serve_requests(
        listener,
        Some(tls_acceptor()),
        mavvrik_responses(marker_epoch),
    ));
    let env = mavvrik_environment();
    let client = resolving_client(&[
        ("api.mavvrik.dev", address),
        ("storage.googleapis.com", address),
    ]);
    let aws = aws_chain(&env, &client);
    let engines = MavvrikEngines::from(FocusEngines {
        parts: EngineParts {
            environment: Arc::new(env.clone()),
            client: Arc::new(client),
            aws: Arc::new(aws),
            store: Arc::clone(&case.store),
        },
    });
    run_mavvrik_job(&env, engines).await;
    let requests = capture_requests(&mut server).await;
    assert_mavvrik_protocol(&requests, marker_epoch);
    case.close().await;
}

#[test]
fn finops_mavvrik_destination_check_rejects_other_providers() {
    let env = all_providers_environment();
    let client = plain_client();
    let aws = aws_chain(&env, &client);
    let store = Arc::new(PostgresStore { pool: None });
    let engines = FocusEngines {
        parts: EngineParts {
            environment: Arc::new(env),
            client: Arc::new(client),
            aws: Arc::new(aws),
            store,
        },
    };
    assert_eq!(
        rejected_provider(&engines, "s3"),
        "the FOCUS destination factory returned the s3 destination instead of Mavvrik"
    );
    assert_eq!(
        rejected_provider(&engines, "gcs"),
        "the FOCUS destination factory returned the gcs destination instead of Mavvrik"
    );
    assert_eq!(
        rejected_provider(&engines, "vantage"),
        "the FOCUS destination factory returned the vantage destination instead of Mavvrik"
    );
    let destination = engines
        .parts
        .destination_factory()
        .unwrap()
        .create("mavvrik", "focus-exports", &DestinationOverrides::default())
        .unwrap();
    let mavvrik = into_mavvrik(destination).unwrap();
    assert!(format!("{mavvrik:?}").contains("conn-1"));
}

#[test]
fn finops_mavvrik_engine_requires_mavvrik_settings() {
    let env = environment_from(&[]);
    let client = plain_client();
    let aws = aws_chain(&env, &client);
    let engines = MavvrikEngines::from(FocusEngines {
        parts: EngineParts {
            environment: Arc::new(env),
            client: Arc::new(client),
            aws: Arc::new(aws),
            store: Arc::new(PostgresStore { pool: None }),
        },
    });
    let error = engines
        .create(export_settings("s3", "csv", "mavvrik_focus_exports"))
        .err()
        .unwrap();
    assert!(matches!(
        error,
        MavvrikEngineError::Destination(FactoryError::MavvrikDestination(
            ValidationError::MissingSetting {
                key: "MAVVRIK_API_KEY"
            }
        ))
    ));
}

#[tokio::test]
async fn finops_mavvrik_engine_payload_and_filename() {
    let env = mavvrik_environment();
    let client = plain_client();
    let aws = aws_chain(&env, &client);
    let engines = MavvrikEngines::from(FocusEngines {
        parts: EngineParts {
            environment: Arc::new(env),
            client: Arc::new(client),
            aws: Arc::new(aws),
            store: Arc::new(PostgresStore { pool: None }),
        },
    });
    let engine = engines
        .create(export_settings("mavvrik", "csv", "mavvrik_focus_exports"))
        .ok()
        .unwrap();
    let window = daily_window();
    assert_eq!(
        engine.filename(&window).ok().unwrap(),
        "usage_20260114T000000Z_20260115T120000Z.csv"
    );
    assert!(engine.payload(&[]).ok().unwrap().is_empty());
    let payload = engine.payload(&[sample_usage_row()]).ok().unwrap();
    assert!(from_utf8(&payload).unwrap().contains("2026-01-14"));
    let error = engine
        .usage_rows(10_i64, window.start_time, window.end_time)
        .await
        .err()
        .unwrap();
    assert!(matches!(error, MavvrikEngineError::Source(_)));
}
