#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_db::database_replica::availability::Availability;
use betterlite_db::finops::cloudzero_settings::CloudZeroSettingsWrite;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_logging::finops::cloudzero::delivery::transport::{
    BillingDropRequest, BillingTransport, Clock,
};
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;

use super::backend::{CloudZeroBackend as _, CloudZeroRunError, ExportRequest};
use super::database::DatabaseCloudZeroBackend;
use super::transport::BillingPostError;
use crate::finops::cloudzero::schedule::ExportOperation;

const POOL_SIZE: usize = 2;
const SIGNING_KEY: &str = "b3076-database-backend-key";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

#[derive(Clone)]
struct NoBilling;

impl BillingTransport for NoBilling {
    type Error = BillingPostError;

    #[expect(
        clippy::unused_async_trait_impl,
        reason = "the BillingTransport trait declares post async; this fake sends nothing"
    )]
    async fn post<'request>(
        &'request self,
        _request: &'request BillingDropRequest<'request>,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

struct Fixture {
    fixture: PostgresFixture,
    store: PostgresStore,
}

impl Fixture {
    async fn provision() -> Self {
        let url = Environment::parse_from(["finops-cloudzero-database-tests"])
            .url
            .map(SecretString::from);
        let fixture =
            PostgresFixture::provision_with_statements(url.as_ref(), vec![BASELINE.to_owned()])
                .resolve()
                .await
                .expect("a test database");
        let config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("a database URL");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(POOL_SIZE)
            .build()
            .expect("a connection pool");
        Self {
            fixture,
            store: PostgresStore { pool: Some(pool) },
        }
    }

    fn backend(
        &self,
        environment: BTreeMap<String, String>,
    ) -> DatabaseCloudZeroBackend<NoBilling, FixedClock> {
        DatabaseCloudZeroBackend {
            store: Arc::new(self.store.clone()),
            availability: Availability::default(),
            cipher: Arc::new(DbCipher {
                settings: CipherSettings {
                    signing_key: Some(SecretString::from(String::from(SIGNING_KEY))),
                    algorithm: Algorithm::XSalsa20Poly1305,
                },
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            }),
            environment: Arc::new(environment),
            timezone_database: TimeZoneDatabase::from_env(),
            transport: NoBilling,
            clock: FixedClock,
        }
    }

    async fn close(self) {
        self.store.pool.expect("a pool").close();
        // the closed pool's drivers need a turn to close their sockets before DROP DATABASE
        yield_now().await;
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

fn settings(api_key: &str, connection_id: &str, timezone: &str) -> CloudZeroSettingsWrite {
    CloudZeroSettingsWrite {
        api_key: SecretString::from(String::from(api_key)),
        connection_id: String::from(connection_id),
        timezone: String::from(timezone),
    }
}

#[tokio::test]
async fn read_settings_returns_the_row_written_through_the_backend() {
    let fixture = Fixture::provision().await;
    let backend = fixture.backend(BTreeMap::new());
    let write = settings("sk-b3076-database", "connection-database", "Europe/Berlin");
    backend
        .write_settings(write)
        .await
        .expect("the settings are written");
    let stored = backend
        .read_settings()
        .await
        .expect("the settings are read")
        .expect("a stored row");
    assert_eq!(
        stored.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("sk-b3076-database")
    );
    assert_eq!(stored.connection_id.as_deref(), Some("connection-database"));
    assert_eq!(stored.timezone.as_deref(), Some("Europe/Berlin"));
    drop(backend);
    fixture.close().await;
}

#[tokio::test]
async fn delete_settings_reports_whether_the_row_existed() {
    let fixture = Fixture::provision().await;
    let backend = fixture.backend(BTreeMap::new());
    assert!(
        !backend.delete_settings().await.expect("the delete runs"),
        "an absent row is not a delete"
    );
    backend
        .write_settings(settings(
            "sk-b3076-delete",
            "connection-delete",
            "Europe/Lisbon",
        ))
        .await
        .expect("the settings are written");
    assert!(
        backend.delete_settings().await.expect("the delete runs"),
        "a stored row is deleted"
    );
    assert!(
        backend
            .read_settings()
            .await
            .expect("the settings are read")
            .is_none(),
        "the deleted row is gone"
    );
    drop(backend);
    fixture.close().await;
}

#[tokio::test]
async fn export_without_credentials_is_a_missing_configuration() {
    let fixture = Fixture::provision().await;
    let backend = fixture.backend(BTreeMap::new());
    let request = ExportRequest {
        limit: None,
        operation: ExportOperation::ReplaceHourly,
        start_time_utc: None,
        end_time_utc: None,
    };
    let error = backend
        .export(None, request)
        .await
        .expect_err("a missing configuration");
    assert!(
        matches!(error, CloudZeroRunError::Export(_)),
        "the export error keeps its source"
    );
    drop(backend);
    fixture.close().await;
}
