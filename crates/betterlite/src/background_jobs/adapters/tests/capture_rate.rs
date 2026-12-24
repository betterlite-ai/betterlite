use std::collections::{BTreeMap, VecDeque};
use std::mem::take;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::capture_rate::settings::{
    SpendCaptureProvider, SpendCaptureRateCheckSettings,
};
use betterlite_models::capture_rate::{CHECK_JOB_ID, CHECK_LOCK_TTL_SECONDS};
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_provider::billing::{
    BillingHttpGet, BillingHttpRequest, BillingHttpResponse, BillingTransportError,
};
use betterlite_secret_managers::custom_interface::CustomParams;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::SyncSecretReader;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_server::spend::capture_rate::{CaptureRateAlert, CaptureRatePublisher};
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::{Handle, Runtime};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task::yield_now;
use tokio::time::timeout;
use tokio_postgres::NoTls;

use super::super::capture_rate::{CaptureRate, CaptureRateParts};
use super::super::worker::run_off_runtime;
use super::support::{LockCall, RecordingSpendLock, environment, fixed_clock, lock, utc, workers};
use crate::background_jobs::ports::{CaptureRateJobs, SpendLockManager};
use crate::config_boot::test_support::{capture_logs, secret_lookup};
use crate::job_scheduler::Clock;

const SCHEMA_SQL: &str = r#"
CREATE TABLE "LiteLLM_DailyUserSpend" (
    date TEXT NOT NULL,
    custom_llm_provider TEXT,
    spend DOUBLE PRECISION NOT NULL DEFAULT 0.0
);
"#;

const SEED_ROWS_SQL: &str = r#"
INSERT INTO "LiteLLM_DailyUserSpend" (date, custom_llm_provider, spend) VALUES
    ('2026-11-14', 'openai', 500.0),
    ('2026-11-16', 'openai', 40.0),
    ('2026-11-16', 'text-completion-openai', 5.0),
    ('2026-11-16', 'azure', 100.0);
"#;

const HEALTHY_ROWS_SQL: &str = r#"
INSERT INTO "LiteLLM_DailyUserSpend" (date, custom_llm_provider, spend) VALUES
    ('2026-11-17', 'openai', 95.0);
"#;

const BELOW_THRESHOLD_ALERT: &str = "Spend capture rate for openai is 45.0%, under the 90% threshold: LiteLLM captured $45.00 of the $100.00 openai bill for 2026-11-15 to 2026-11-17. Requests reach openai outside LiteLLM or cost tracking is dropping spend. https://docs.litellm.ai/docs/proxy/spend_capture_rate";

const MISSING_KEY_ALERT: &str = "Spend capture-rate check: OPENAI_ADMIN_KEY is not set, so the openai bill cannot be read. Set it or remove general_settings.spend_capture_rate_check. https://docs.litellm.ai/docs/proxy/spend_capture_rate";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn test_url() -> Option<SecretString> {
    Environment::parse_from(["capture-rate-adapter"])
        .url
        .map(SecretString::from)
}

