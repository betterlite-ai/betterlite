use std::io::{Result as IoResult, Write};
use std::sync::Arc;
use std::sync::{Mutex, PoisonError};

use betterlite_db::db_lifecycle::read_only::ReconnectControl;
use betterlite_db::db_lifecycle::{HealthFailure, HealthFailureReporter, ProxyStateSink};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use super::{LoggingReporter, PostgresReconnect};
use crate::proxy_state::{ProxyState, ProxyStateVariable};

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.clone()).unwrap()
    }
}

impl Write for LogBuffer {
    fn write(&mut self, bytes: &[u8]) -> IoResult<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_max_level(Level::TRACE)
        .without_time()
        .with_ansi(false)
        .finish();
    let guard = set_default(subscriber);
    (buffer, guard)
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn configured_url() -> Option<SecretString> {
    Environment::parse_from(["reconnect-tests"])
        .url
        .map(SecretString::from)
}

#[tokio::test]
async fn reconnect_and_force_recreate_succeed_with_a_writable_database() {
    let configured = configured_url();
    let mut provision = PostgresFixture::provision_with_statements(configured.as_ref(), Vec::new());
    let fixture = provision.resolve().await.unwrap();
    let config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(1)
        .build()
        .unwrap();
    let reconnect = PostgresReconnect {
        store: Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        }),
    };

    assert!(reconnect.reconnect("probe", None).await);
    assert!(reconnect.force_recreate("probe", None).await);

    drop(reconnect);
    pool.close();
    yield_now().await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn logging_reporter_emits_health_failure() {
    let (logs, _guard) = capture_logs();
    LoggingReporter
        .report(HealthFailure {
            message: String::from("database probe failed"),
        })
        .await;

    assert!(
        logs.contents()
            .contains("LiteLLM Prisma Client Exception: database probe failed")
    );
}

#[test]
fn proxy_state_sink_publishes_spend_row_count() {
    let state = ProxyState::default();
    state.set_spend_logs_row_count(42);

    assert_eq!(
        state.get_proxy_state_variable(ProxyStateVariable::SpendLogsRowCount),
        42
    );
}
