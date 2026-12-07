use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::http::{Method, StatusCode};
use betterlite_db::encryption_scan::report::{
    LocationCounts, MigrationReport, MigrationReportProjection,
};
use betterlite_db::encryption_scan::storage::scan_tables;
use betterlite_db::encryption_scan::{DbCipher, ScanError};
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredValue};
use clap::Parser;
use deadpool_postgres::{Client, Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;

use super::super::fixtures::PINNED_TABLES_SQL;
use super::super::route::{self, CHECK_PATH, MIGRATE_PATH};
use super::super::service::MigrationService;
use super::support::{self, CheckBody, MigrateBody, TestError};

const INSERT_MODEL_SQL: &str = r#"INSERT INTO "LiteLLM_ProxyModelTable" (model_id, litellm_params) VALUES ('pinned-model', to_jsonb($1::text))"#;
const INSERT_CREDENTIAL_SQL: &str = r#"INSERT INTO "LiteLLM_CredentialsTable" (credential_name, credential_values) VALUES ($1, to_jsonb($2::text))"#;
const MODEL_TEXT_SQL: &str =
    r#"SELECT litellm_params::text FROM "LiteLLM_ProxyModelTable" WHERE model_id = 'pinned-model'"#;
const CREDENTIAL_TEXT_SQL: &str =
    r#"SELECT credential_values::text FROM "LiteLLM_CredentialsTable" WHERE credential_name = $1"#;
const UPDATE_ONE_SQL: &str = r#"UPDATE "LiteLLM_CredentialsTable" SET credential_values = to_jsonb($1::text) WHERE credential_name = 'one'"#;
const REPLACEMENT: &str = r#"{"api_key":"replaced"}"#;
const MIGRATED_ONE: &str = r#"{"api_key":"v2:gcm:aaaa"}"#;
const MODEL_ROW: &str = r#"{"api_key":"__SEALED__","api_base":"http://plain"}"#;
const INTERNAL: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;
const PINNED_CREDENTIAL_COUNTS: LocationCounts = LocationCounts {
    scanned: 2,
    migrated: 0,
    already_v2: 1,
    plaintext: 1,
    undecryptable: 0,
    legacy: 0,
};
const PINNED_MODEL_COUNTS: LocationCounts = LocationCounts {
    scanned: 2,
    migrated: 0,
    already_v2: 0,
    plaintext: 1,
    undecryptable: 0,
    legacy: 1,
};

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["master-key-rotation-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(
        url.as_ref(),
        vec![PINNED_TABLES_SQL.to_owned()],
    )
    .resolve()
    .await
    .unwrap();
    let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
    let pool = Pool::builder(manager).max_size(4).build().unwrap();
    (fixture, pool)
}

async fn close(fixture: PostgresFixture, pool: &Pool) {
    pool.close();
    fixture.close_async().await.unwrap();
}

fn test_cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("pinned-salt".to_owned())),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

fn sealed_text(cipher: &DbCipher, text: &str) -> String {
    let value = StoredValue::<()>::Text(SecretString::from(text.to_owned()));
    let sealed = cipher.encrypt_value(value, None).unwrap();
    let StoredValue::Text(ciphertext) = sealed else {
        panic!("a sealed text value stays text");
    };
    ciphertext.expose_secret().to_owned()
}

async fn credential_text(client: &Client, name: &str) -> String {
    let stored: String = client
        .query_one(CREDENTIAL_TEXT_SQL, &[&name])
        .await
        .unwrap()
        .get(0);
    serde_json::from_str(&stored).unwrap()
}

async fn model_text(client: &Client) -> String {
    let stored: String = client.query_one(MODEL_TEXT_SQL, &[]).await.unwrap().get(0);
    serde_json::from_str(&stored).unwrap()
}

