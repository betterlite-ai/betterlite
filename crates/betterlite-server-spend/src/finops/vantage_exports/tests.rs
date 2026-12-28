#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::{fs, io, str};

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::post;
use axum::{Extension, Router};
use betterlite_auth::auth_identity::roles::Role;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::finops::focus::{UsageData, UsageRow};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::finops::focus::engine::ExportSettings;
use betterlite_logging::finops::metering::clock::SystemClock;
use betterlite_logging::focus_records::destinations::FocusTimeWindow;
use betterlite_models::decisions::Json;
use betterlite_models::vantage_endpoints::{
    VantageDryRunRequest, VantageExportRequest, VantageExportResponse,
};
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings};
use betterlite_server_base::auth_context::testing::master_caller;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::Number;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{
    ExportState, Operation, RequestBody, decode_vantage_export_body, manual, preview, routes,
};
use crate::finops::focus::export::{FocusEngineFactory, FocusExporter, FocusLoggerDeps};
use crate::finops::focus::export_schedule::ScheduleTrigger;
use crate::finops::vantage::export::{VantageExportLogger, VantageLogger};
use crate::finops::vantage::export_schedule::{VantageScheduler, init_vantage_background_job};
use crate::finops::vantage::settings::VantageLoggerParams;
use crate::finops::vantage::store::VantageCallbackList;
use crate::finops::vantage_routes::{self, VantageRoutesState};

#[rstest]
#[case::default("{}", Some(500))]
#[case::null(r#"{"limit":null}"#, None)]
#[case::zero(r#"{"limit":0}"#, Some(0))]
#[case::explicit(r#"{"limit":501}"#, Some(501))]
#[case::negative(r#"{"limit":-1}"#, Some(-1))]
fn decode_preview(#[case] input: &str, #[case] limit: Option<i64>) {
    assert_eq!(
        decode_vantage_export_body(Operation::Preview, input.as_bytes()).unwrap(),
        RequestBody::Preview(VantageDryRunRequest { limit })
    );
}

#[test]
fn decode_export() {
    let empty = decode_vantage_export_body(Operation::Export, b"{}").unwrap();
    assert_eq!(
        empty,
        RequestBody::Export(VantageExportRequest {
            limit: None,
            start_time_utc: None,
            end_time_utc: None
        })
    );
    let one = decode_vantage_export_body(
        Operation::Export,
        br#"{"limit":0,"start_time_utc":"2025-01-02T03:00:00+03:00"}"#,
    )
    .unwrap();
    assert_eq!(
        one,
        RequestBody::Export(VantageExportRequest {
            limit: Some(0),
            start_time_utc: Some("2025-01-02T00:00:00Z".parse().unwrap()),
            end_time_utc: None
        })
    );
}

#[rstest]
#[case::missing(b"")]
#[case::null(b" null ")]
#[case::list(b"[]")]
#[case::invalid_utf8(b"{\"limit\":\"\xff\"}")]
#[case::truncated(b"{")]
#[case::trailing(b"{}{}")]
#[case::unknown(br#"{"other":null}"#)]
#[case::nested(br#"{"limit":{"foo":1}}"#)]
fn decode_rejects_bad_input(#[case] bytes: &[u8]) {
    decode_vantage_export_body(Operation::Preview, bytes).unwrap_err();
    decode_vantage_export_body(Operation::Export, bytes).unwrap_err();
}

#[test]
fn replays_the_vantage_export_body_corpus() {
    let count = fs::read_dir("../betterlite-server/fuzz/corpus/vantage_export_body")
        .unwrap()
        .map(|file| {
            let bytes = fs::read(file.unwrap().path()).unwrap();
            let _preview = decode_vantage_export_body(Operation::Preview, &bytes);
            let _export = decode_vantage_export_body(Operation::Export, &bytes);
            1_usize
        })
        .sum::<usize>();
    assert!(count >= 8);
}

#[derive(Deserialize, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Summary {
    total_records: usize,
    total_tokens: Number,
    total_spend: Number,
    unique_models: usize,
    unique_teams: usize,
}

#[derive(Deserialize)]
struct Samples {
    summary: Summary,
    usage_data: Vec<UsageRow>,
    normalized_data: Vec<BTreeMap<String, Json>>,
}