fn dec(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn midnight(day: &str) -> i64 {
    NaiveDate::parse_from_str(day, "%Y-%m-%d")
        .unwrap()
        .and_time(NaiveTime::MIN)
        .and_utc()
        .timestamp()
}

fn settings(lookback_days: i64) -> SpendCaptureRateCheckSettings {
    SpendCaptureRateCheckSettings {
        providers: vec![SpendCaptureProvider::Openai],
        threshold: dec("0.9"),
        lookback_days,
        openai_project_ids: Vec::new(),
    }
}

fn page(day: &str, amount: &str) -> BillingHttpResponse {
    let body = format!(
        r#"{{"data":[{{"start_time":{},"results":[{{"amount":{{"value":{amount},"currency":"usd"}}}}]}}],"has_more":false}}"#,
        midnight(day)
    );
    BillingHttpResponse {
        status: 200,
        body: body.into_bytes(),
    }
}

struct Database {
    fixture: PostgresFixture,
    store: Arc<PostgresStore>,
}

impl Database {
    async fn new() -> Self {
        let fixture = PostgresFixture::provision_with_statements(
            test_url().as_ref(),
            vec![SCHEMA_SQL.to_owned()],
        )
        .resolve()
        .await
        .unwrap();
        let manager = Manager::new(fixture.options.url.expose_secret().parse().unwrap(), NoTls);
        let pool = Pool::builder(manager).max_size(1).build().unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    async fn seed(&self, sql: &str) {
        let client = self.store.session().await.unwrap();
        client.batch_execute(sql).await.unwrap();
    }

    async fn close(self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

struct FakeHttpGet {
    replies: Mutex<VecDeque<Result<BillingHttpResponse, BillingTransportError>>>,
    requests: Mutex<Vec<BillingHttpRequest>>,
}

impl FakeHttpGet {
    fn new(replies: Vec<Result<BillingHttpResponse, BillingTransportError>>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from(replies)),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn take_requests(&self) -> Vec<BillingHttpRequest> {
        let mut guard = lock(&self.requests);
        take(&mut *guard)
    }
}

#[async_trait]
impl BillingHttpGet for FakeHttpGet {
    async fn get_billing(
        &self,
        request: BillingHttpRequest,
    ) -> Result<BillingHttpResponse, BillingTransportError> {
        lock(&self.requests).push(request);
        let mut replies = lock(&self.replies);
        replies.pop_front().expect("a scripted billing reply")
    }
}

#[derive(Default)]
struct RecordingPublisher {
    published: Mutex<Vec<(SpendCaptureProvider, Option<Decimal>)>>,
}

impl RecordingPublisher {
    fn take(&self) -> Vec<(SpendCaptureProvider, Option<Decimal>)> {
        let mut guard = lock(&self.published);
        take(&mut *guard)
    }
}

impl CaptureRatePublisher for RecordingPublisher {
    fn publish(&self, provider: SpendCaptureProvider, rate: Option<Decimal>) {
        lock(&self.published).push((provider, rate));
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the alert sink is unavailable")]
struct AlertFailed;

#[derive(Default)]
struct RecordingAlert {
    messages: Mutex<Vec<String>>,
    failing: AtomicBool,
}

impl RecordingAlert {
    fn take(&self) -> Vec<String> {
        let mut guard = lock(&self.messages);
        take(&mut *guard)
    }

    fn fail(&self) {
        self.failing.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl CaptureRateAlert for RecordingAlert {
    type Error = AlertFailed;

    async fn alert(&self, message: &str) -> Result<(), AlertFailed> {
        lock(&self.messages).push(message.to_owned());
        if self.failing.load(Ordering::SeqCst) {
            return Err(AlertFailed);
        }
        Ok(())
    }
}

struct CaptureFakes {
    http: Arc<FakeHttpGet>,
    publisher: Arc<RecordingPublisher>,
    alert: Arc<RecordingAlert>,
    lock_port: Arc<RecordingSpendLock>,
}

impl CaptureFakes {
    fn new(
        replies: Vec<Result<BillingHttpResponse, BillingTransportError>>,
        lock_answer: Option<bool>,
    ) -> Self {
        Self {
            http: Arc::new(FakeHttpGet::new(replies)),
            publisher: Arc::new(RecordingPublisher::default()),
            alert: Arc::new(RecordingAlert::default()),
            lock_port: Arc::new(RecordingSpendLock::new(lock_answer)),
        }
    }

    fn port(
        &self,
        store: Arc<PostgresStore>,
        env: Arc<AsyncMutex<BTreeMap<String, String>>>,
        now: &str,
    ) -> CaptureRate<AlertFailed> {
        self.port_with_lookup(
            store,
            env,
            fixed_clock(now),
            SecretLookup::environment_only(),
        )
    }

    fn port_with_lookup(
        &self,
        store: Arc<PostgresStore>,
        env: Arc<AsyncMutex<BTreeMap<String, String>>>,
        clock: Arc<dyn Clock>,
        secrets: SecretLookup,
    ) -> CaptureRate<AlertFailed> {
        let http_get: Arc<dyn BillingHttpGet> = Arc::<FakeHttpGet>::clone(&self.http);
        let publisher: Arc<dyn CaptureRatePublisher> =
            Arc::<RecordingPublisher>::clone(&self.publisher);
        let alert: Arc<dyn CaptureRateAlert<Error = AlertFailed>> =
            Arc::<RecordingAlert>::clone(&self.alert);
        CaptureRate::new(CaptureRateParts {
            store,
            secrets,
            environment: env,
            workers: workers(),
            http_get,
            publisher,
            alert,
            clock,
        })
    }

    fn lock_manager(&self) -> Arc<dyn SpendLockManager> {
        Arc::<RecordingSpendLock>::clone(&self.lock_port)
    }
}

fn alert_window_call() -> LockCall {
    LockCall {
        job_id: String::from(CHECK_JOB_ID),
        ttl: Some(CHECK_LOCK_TTL_SECONDS),
        allow_reentrant: true,
    }
}

#[tokio::test]
async fn capture_rate_reads_seeded_spend_rows() {
    let database = Database::new().await;
    database.seed(SEED_ROWS_SQL).await;
    let fakes = CaptureFakes::new(vec![Ok(page("2026-11-16", "100"))], Some(true));
    let capture = fakes.port(
        Arc::clone(&database.store),
        environment(Some("sk-admin")),
        "2026-11-18T12:00:00Z",
    );
    CaptureRateJobs::run(&capture, Some(settings(3)), fakes.lock_manager()).await;
    assert_eq!(
        fakes.publisher.take(),
        vec![(SpendCaptureProvider::Openai, Some(dec("0.45")))]
    );
    assert_eq!(
        fakes.alert.take(),
        vec![String::from(BELOW_THRESHOLD_ALERT)]
    );
    assert_eq!(fakes.lock_port.calls(), vec![alert_window_call()]);
    database.close().await;
}

#[tokio::test]
async fn absent_settings_clear_the_gauge_for_every_provider() {
    let store = Arc::new(PostgresStore { pool: None });
    let fakes = CaptureFakes::new(Vec::new(), Some(true));
    let capture = fakes.port(store, environment(None), "2026-11-18T12:00:00Z");
    CaptureRateJobs::run(&capture, None, fakes.lock_manager()).await;
    assert_eq!(
        fakes.publisher.take(),
        vec![(SpendCaptureProvider::Openai, None)]
    );
    assert!(fakes.http.take_requests().is_empty());
    assert!(fakes.alert.take().is_empty());
    assert!(fakes.lock_port.calls().is_empty());
}

#[tokio::test]
async fn a_healthy_capture_rate_publishes_without_alerting_or_locking() {
    let database = Database::new().await;
    database.seed(HEALTHY_ROWS_SQL).await;
    let fakes = CaptureFakes::new(vec![Ok(page("2026-11-17", "100"))], Some(true));
    let capture = fakes.port(
        Arc::clone(&database.store),
        environment(Some("sk-admin")),
        "2026-11-18T12:00:00Z",
    );
    CaptureRateJobs::run(&capture, Some(settings(1)), fakes.lock_manager()).await;
    assert_eq!(
        fakes.publisher.take(),
        vec![(SpendCaptureProvider::Openai, Some(dec("0.95")))]
    );
    assert!(fakes.alert.take().is_empty());
    assert!(fakes.lock_port.calls().is_empty());
    let requests = fakes.http.take_requests();
    assert_eq!(requests.len(), 1);
    let query = &requests[0].query;
    assert!(query.iter().any(|(name, value)| {
        name.as_str() == "start_time" && *value == midnight("2026-11-17").to_string()
    }));
    assert!(query.iter().any(|(name, value)| {
        name.as_str() == "end_time" && *value == midnight("2026-11-18").to_string()
    }));
    let authorization = requests[0]
        .headers
        .get("authorization")
        .expect("the billing request carries the admin key");
    assert_eq!(
        authorization
            .to_str()
            .expect("the test authorization header is ASCII"),
        "Bearer sk-admin"
    );
    database.close().await;
}

#[tokio::test]
async fn a_held_alert_window_publishes_without_alerting() {
    let database = Database::new().await;
    database.seed(SEED_ROWS_SQL).await;
    let fakes = CaptureFakes::new(vec![Ok(page("2026-11-16", "100"))], Some(false));
    let capture = fakes.port(
        Arc::clone(&database.store),
        environment(Some("sk-admin")),
        "2026-11-18T12:00:00Z",
    );
    CaptureRateJobs::run(&capture, Some(settings(3)), fakes.lock_manager()).await;
    assert_eq!(
        fakes.publisher.take(),
        vec![(SpendCaptureProvider::Openai, Some(dec("0.45")))]
    );
    assert!(fakes.alert.take().is_empty());
    assert_eq!(fakes.lock_port.calls(), vec![alert_window_call()]);
    database.close().await;
}

#[tokio::test]
async fn an_unclaimed_alert_window_still_alerts() {
    let database = Database::new().await;
    database.seed(SEED_ROWS_SQL).await;
    let fakes = CaptureFakes::new(vec![Ok(page("2026-11-16", "100"))], None);
    let capture = fakes.port(
        Arc::clone(&database.store),
        environment(Some("sk-admin")),
        "2026-11-18T12:00:00Z",
    );
    CaptureRateJobs::run(&capture, Some(settings(3)), fakes.lock_manager()).await;
    assert_eq!(
        fakes.publisher.take(),
        vec![(SpendCaptureProvider::Openai, Some(dec("0.45")))]
    );
    assert_eq!(
        fakes.alert.take(),
        vec![String::from(BELOW_THRESHOLD_ALERT)]
    );
    assert_eq!(fakes.lock_port.calls(), vec![alert_window_call()]);
    database.close().await;
}

#[tokio::test]
async fn a_missing_credential_publishes_none_and_alerts_without_calling_billing() {
    let store = Arc::new(PostgresStore { pool: None });
    let fakes = CaptureFakes::new(Vec::new(), Some(true));
    let capture = fakes.port(store, environment(None), "2026-11-18T12:00:00Z");
    CaptureRateJobs::run(&capture, Some(settings(3)), fakes.lock_manager()).await;
    assert_eq!(
        fakes.publisher.take(),
        vec![(SpendCaptureProvider::Openai, None)]
    );
    assert_eq!(fakes.alert.take(), vec![String::from(MISSING_KEY_ALERT)]);
    assert!(fakes.http.take_requests().is_empty());
    assert_eq!(fakes.lock_port.calls(), vec![alert_window_call()]);
}

#[tokio::test]
async fn an_invalid_lookback_logs_and_publishes_nothing() {
    let (logs, _guard) = capture_logs();
    let store = Arc::new(PostgresStore { pool: None });
    let fakes = CaptureFakes::new(Vec::new(), Some(true));
    let capture = fakes.port(store, environment(Some("sk-admin")), "2026-11-18T12:00:00Z");
    CaptureRateJobs::run(&capture, Some(settings(0)), fakes.lock_manager()).await;
    assert!(logs.contents().contains(
        "spend capture rate check failed: the capture-rate lookback must be at least one day"
    ));
    assert!(fakes.publisher.take().is_empty());
    assert!(fakes.alert.take().is_empty());
    assert!(fakes.http.take_requests().is_empty());
    assert!(fakes.lock_port.calls().is_empty());
}

#[tokio::test]
async fn an_alert_failure_is_logged_as_a_failed_check() {
    let (logs, _guard) = capture_logs();
    let database = Database::new().await;
    database.seed(SEED_ROWS_SQL).await;
    let fakes = CaptureFakes::new(vec![Ok(page("2026-11-16", "100"))], Some(true));
    fakes.alert.fail();
    let capture = fakes.port(
        Arc::clone(&database.store),
        environment(Some("sk-admin")),
        "2026-11-18T12:00:00Z",
    );
    CaptureRateJobs::run(&capture, Some(settings(3)), fakes.lock_manager()).await;
    assert!(
        logs.contents()
            .contains("spend capture rate check failed: the capture-rate alert could not be sent")
    );
    assert_eq!(
        fakes.publisher.take(),
        vec![(SpendCaptureProvider::Openai, Some(dec("0.45")))]
    );
    assert_eq!(
        fakes.alert.take(),
        vec![String::from(BELOW_THRESHOLD_ALERT)]
    );
    database.close().await;
}

struct RuntimeProbe {
    inside_runtime: AtomicBool,
    reads: Mutex<Vec<String>>,
}

impl Clock for RuntimeProbe {
    fn now(&self) -> DateTime<Utc> {
        if lock(&self.reads).is_empty() {
            utc("2026-11-18T23:59:59Z")
        } else {
            utc("2026-11-19T00:00:01Z")
        }
    }
}

impl SyncSecretReader for RuntimeProbe {
    fn sync_read_secret(&self, secret_name: &str) -> Option<SecretString> {
        if Handle::try_current().is_ok() {
            self.inside_runtime.store(true, Ordering::SeqCst);
        }
        lock(&self.reads).push(secret_name.to_owned());
        Some(SecretString::from("sk-admin"))
    }
}

fn vault_manager(probe: Arc<RuntimeProbe>) -> ManagerState {
    let reader: Arc<dyn SyncSecretReader> = probe;
    ManagerState {
        client: SecretManagerClient::Vault(reader),
        settings: Some(SecretManagerSettings {
            primary_secret_name: None,
            optional_params: CustomParams::new(),
        }),
        system: Some(KeyManagementSystem::HashicorpVault),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    }
}

#[tokio::test]
async fn a_cold_secret_manager_key_is_read_outside_the_tokio_runtime() {
    let database = Database::new().await;
    database.seed(SEED_ROWS_SQL).await;
    let probe = Arc::new(RuntimeProbe {
        inside_runtime: AtomicBool::new(false),
        reads: Mutex::new(Vec::new()),
    });
    let manager = vault_manager(Arc::clone(&probe));
    let fakes = CaptureFakes::new(vec![Ok(page("2026-11-16", "100"))], Some(true));
    let capture = fakes.port_with_lookup(
        Arc::clone(&database.store),
        environment(None),
        Arc::<RuntimeProbe>::clone(&probe),
        secret_lookup(Some(manager)),
    );
    CaptureRateJobs::run(&capture, Some(settings(3)), fakes.lock_manager()).await;
    assert!(!probe.inside_runtime.load(Ordering::SeqCst));
    assert_eq!(probe.now(), utc("2026-11-19T00:00:01Z"));
    let requests = fakes.http.take_requests();
    assert!(requests[0].query.iter().any(|(name, value)| {
        name.as_str() == "end_time" && *value == midnight("2026-11-18").to_string()
    }));
    assert_eq!(
        lock(&probe.reads).clone(),
        vec![String::from("OPENAI_ADMIN_KEY")]
    );
    assert_eq!(
        fakes.publisher.take(),
        vec![(SpendCaptureProvider::Openai, Some(dec("0.45")))]
    );
    assert_eq!(
        fakes.alert.take(),
        vec![String::from(BELOW_THRESHOLD_ALERT)]
    );
    database.close().await;
}

#[tokio::test]
async fn a_running_worker_is_joined_by_shared_shutdown() {
    let workers = workers();
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let first_workers = Arc::clone(&workers);
    let first = async move {
        run_off_runtime(&first_workers, move || {
            let _sent = started_tx.send(());
            let _released = release_rx.blocking_recv();
            1_u32
        })
        .await
    };
    let second_workers = Arc::clone(&workers);
    let second = async move {
        let _started = started_rx.await;
        let finished = run_off_runtime(&second_workers, || 2_u32).await;
        assert_eq!(finished.expect("the second worker finishes"), 2_u32);
        let waiting = timeout(Duration::from_millis(10), second_workers.shutdown()).await;
        assert!(
            waiting.is_err(),
            "shared shutdown must wait for the blocked worker"
        );
        let _released = release_tx.send(());
        second_workers
            .shutdown()
            .await
            .expect("the shared worker drain completes");
    };
    let joined = tokio::join!(first, second);
    assert_eq!(joined.0.expect("the first worker finishes"), 1_u32);
}

#[test]
fn shutdown_cannot_miss_a_worker_during_registration() {
    let runtime = Runtime::new().unwrap();
    let workers = workers();
    let (started, observed) = sync_channel(1);
    let (release, released) = sync_channel::<()>(1);
    let wait = Duration::from_secs(5);
    thread::scope(|scope| {
        let held = lock(&workers.live);
        let task = scope.spawn(|| {
            runtime.block_on(run_off_runtime(&workers, move || {
                started.send(()).unwrap();
                released.recv_timeout(wait).unwrap();
            }))
        });
        let early = observed.recv_timeout(Duration::from_millis(100));
        drop(held);
        assert_eq!(early, Err(RecvTimeoutError::Timeout));
        observed.recv_timeout(wait).unwrap();
        runtime.block_on(async {
            let draining = timeout(Duration::from_millis(50), workers.shutdown()).await;
            draining.unwrap_err();
            release.send(()).unwrap();
            timeout(wait, workers.shutdown()).await.unwrap().unwrap();
        });
        task.join().unwrap().unwrap();
    });
}