#[derive(Debug, thiserror::Error)]
enum ScanServiceError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Scan(#[from] ScanError),
    #[error(transparent)]
    Injected(#[from] TestError),
}

#[derive(Clone, Copy)]
enum ScanMode {
    DryRun,
    Partial,
    Failure,
}

struct ScanService {
    store: PostgresStore,
    cipher: Arc<DbCipher>,
    mode: ScanMode,
    rolled_back: AtomicBool,
}

impl ScanService {
    async fn scan(&self) -> Result<MigrationReport, ScanServiceError> {
        let client = self.store.session().await?;
        scan_tables(&**client, &self.cipher)
            .await
            .map_err(ScanServiceError::Scan)
    }

    // the first failure attempt writes inside a transaction and rolls back; the second writes and then fails
    async fn fail_after_write(&self) -> Result<MigrationReport, ScanServiceError> {
        let rollback = !self.rolled_back.swap(true, Ordering::SeqCst);
        let client = self.store.session().await?;
        if rollback {
            client.batch_execute("BEGIN").await.unwrap();
            client
                .execute(UPDATE_ONE_SQL, &[&REPLACEMENT])
                .await
                .unwrap();
            client.batch_execute("ROLLBACK").await.unwrap();
        } else {
            client
                .execute(UPDATE_ONE_SQL, &[&REPLACEMENT])
                .await
                .unwrap();
        }
        Err(ScanServiceError::Injected(TestError::MissingKey))
    }

    async fn run(&self, request: Request) -> Result<MigrationReport, ScanServiceError> {
        match (request, self.mode) {
            (Request::Migrate { dry_run }, ScanMode::DryRun) => {
                assert!(dry_run, "the dry-run scan service only serves a dry run");
                self.scan().await
            }
            (Request::Migrate { dry_run }, ScanMode::Partial) => {
                assert!(!dry_run, "the partial service performs the migration");
                let client = self.store.session().await?;
                client
                    .execute(UPDATE_ONE_SQL, &[&MIGRATED_ONE])
                    .await
                    .map_err(|source| ScanServiceError::Database(backend(source)))?;
                scan_tables(&**client, &self.cipher)
                    .await
                    .map_err(ScanServiceError::Scan)
            }
            (Request::Migrate { .. }, ScanMode::Failure) => self.fail_after_write().await,
            (Request::Check, ScanMode::Failure) => Ok(MigrationReport {
                locations: Vec::new(),
            }),
            (Request::Check, ScanMode::DryRun | ScanMode::Partial) => self.scan().await,
        }
    }
}

fn scan_service(pool: &Pool, mode: ScanMode) -> Arc<ScanService> {
    Arc::new(ScanService {
        store: PostgresStore {
            pool: Some(pool.clone()),
        },
        cipher: Arc::new(test_cipher()),
        mode,
        rolled_back: AtomicBool::new(false),
    })
}

enum Request {
    Migrate { dry_run: bool },
    Check,
}

impl MigrationService for ScanService {
    type Error = ScanServiceError;

    async fn migrate(
        &self,
        dry_run: bool,
        _actor: Option<&str>,
        _tasks: &TaskTracker,
    ) -> Result<MigrationReport, ScanServiceError> {
        self.run(Request::Migrate { dry_run }).await
    }

    async fn check(&self, _tasks: &TaskTracker) -> Result<MigrationReport, ScanServiceError> {
        self.run(Request::Check).await
    }
}

fn location_counts(report: &MigrationReportProjection, name: &str) -> LocationCounts {
    let counts = report
        .locations
        .get(name)
        .expect("the location is reported");
    counts.clone()
}

struct SeededRows {
    model: String,
    credential: String,
}

async fn seed_pinned_rows(pool: &Pool) -> SeededRows {
    let setup = pool.get().await.unwrap();
    let sealed = sealed_text(&test_cipher(), "sk-pinned");
    let params = MODEL_ROW.replace("__SEALED__", &sealed);
    setup.execute(INSERT_MODEL_SQL, &[&params]).await.unwrap();
    setup
        .execute(
            INSERT_CREDENTIAL_SQL,
            &[
                &"pinned",
                &r#"{"api_key":"v2:gcm:deadbeef","note":"plain"}"#,
            ],
        )
        .await
        .unwrap();
    let rows = SeededRows {
        model: model_text(&setup).await,
        credential: credential_text(&setup, "pinned").await,
    };
    drop(setup);
    rows
}

async fn pinned_check_body(pool: &Pool) -> CheckBody {
    let service = scan_service(pool, ScanMode::DryRun);
    let (status, text) = support::call(
        route::routes(Some(service)),
        Method::GET,
        CHECK_PATH,
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    serde_json::from_str(&text).unwrap()
}

fn assert_pinned_report(report: &MigrationReportProjection, expected: &[(&str, LocationCounts)]) {
    let names: Vec<&str> = report.locations.keys().map(String::as_str).collect();
    let expected_names: Vec<&str> = expected.iter().map(|(name, _)| *name).collect();
    assert_eq!(names, expected_names);
    for (name, counts) in expected {
        assert_eq!(report.locations.get(*name), Some(counts));
    }
}

async fn assert_pinned_dry_run(pool: &Pool, checked: &MigrationReportProjection) {
    let service = scan_service(pool, ScanMode::DryRun);
    let (status, text) = support::call(
        route::routes(Some(service)),
        Method::POST,
        &format!("{MIGRATE_PATH}?dry_run=true"),
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let migrated: MigrateBody = serde_json::from_str(&text).unwrap();
    assert!(migrated.dry_run);
    assert_eq!(&migrated.report, checked);
}

async fn assert_pinned_rows_unchanged(pool: &Pool, before: &SeededRows) {
    let reader = pool.get().await.unwrap();
    assert_eq!(model_text(&reader).await, before.model);
    assert_eq!(credential_text(&reader, "pinned").await, before.credential);
    drop(reader);
}

pub(super) async fn pinned_rows() {
    let (fixture, pool) = database().await;
    let before = seed_pinned_rows(&pool).await;
    let checked = pinned_check_body(&pool).await;
    assert_eq!(checked.status, "success");
    assert_eq!(checked.report.residual_legacy, 1);
    assert_eq!(checked.report.total_undecryptable, 0);
    assert_pinned_report(
        &checked.report,
        &[
            ("config_environment_variables", support::zero_counts()),
            ("credentials", PINNED_CREDENTIAL_COUNTS),
            ("mcp_server", support::zero_counts()),
            ("mcp_user_credentials", support::zero_counts()),
            ("mcp_user_env_vars", support::zero_counts()),
            ("model_table", PINNED_MODEL_COUNTS),
        ],
    );
    assert_pinned_dry_run(&pool, &checked.report).await;
    assert_pinned_rows_unchanged(&pool, &before).await;
    close(fixture, &pool).await;
}

struct FailureRows {
    one: String,
    two: String,
}

async fn seed_failure_rows(pool: &Pool) -> FailureRows {
    let setup = pool.get().await.unwrap();
    setup
        .execute(INSERT_CREDENTIAL_SQL, &[&"one", &r#"{"api_key":"one"}"#])
        .await
        .unwrap();
    setup
        .execute(INSERT_CREDENTIAL_SQL, &[&"two", &r#"{"api_key":"two"}"#])
        .await
        .unwrap();
    let rows = FailureRows {
        one: credential_text(&setup, "one").await,
        two: credential_text(&setup, "two").await,
    };
    drop(setup);
    rows
}

async fn failed_post(service: &Arc<ScanService>) -> String {
    let (status, text) = support::call(
        route::routes(Some(Arc::clone(service))),
        Method::POST,
        MIGRATE_PATH,
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    text
}

async fn assert_credential(pool: &Pool, name: &str, expected: &str) {
    let reader = pool.get().await.unwrap();
    assert_eq!(credential_text(&reader, name).await, expected);
    drop(reader);
}

pub(super) async fn failure_effects() {
    let (fixture, pool) = database().await;
    let before = seed_failure_rows(&pool).await;
    let service = scan_service(&pool, ScanMode::Failure);
    assert_eq!(failed_post(&service).await, INTERNAL);
    assert_credential(&pool, "one", &before.one).await;
    assert_credential(&pool, "two", &before.two).await;
    assert_eq!(failed_post(&service).await, INTERNAL);
    assert_credential(&pool, "one", REPLACEMENT).await;
    assert_credential(&pool, "two", &before.two).await;
    close(fixture, &pool).await;
}

#[tokio::test]
async fn dry_run_rows_unchanged() {
    let (fixture, pool) = database().await;
    let setup = pool.get().await.unwrap();
    let sealed = sealed_text(&test_cipher(), "sk-dry");
    let row = format!(r#"{{"api_key":"{sealed}"}}"#);
    setup
        .execute(INSERT_CREDENTIAL_SQL, &[&"dry", &row])
        .await
        .unwrap();
    let before = credential_text(&setup, "dry").await;
    drop(setup);

    let service = scan_service(&pool, ScanMode::DryRun);
    let (status, text) = support::call(
        route::routes(Some(service)),
        Method::POST,
        &format!("{MIGRATE_PATH}?dry_run=true"),
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: MigrateBody = serde_json::from_str(&text).unwrap();
    assert!(body.dry_run);
    assert_eq!(body.report.residual_legacy, 1);
    let reader = pool.get().await.unwrap();
    assert_eq!(credential_text(&reader, "dry").await, before);
    drop(reader);
    close(fixture, &pool).await;
}

#[tokio::test]
async fn check_rows_unchanged() {
    let (fixture, pool) = database().await;
    let setup = pool.get().await.unwrap();
    let sealed = sealed_text(&test_cipher(), "sk-check");
    let row = format!(r#"{{"api_key":"{sealed}"}}"#);
    setup
        .execute(INSERT_CREDENTIAL_SQL, &[&"check", &row])
        .await
        .unwrap();
    let before = credential_text(&setup, "check").await;
    drop(setup);

    let service = scan_service(&pool, ScanMode::DryRun);
    let (status, text) = support::call(
        route::routes(Some(service)),
        Method::GET,
        CHECK_PATH,
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: CheckBody = serde_json::from_str(&text).unwrap();
    assert_eq!(body.report.residual_legacy, 1);
    assert_eq!(body.report.total_undecryptable, 0);
    let reader = pool.get().await.unwrap();
    assert_eq!(credential_text(&reader, "check").await, before);
    drop(reader);
    close(fixture, &pool).await;
}

async fn seed_partial_rows(pool: &Pool) -> String {
    let sealed = sealed_text(&test_cipher(), "sk-partial");
    let row = format!(r#"{{"api_key":"{sealed}"}}"#);
    let setup = pool.get().await.unwrap();
    setup
        .execute(INSERT_CREDENTIAL_SQL, &[&"one", &row])
        .await
        .unwrap();
    setup
        .execute(INSERT_CREDENTIAL_SQL, &[&"two", &row])
        .await
        .unwrap();
    drop(setup);
    row
}

async fn partial_migration_report(pool: &Pool) -> MigrationReportProjection {
    let service = scan_service(pool, ScanMode::Partial);
    let (status, text) = support::call(
        route::routes(Some(service)),
        Method::POST,
        MIGRATE_PATH,
        Some(support::admin()),
        "",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let body: MigrateBody = serde_json::from_str(&text).unwrap();
    assert!(!body.dry_run);
    assert_eq!(body.report.residual_legacy, 1);
    body.report
}

#[tokio::test]
async fn migration_partial_effects() {
    let (fixture, pool) = database().await;
    let row = seed_partial_rows(&pool).await;
    let report = partial_migration_report(&pool).await;
    assert_eq!(
        location_counts(&report, "credentials"),
        LocationCounts {
            scanned: 2,
            migrated: 0,
            already_v2: 1,
            plaintext: 0,
            undecryptable: 0,
            legacy: 1,
        }
    );
    assert_credential(&pool, "one", MIGRATED_ONE).await;
    assert_credential(&pool, "two", &row).await;
    close(fixture, &pool).await;
}