fn samples(response: &VantageExportResponse) -> Samples {
    assert_eq!(
        response.message,
        "Vantage dry run export completed successfully."
    );
    assert_eq!(response.status, "success");
    let summary: Summary =
        serde_json::from_slice(&serde_json::to_vec(&response.summary).unwrap()).unwrap();
    let data: Samples =
        serde_json::from_slice(&serde_json::to_vec(&response.dry_run_data).unwrap()).unwrap();
    assert_eq!(summary, data.summary);
    data
}

#[test]
fn preview_empty() {
    let result = samples(&preview::response(Vec::new()).unwrap());
    assert!(result.usage_data.is_empty());
    assert!(result.normalized_data.is_empty());
    assert_eq!(
        result.summary,
        Summary {
            total_records: 0,
            total_tokens: "0.0".parse().unwrap(),
            total_spend: "0.0".parse().unwrap(),
            unique_models: 0,
            unique_teams: 0
        }
    );
}

#[test]
fn preview_full_summary() {
    let first_day = r#"{"api_key":"hash","date":"2025-01-01","api_requests":3,"spend":0.125,"prompt_tokens":33,"completion_tokens":9,"team_id":null,"model":null}"#;
    let row: UsageRow = serde_json::from_str(first_day).unwrap();
    let mut rows = vec![row; 50];
    rows.last_mut().unwrap().insert(
        "api_key".to_owned(),
        serde_json::from_str(r#""last""#).unwrap(),
    );
    let previous_day = r#"{"api_key":"omitted","date":"2024-12-31","api_requests":1,"spend":2,"team_id":"blue","model":"test"}"#;
    rows.push(serde_json::from_str(previous_day).unwrap());
    let data = samples(&preview::response(rows).unwrap());
    assert_eq!(
        data.summary,
        Summary {
            total_records: 51,
            total_spend: "8.250".parse().unwrap(),
            total_tokens: "0.0".parse().unwrap(),
            unique_models: 2,
            unique_teams: 2
        }
    );
    assert_eq!(data.usage_data.len(), 50);
    assert_eq!(data.normalized_data.len(), 50);
    check_sample(&data);
}

fn check_sample(data: &Samples) {
    let last = data.usage_data.last().unwrap();
    assert_eq!(
        serde_json::to_string(&last["api_key"]).unwrap(),
        r#""last""#
    );
    assert_eq!(serde_json::to_string(&last["spend"]).unwrap(), "0.125");
    let normalized = data.normalized_data.last().unwrap();
    assert_eq!(
        normalized["BillingAccountId"],
        Json::Text("last".to_owned())
    );
    assert_eq!(
        normalized["BilledCost"],
        Json::Number("0.125".parse().unwrap())
    );
    assert_eq!(
        normalized["ChargePeriodStart"],
        Json::Text("2025-01-01T00:00:00Z".to_owned())
    );
    assert_eq!(
        normalized["ConsumedQuantity"],
        Json::Number("3.0".parse().unwrap())
    );
    assert_eq!(normalized["Tags"], Json::Text("{}".to_owned()));
    assert_eq!(normalized["ChargeDescription"], Json::Null);
    assert_eq!(normalized["ListUnitPrice"], Json::Null);
}

#[test]
fn preview_raw_timestamps_use_prisma_offset() {
    let rows: UsageData = serde_json::from_str(
        r#"[{"api_key":"hash","date":"2025-01-01","api_requests":1,"spend":1,"created_at":"2025-01-01T00:00:00Z","updated_at":"2025-01-01T00:00:00.789Z"}]"#,
    )
    .unwrap();
    let data = samples(&preview::response(rows).unwrap());
    let raw = data.usage_data.first().unwrap();
    assert_eq!(
        serde_json::to_string(&raw["created_at"]).unwrap(),
        r#""2025-01-01T00:00:00+00:00""#
    );
    assert_eq!(
        serde_json::to_string(&raw["updated_at"]).unwrap(),
        r#""2025-01-01T00:00:00.789+00:00""#
    );
    assert_eq!(serde_json::to_string(&raw["spend"]).unwrap(), "1.0");
    let normalized = data.normalized_data.first().unwrap();
    assert_eq!(
        normalized["ChargePeriodStart"],
        Json::Text("2025-01-01T00:00:00Z".to_owned())
    );
    assert_eq!(
        normalized["ChargePeriodEnd"],
        Json::Text("2025-01-02T00:00:00Z".to_owned())
    );
}

#[test]
fn preview_raw_spend_integer_gets_decimal_point() {
    let rows: UsageData = serde_json::from_str(
        r#"[{"api_key":"hash","date":"2025-01-01","api_requests":1,"spend":1}]"#,
    )
    .unwrap();
    let data = samples(&preview::response(rows).unwrap());
    let raw = data.usage_data.first().unwrap();
    assert_eq!(serde_json::to_string(&raw["spend"]).unwrap(), "1.0");
    assert_eq!(
        serde_json::to_string(&data.summary.total_spend).unwrap(),
        "1.0"
    );
}

#[test]
fn preview_present_tokens() {
    let rows = serde_json::from_str(
        r#"[{"api_key":"hash","date":"2025-01-01","api_requests":3,"spend":1,"total_tokens":13}]"#,
    )
    .unwrap();
    let result = samples(&preview::response(rows).unwrap());
    assert_eq!(
        result.summary.total_tokens,
        "13.0".parse::<Number>().unwrap()
    );
    assert_eq!(result.summary.unique_teams, 0);
    assert_eq!(result.summary.unique_models, 0);
}

fn state(stores: Option<RoutedStores>) -> ExportState {
    let environment = BTreeMap::new();
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &environment).unwrap());
    let settings = VantageRoutesState::database(
        stores.clone(),
        CipherSettings {
            signing_key: Some(SecretString::from(
                "a long secret for the local test database",
            )),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        Arc::default(),
    );
    ExportState {
        stores,
        settings,
        http: Arc::new(ProxiedClient::outbound(&policy).unwrap()),
        environment: Arc::new(environment),
    }
}

