#![cfg(test)]

use std::io::{Result as IoResult, Write};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_db::queues::pod_lock::owner::PodId;
use betterlite_db::queues::pod_lock::{NoPodLockEventSink, PodLockManager};
use betterlite_logging::callback_logger::CallbackLogger as _;
use betterlite_logging::callback_logger::prometheus_jobs::{
    BudgetRefreshTarget, PrometheusJobs as _,
};
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_prometheus::collector_factory::collector::MetricValue;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;
use uuid::Uuid;

use crate::prometheus_hooks::tests::support::{KEY_BUDGET, dec, fixture, series, totals};

const CAPTURE_RATE: &str = "litellm_spend_capture_rate";
const KEY_MAX_BUDGET: &str = "litellm_api_key_max_budget_metric";
const BUDGETED_KEY: &str = r#"INSERT INTO "LiteLLM_VerificationToken" (token, key_alias, spend, max_budget, team_id) VALUES ('hashed-key', 'budgeted', 4, 10, 'team-a');"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    postgres: PostgresFixture,
    store: PostgresStore,
}

impl Database {
    async fn seeded(seed: &str) -> Self {
        let url = Environment::parse_from(["prometheus-jobs-tests"])
            .url
            .filter(|url| !url.is_empty())
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
        let postgres = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .unwrap();
        let manager = Manager::new(postgres.options.url.expose_secret().parse().unwrap(), NoTls);
        let pool = Pool::builder(manager).max_size(4).build().unwrap();
        pool.get().await.unwrap().batch_execute(seed).await.unwrap();
        Self {
            postgres,
            store: PostgresStore { pool: Some(pool) },
        }
    }

    async fn close(self) {
        if let Some(pool) = self.store.pool.as_ref() {
            pool.close();
        }
        yield_now().await;
        self.postgres.close_async().await.unwrap();
    }
}

// the spend writer's manager without Redis, so the refresh runs without taking the lease
fn lockless_manager() -> PodLockManager<RedisLockCache> {
    PodLockManager::new(
        None,
        60_i64,
        Arc::new(NoPodLockEventSink),
        PodId::try_from(Uuid::new_v4()).unwrap(),
    )
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    fn text(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes).unwrap()
    }
}

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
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
        .with_ansi(false)
        .without_time()
        .with_max_level(Level::DEBUG)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}

#[rstest]
#[case::a_rate(Some("0.75"), MetricValue::Finite(Decimal::new(75, 2)))]
#[case::no_rate(None, MetricValue::NotANumber)]
fn prometheus_jobs_set_the_capture_rate_per_provider(
    #[case] rate: Option<&str>,
    #[case] expected: MetricValue,
) {
    let fixture = fixture();
    let jobs = fixture.hooks.prometheus_jobs().unwrap();

    jobs.set_spend_capture_rate("openai", rate.map(dec));

    let written = series(&fixture.registry, CAPTURE_RATE);
    assert_eq!(written.len(), 1);
    assert_eq!(written[0].0, vec!["openai".to_owned()]);
    assert_eq!(written[0].1.total, expected);
}

#[tokio::test]
async fn prometheus_jobs_refresh_sets_a_key_budget_from_the_database() {
    let database = Database::seeded(BUDGETED_KEY).await;
    let stores = RoutedStores::writer_only(Arc::new(database.store.clone()));
    let fixture = fixture();
    let lock = lockless_manager();

    fixture
        .hooks
        .refresh_budget_metrics(BudgetRefreshTarget {
            stores: &stores,
            lock: Some(&lock),
            default_budget_id: None,
        })
        .await;

    assert_eq!(totals(&fixture.registry, KEY_BUDGET), vec![dec("6")]);
    assert_eq!(totals(&fixture.registry, KEY_MAX_BUDGET), vec![dec("10")]);
    database.close().await;
}

// the refresh reads prisma_client.db, so a key only the replica holds sets its gauge until the reader is marked unavailable
#[rstest]
#[case::reader_available(false, vec![dec("6")])]
#[case::reader_unavailable(true, Vec::new())]
#[tokio::test]
async fn prometheus_jobs_refresh_reads_the_replica(
    #[case] unavailable: bool,
    #[case] expected: Vec<Decimal>,
) {
    let writer = Database::seeded("SELECT 1;").await;
    let reader = Database::seeded(BUDGETED_KEY).await;
    let stores = RoutedStores {
        writer: Arc::new(writer.store.clone()),
        reader: Arc::new(reader.store.clone()),
        availability: Arc::new(Availability {
            reader_unavailable: AtomicBool::new(unavailable),
            writer_unavailable: AtomicBool::new(false),
        }),
    };
    let fixture = fixture();
    let lock = lockless_manager();

    fixture
        .hooks
        .refresh_budget_metrics(BudgetRefreshTarget {
            stores: &stores,
            lock: Some(&lock),
            default_budget_id: None,
        })
        .await;

    assert_eq!(totals(&fixture.registry, KEY_BUDGET), expected);
    writer.close().await;
    reader.close().await;
}

#[tokio::test]
async fn prometheus_jobs_refresh_without_a_pool_skips_every_entity() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture();
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore { pool: None }));

    fixture
        .hooks
        .refresh_budget_metrics(BudgetRefreshTarget {
            stores: &stores,
            lock: None,
            default_budget_id: None,
        })
        .await;

    let text = logs.text();
    assert!(
        text.contains("Prometheus: skipping key metrics initialization, DB not initialized"),
        "{text}"
    );
    assert!(
        text.contains(
            "Prometheus: skipping user/team count metrics initialization, DB not initialized"
        ),
        "{text}"
    );
    assert!(!text.contains("Error initializing"), "{text}");
    assert!(totals(&fixture.registry, KEY_BUDGET).is_empty());
}