fn application(inputs: ExportState) -> Router {
    vantage_routes::router(inputs.settings.clone())
        .merge(routes(inputs))
        .layer(Extension(master_caller()))
}

async fn send(app: Router, method: &str, path: &str, body: &str, status: StatusCode) -> Vec<u8> {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = timeout(Duration::from_secs(10), app.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), status);
    assert_eq!(response.headers()["content-type"], "application/json");
    to_bytes(response.into_body(), 1_000_000)
        .await
        .unwrap()
        .to_vec()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Failure {
    detail: BTreeMap<String, String>,
}

fn detail(body: &[u8]) -> String {
    let failure: Failure = serde_json::from_slice(body).unwrap();
    assert_eq!(failure.detail.len(), 1);
    failure.detail["error"].clone()
}

#[rstest]
#[case::preview("/vantage/dry-run")]
#[case::manual("/vantage/export")]
#[tokio::test]
async fn export_admin_only(#[case] path: &str) {
    let app = routes(state(None));
    let mut viewer = master_caller();
    viewer.principal.roles = vec![Role::PlatformViewer];
    let denied = send(
        app.clone().layer(Extension(viewer)),
        "POST",
        path,
        "{}",
        StatusCode::FORBIDDEN,
    )
    .await;
    assert!(!detail(&denied).is_empty());
    let missing = send(
        app.clone().layer(Extension(master_caller())),
        "POST",
        path,
        "{}",
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(!detail(&missing).is_empty());
    send(app, "POST", path, "{}", StatusCode::UNAUTHORIZED).await;
}

#[derive(Deserialize)]
struct Validation {
    detail: Vec<Issue>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue {
    loc: Vec<Location>,
    r#type: String,
    msg: String,
}
#[derive(Deserialize, Debug, PartialEq, Eq)]
#[serde(untagged)]
enum Location {
    Field(String),
    Position(usize),
}

fn body_location(field: Option<&str>, position: Option<usize>) -> Vec<Location> {
    let mut loc = vec![Location::Field("body".to_owned())];
    loc.extend(field.map(|part| Location::Field(part.to_owned())));
    loc.extend(position.map(Location::Position));
    loc
}

#[rstest]
#[case::date(
    r#"{"end_time_utc":"bad"}"#,
    "end_time_utc",
    "datetime_from_date_parsing"
)]
#[case::date_type(r#"{"start_time_utc":[]}"#, "start_time_utc", "datetime_type")]
#[case::type_error(r#"{"limit":[]}"#, "limit", "int_type")]
#[case::string(r#"{"limit":"wrong"}"#, "limit", "int_parsing")]
#[case::fraction(r#"{"limit":1.5}"#, "limit", "int_from_float")]
#[case::unknown(r#"{"unknown":0}"#, "unknown", "extra_forbidden")]
#[tokio::test]
async fn decode_validation(#[case] body: &str, #[case] field: &str, #[case] kind: &str) {
    let app = routes(state(None)).layer(Extension(master_caller()));
    let response = send(
        app,
        "POST",
        "/vantage/export",
        body,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    let errors: Validation = serde_json::from_slice(&response).unwrap();
    assert_eq!(errors.detail.len(), 1);
    let issue = errors.detail.first().unwrap();
    assert_eq!(issue.loc, body_location(Some(field), None));
    assert_eq!(issue.r#type, kind);
    assert!(!issue.msg.is_empty());
}

type ExportCall = (Option<i64>, Option<FocusTimeWindow>);

#[derive(Default, Clone)]
struct DeliveryLog(Arc<Mutex<Vec<ExportCall>>>);

impl FocusEngineFactory for DeliveryLog {
    type Engine = Self;
    fn create(&self, _settings: ExportSettings) -> Result<Self, io::Error> {
        Ok(self.clone())
    }
}

impl FocusExporter for DeliveryLog {
    type Error = io::Error;

    fn export_all(
        &self,
        limit: Option<i64>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.record((limit, None));
        ready(Ok(()))
    }

    fn export_window(
        &self,
        window: &FocusTimeWindow,
        limit: Option<i64>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        self.record((limit, Some(window.clone())));
        ready(Ok(()))
    }
}

impl DeliveryLog {
    fn record(&self, call: ExportCall) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }

    fn logger(&self) -> Arc<dyn VantageExportLogger> {
        let deps = FocusLoggerDeps {
            factory: self.clone(),
            clock: Arc::new(SystemClock),
            pod_lock: None,
            tasks: TaskTracker::new(),
        };
        Arc::new(
            VantageLogger::new(
                &BTreeMap::<String, String>::new(),
                VantageLoggerParams::default(),
                deps,
            )
            .unwrap(),
        )
    }
}

#[derive(Default)]
struct Scheduled(Mutex<Option<Arc<dyn VantageExportLogger>>>);
impl VantageScheduler for Scheduled {
    type Error = io::Error;
    fn add_job(
        &self,
        logger: Arc<dyn VantageExportLogger>,
        _trigger: ScheduleTrigger,
    ) -> Result<(), Self::Error> {
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *slot = Some(logger);
        Ok(())
    }
}

const EXPORT: &str = "/vantage/export";
const WINDOW: &str =
    r#"{"limit":37,"start_time_utc":"2025-01-01T00:00:00Z","end_time_utc":"2025-01-02T00:00:00Z"}"#;
const NEXT_WINDOW: &str =
    r#"{"start_time_utc":"2025-01-02T00:00:00Z","end_time_utc":"2025-01-03T00:00:00Z"}"#;

#[tokio::test]
async fn export_live_first_and_window() {
    let inputs = state(None);
    let list = Arc::clone(&inputs.settings.loggers);
    let app = routes(inputs).layer(Extension(master_caller()));
    let primary = DeliveryLog::default();
    let next = DeliveryLog::default();
    list.register(next.logger(), VantageCallbackList::Success);
    list.register(primary.logger(), VantageCallbackList::Callbacks);
    let reply = send(app.clone(), "POST", EXPORT, WINDOW, StatusCode::OK).await;
    assert_eq!(
        serde_json::from_slice::<VantageExportResponse>(&reply).unwrap(),
        VantageExportResponse {
            status: "success".to_owned(),
            message: "Vantage export completed successfully".to_owned(),
            dry_run_data: None,
            summary: None
        }
    );
    assert!(next.0.lock().unwrap().is_empty());
    let (limit, window) = primary.0.lock().unwrap().pop().unwrap();
    let range = window.unwrap();
    assert_eq!(limit, Some(37));
    assert_eq!(range.start_time.to_rfc3339(), "2025-01-01T00:00:00+00:00");
    assert_eq!(range.end_time.to_rfc3339(), "2025-01-02T00:00:00+00:00");
    assert_eq!(range.frequency, "hourly");
    assert_eq!(list.remove_from_list(VantageCallbackList::Callbacks), 1);
    send(app, "POST", EXPORT, "{}", StatusCode::OK).await;
    let (all_limit, all_window) = next.0.lock().unwrap().pop().unwrap();
    assert!(all_limit.is_none());
    assert!(all_window.is_none());
}

#[tokio::test]
async fn export_unpaired_service_error() {
    let inputs = state(None);
    let deliveries = DeliveryLog::default();
    inputs
        .settings
        .loggers
        .register(deliveries.logger(), VantageCallbackList::Failure);
    let app = routes(inputs).layer(Extension(master_caller()));
    let error = send(
        app,
        "POST",
        EXPORT,
        r#"{"end_time_utc":"2025-01-01"}"#,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(!detail(&error).is_empty());
    assert!(deliveries.0.lock().unwrap().is_empty());
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn provision() -> (PostgresFixture, Arc<PostgresStore>) {
    let env = Environment::parse_from(["finops"]);
    let url = env.url.map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let config = fixture.options.config.clone();
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(2)
        .build()
        .unwrap();
    (fixture, Arc::new(PostgresStore { pool: Some(pool) }))
}

async fn database() -> (PostgresFixture, ExportState) {
    let (fixture, store) = provision().await;
    (fixture, state(Some(RoutedStores::writer_only(store))))
}

const INIT: &str = r#"{"api_key":"test-key","integration_token":"test-integration","base_url":"http://127.0.0.1:1"}"#;

#[tokio::test]
async fn export_delete_retains_job() {
    let (fixture, inputs) = database().await;
    let loggers = Arc::clone(&inputs.settings.loggers);
    let app = application(inputs);
    send(app.clone(), "POST", EXPORT, "{}", StatusCode::NOT_FOUND).await;
    send(app.clone(), "POST", "/vantage/init", INIT, StatusCode::OK).await;
    send(app.clone(), "POST", EXPORT, "{}", StatusCode::OK).await;
    assert!(loggers.snapshot().is_empty());
    send(
        app.clone(),
        "POST",
        EXPORT,
        r#"{"limit":-1}"#,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    let recorded = DeliveryLog::default();
    loggers.register(recorded.logger(), VantageCallbackList::Callbacks);
    let scheduled = Scheduled::default();
    init_vantage_background_job(&loggers, &scheduled).unwrap();
    send(app.clone(), "POST", EXPORT, "{}", StatusCode::OK).await;
    send(app.clone(), "DELETE", "/vantage/delete", "", StatusCode::OK).await;
    send(app, "POST", EXPORT, "{}", StatusCode::NOT_FOUND).await;
    let bound = scheduled.0.lock().unwrap().take().unwrap();
    bound.initialize_focus_export_job().await.unwrap();
    let calls = recorded.0.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert!(calls.first().unwrap().1.is_none());
    assert!(calls.last().unwrap().1.is_some());
    fixture.close_async().await.unwrap();
}

async fn assert_empty_preview(app: Router) {
    let reply = send(app, "POST", "/vantage/dry-run", "{}", StatusCode::OK).await;
    assert_eq!(
        samples(&serde_json::from_slice::<VantageExportResponse>(&reply).unwrap())
            .summary
            .total_records,
        0
    );
}

#[tokio::test]
async fn preview_without_credentials() {
    let (fixture, inputs) = database().await;
    let app = routes(inputs).layer(Extension(master_caller()));
    assert_empty_preview(app.clone()).await;
    let error = send(
        app,
        "POST",
        "/vantage/dry-run",
        r#"{"limit":-1}"#,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(!detail(&error).is_empty());
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::absent("", "missing", None)]
#[case::whitespace("   ", "json_invalid", Some(3))]
#[case::null("null", "model_attributes_type", None)]
#[case::array("[]", "model_attributes_type", None)]
#[case::truncated("{", "json_invalid", Some(1))]
#[case::extra("{}{}", "json_invalid", Some(2))]
#[case::field_error_then_eof(r#"{"limit":"wrong""#, "json_invalid", Some(16))]
#[tokio::test]
async fn decode_document(#[case] input: &str, #[case] kind: &str, #[case] position: Option<usize>) {
    let app = routes(state(None)).layer(Extension(master_caller()));
    let response = send(app, "POST", EXPORT, input, StatusCode::UNPROCESSABLE_ENTITY).await;
    let errors: Validation = serde_json::from_slice(&response).unwrap();
    let issue = errors.detail.first().unwrap();
    assert_eq!(issue.loc, body_location(None, position));
    assert_eq!(issue.r#type, kind);
}

#[tokio::test]
async fn decode_invalid_utf8() {
    let app = routes(state(None)).layer(Extension(master_caller()));
    let request = Request::builder()
        .method("POST")
        .uri(EXPORT)
        .header("content-type", "application/json")
        .body(Body::from(b"{\"limit\":\"\xff\"}".to_vec()))
        .unwrap();
    let response = timeout(Duration::from_secs(10), app.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response.headers()["content-type"], "application/json");
    let body = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    let errors: Validation = serde_json::from_slice(&body).unwrap();
    let issue = errors.detail.first().unwrap();
    assert_eq!(issue.loc, body_location(None, Some(10)));
    assert_eq!(issue.r#type, "json_invalid");
}

#[rstest]
#[case::empty("{}", StatusCode::NOT_FOUND)]
#[case::all_null(r#"{"base_url":null}"#, StatusCode::OK)]
#[case::unknown_key(r#"{"other":null}"#, StatusCode::OK)]
#[case::environment(r#"{"base_url":"http://127.0.0.1:1"}"#, StatusCode::OK)]
#[case::empty_token(r#"{"integration_token":""}"#, StatusCode::INTERNAL_SERVER_ERROR)]
#[case::unreadable(r#"{"api_key":"not-ciphertext"}"#, StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn export_stored_settings(#[case] settings: &str, #[case] expected: StatusCode) {
    let (fixture, mut inputs) = database().await;
    inputs.environment = Arc::new(BTreeMap::from([
        ("VANTAGE_API_KEY".to_owned(), "test-key".to_owned()),
        (
            "VANTAGE_INTEGRATION_TOKEN".to_owned(),
            "test-integration".to_owned(),
        ),
        (
            "VANTAGE_BASE_URL".to_owned(),
            "http://127.0.0.1:1".to_owned(),
        ),
    ]));
    let stores = inputs.stores.as_ref().unwrap();
    let client = stores.writer.session().await.unwrap();
    client.execute(
        r#"INSERT INTO "LiteLLM_Config" (param_name,param_value) VALUES ('vantage_settings',to_jsonb($1::text))"#,
        &[&settings]
    ).await.unwrap();
    drop(client);
    let app = routes(inputs).layer(Extension(master_caller()));
    send(app, "POST", EXPORT, "{}", expected).await;
    fixture.close_async().await.unwrap();
}

const DAILY_ROWS: &str = r#"INSERT INTO "LiteLLM_DailyUserSpend"
    (id,user_id,date,api_key,model,spend,created_at,updated_at) VALUES
    ('one','user-1','2025-01-01','hash','model-one',1.5,'2025-01-01','2025-01-01'),
    ('two','user-1','2025-01-02','hash','model-two',1.5,'2025-01-02','2025-01-02'),
    ('three','user-1','2025-01-03','hash','model-three',1.5,'2025-01-03','2025-01-03')"#;

struct UploadServer {
    init: String,
    received: mpsc::Receiver<(HeaderMap, Bytes)>,
    server: JoinSet<()>,
}

async fn upload_fixture(store: &PostgresStore, upstream: StatusCode) -> UploadServer {
    let client = store.session().await.unwrap();
    client.execute(DAILY_ROWS, &[]).await.unwrap();
    drop(client);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (sent, received) = mpsc::channel(1);
    let receiver = Router::new().route(
        "/v2/integrations/test-integration/costs.csv",
        post(move |headers: HeaderMap, body: Bytes| async move {
            sent.try_send((headers, body)).unwrap();
            upstream
        }),
    );
    let mut server = JoinSet::new();
    server.spawn(async move { axum::serve(listener, receiver).await.unwrap() });
    let init = INIT.replace("127.0.0.1:1", &address.to_string());
    UploadServer {
        init,
        received,
        server,
    }
}

async fn initialized_upload(inputs: ExportState, upstream: StatusCode) -> (Router, UploadServer) {
    let upload = upload_fixture(&inputs.stores.as_ref().unwrap().writer, upstream).await;
    let app = application(inputs);
    send(
        app.clone(),
        "POST",
        "/vantage/init",
        &upload.init,
        StatusCode::OK,
    )
    .await;
    (app, upload)
}

#[rstest]
#[case::bounded(WINDOW, StatusCode::OK, StatusCode::OK)]
#[case::unbounded("{}", StatusCode::OK, StatusCode::OK)]
#[case::refused(WINDOW, StatusCode::BAD_REQUEST, StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn export_multipart(
    #[case] request: &str,
    #[case] upstream: StatusCode,
    #[case] expected: StatusCode,
) {
    let (fixture, inputs) = database().await;
    let (app, mut upload) = initialized_upload(inputs, upstream).await;
    send(app, "POST", EXPORT, request, expected).await;
    check_multipart(&mut upload, request);
    upload.server.shutdown().await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn export_replica_and_failover() {
    let (primary, writer) = provision().await;
    let (replica, reader) = provision().await;
    let mut upload = upload_fixture(&writer, StatusCode::OK).await;
    let previous = upload.init.replace("test-integration", "previous");
    let seed = application(state(Some(RoutedStores::writer_only(Arc::clone(&reader)))));
    send(seed, "POST", "/vantage/init", &previous, StatusCode::OK).await;
    let stores = RoutedStores {
        writer,
        reader,
        availability: Arc::default(),
    };
    let availability = Arc::clone(&stores.availability);
    let app = application(state(Some(stores)));
    assert_empty_preview(app.clone()).await;
    send(app.clone(), "POST", EXPORT, WINDOW, StatusCode::OK).await;
    let update = r#"{"integration_token":"test-integration"}"#;
    send(
        app.clone(),
        "PUT",
        "/vantage/settings",
        update,
        StatusCode::OK,
    )
    .await;
    send(app.clone(), "POST", EXPORT, WINDOW, StatusCode::OK).await;
    assert!(upload.received.is_empty());
    availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    send(app, "POST", EXPORT, WINDOW, StatusCode::OK).await;
    check_multipart(&mut upload, WINDOW);
    upload.server.shutdown().await;
    replica.close_async().await.unwrap();
    primary.close_async().await.unwrap();
}

#[tokio::test]
async fn export_callback_after_delete() {
    let (fixture, inputs) = database().await;
    let (app, mut upload) = initialized_upload(inputs.clone(), StatusCode::OK).await;
    let logger = manual::local_logger(&inputs).await.unwrap();
    let lists = &inputs.settings.loggers;
    lists.register(Arc::clone(&logger), VantageCallbackList::Callbacks);
    lists.register(logger, VantageCallbackList::Success);
    send(app.clone(), "POST", "/vantage/init", INIT, StatusCode::OK).await;
    let before = send(app.clone(), "POST", EXPORT, WINDOW, StatusCode::OK).await;
    check_multipart(&mut upload, WINDOW);
    send(app.clone(), "DELETE", "/vantage/delete", "", StatusCode::OK).await;
    assert!(!lists.has_registered_in(VantageCallbackList::Callbacks));
    let after = send(app, "POST", EXPORT, NEXT_WINDOW, StatusCode::OK).await;
    assert_eq!(after, before);
    check_multipart(&mut upload, NEXT_WINDOW);
    upload.server.shutdown().await;
    fixture.close_async().await.unwrap();
}

fn check_multipart(upload: &mut UploadServer, request: &str) {
    let (headers, body) = upload.received.try_recv().unwrap();
    assert_eq!(headers["authorization"], "Bearer test-key");
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("multipart/form-data; boundary=")
    );
    let csv = str::from_utf8(&body).unwrap();
    assert!(csv.contains(r#"name="csv""#));
    assert_eq!(csv.contains("model-one"), request != NEXT_WINDOW);
    assert!(csv.contains("model-two"));
    assert_eq!(csv.contains("model-three"), request != WINDOW);
    if request == WINDOW {
        assert!(csv.contains(r#"filename="usage_20250101T000000Z_20250102T000000Z.csv""#));
    } else if request == NEXT_WINDOW {
        assert!(csv.contains(r#"filename="usage_20250102T000000Z_20250103T000000Z.csv""#));
    }
}
