use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::budget_reset::BudgetResetSettings as RotationResetSettings;
use betterlite_config::sections::key_rotation::Settings as KeyRotationSettings;
use betterlite_config::sections::settings::{Section, SettingsStore};
use betterlite_config::spend_queue::SpendQueueSettings;
use betterlite_core::api::anthropic_beta_config::matrix::BetaMatrix;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::budget_sweep::phase::ResetPhase;
use betterlite_db::budget_sweep::settings::BudgetResetSettings;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::gateway_request_tracking::GatewayRequestClock;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::NoPodLockEventSink;
use betterlite_db::queues::pod_lock::owner::PodId;
use betterlite_db::redis_spend::events::NoRedisBufferEventSink;
use betterlite_db::reload_schedule::ReloadSchedule;
use betterlite_db::spend_flush::monitor::SpendMonitorSettings;
use betterlite_db::spend_flush::service::{ServiceFuture, SpendLogsService};
use betterlite_db::spend_partitions::catalog::RemainingBudget;
use betterlite_db::spend_partitions::manager::PartitionMaintenanceError;
use betterlite_db::spend_queues::events::NoSpendQueueEventSink;
use betterlite_db::spend_writer::NoSpendWriterFailureSink;
use betterlite_db::spend_writer::settings::SpendWriterSettings;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::table_ops::rows::ConfigParamRow;
use betterlite_logging::alert_dispatch::Alert;
use betterlite_logging::finops::cloudzero::delivery::transport::{
    BillingDropRequest, BillingTransport, Clock as CloudClock,
};
use betterlite_logging::finops::metering::clock::UtcClock;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::reload::ReloadOutcome;
use betterlite_models::savings_pricing::context::ModelIdentity;
use betterlite_models::source::CatalogProvenance;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use betterlite_server::spend::runtime::parts::{SpendRuntimeParts, SpendUsageQueues};
use betterlite_server::spend::runtime::pricing::{PriceFuture, SpendPricingSource};
use betterlite_server::spend::runtime::{SpendRuntime, SpendRuntimeSettings};
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_delete::caller::DeleteCaller;
use betterlite_server_management::key_events::types::RotatedEvent;
use betterlite_server_management::key_management::error::CaughtFailure;
use betterlite_server_management::key_regenerate::ports::Regenerated;
use betterlite_server_management::key_rotation::ports::{
    KeyRegenerator, RotatedHook, RotationClock,
};
use betterlite_server_management::ui_session_cleanup::error::{HookError, SessionDeletionError};
use betterlite_server_management::ui_session_cleanup::ports::{
    CleanupClock, DeletedKeyHook, DeletedKeyHookCall, SessionDeletion, VerificationTokenDeleter,
};
use betterlite_server_ops::periodic_reloads::sources::{
    BetaHeadersSource, BetaMatrixFuture, CostMapFuture, ModelCostMapSource, ReloadSources,
};
use betterlite_server_spend::finops::cloudzero::schedule::lease::UsageExportLease;
use chrono::{DateTime, TimeZone, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use futures_util::future::ready;
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::{Client, NoTls};
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::background_jobs::bodies::error::JobBodyError;
use crate::background_jobs::bodies::ports::{
    DailyTagCommitPort, FallbackMetricPort, ModelAlertPort, PartitionPort, ReloadRowsPort,
    ResetPhasePort, SpendFlushPassPort, SpendLogsPort,
};
use crate::background_jobs::ports::SpendLockManager;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::BoxFuture;

const CIPHER_KEY: &str = "b10291-test-key";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn test_url() -> Option<SecretString> {
    Environment::parse_from(["b10291"])
        .url
        .map(SecretString::from)
}

pub struct Case {
    fixture: PostgresFixture,
    store: Arc<PostgresStore>,
}

impl Case {
    pub async fn new() -> Self {
        let fixture = PostgresFixture::provision_with_statements(
            test_url().as_ref(),
            catalog_statements(&PACKAGED_CATALOGS).unwrap(),
        )
        .resolve()
        .await
        .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let manager = Manager::new(config, NoTls);
        let pool = Pool::builder(manager).max_size(2).build().unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    pub fn handle(&self) -> DatabaseHandle {
        DatabaseHandle {
            store: Arc::clone(&self.store),
            availability: Arc::new(Availability::default()),
        }
    }

    pub async fn close(self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

pub fn handle_without_database() -> DatabaseHandle {
    DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
    }
}

pub fn cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(CIPHER_KEY.to_owned())),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

pub fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap()
}

#[derive(Clone, Copy)]
pub struct FixedClock(pub DateTime<Utc>);

impl FixedClock {
    pub fn at_fixed_now() -> Self {
        Self(fixed_now())
    }
}

impl UtcClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

impl CloudClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

impl GatewayRequestClock for FixedClock {
    fn utc_now(&self) -> DateTime<Utc> {
        self.0
    }
}

impl RotationClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

impl CleanupClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

#[derive(Debug, Clone, Copy)]
pub struct FakeError;

impl fmt::Display for FakeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the fake failed")
    }
}

impl std::error::Error for FakeError {}

#[derive(Clone)]
pub struct FakeTransport;

impl BillingTransport for FakeTransport {
    type Error = FakeError;

    fn post<'request>(
        &'request self,
        _request: &'request BillingDropRequest<'request>,
    ) -> impl std::future::Future<Output = Result<(), FakeError>> + Send + 'request {
        ready(Ok(()))
    }
}

pub struct RecordingLease {
    available: AtomicBool,
    outcome: Option<bool>,
    pub acquired: AtomicUsize,
    pub released: AtomicUsize,
    pub ids: Mutex<Vec<String>>,
}

impl RecordingLease {
    pub fn granting() -> Self {
        Self {
            available: AtomicBool::new(true),
            outcome: Some(true),
            acquired: AtomicUsize::new(0),
            released: AtomicUsize::new(0),
            ids: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl UsageExportLease for RecordingLease {
    fn redis_available(&self) -> bool {
        self.available.load(Ordering::SeqCst)
    }

    async fn acquire_lock(&self, cronjob_id: &str) -> Option<bool> {
        self.acquired.fetch_add(1, Ordering::SeqCst);
        self.ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("acquire:{cronjob_id}"));
        self.outcome
    }

    async fn release_lock(&self, cronjob_id: &str) {
        self.released.fetch_add(1, Ordering::SeqCst);
        self.ids
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("release:{cronjob_id}"));
    }
}

pub struct RecordingLock {
    outcome: Option<bool>,
    pub events: Mutex<Vec<String>>,
}

impl RecordingLock {
    pub fn new(outcome: Option<bool>) -> Arc<Self> {
        Arc::new(Self {
            outcome,
            events: Mutex::new(Vec::new()),
        })
    }

    pub fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl SpendLockManager for RecordingLock {
    async fn acquire_lock(
        &self,
        cronjob_id: &str,
        ttl: Option<i64>,
        allow_reentrant: bool,
    ) -> Option<bool> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("acquire:{cronjob_id}:{ttl:?}:{allow_reentrant}"));
        self.outcome
    }

    async fn release_lock(&self, cronjob_id: &str) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("release:{cronjob_id}"));
    }
}

pub struct RecordingPass {
    pub calls: AtomicUsize,
    pub retries: Mutex<Vec<u32>>,
    fails: bool,
}

impl RecordingPass {
    pub fn succeeding() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            retries: Mutex::new(Vec::new()),
            fails: false,
        })
    }

    pub fn failing() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            retries: Mutex::new(Vec::new()),
            fails: true,
        })
    }

    fn run(&self, retries: u32) -> BoxFuture<'_, Result<(), JobBodyError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.retries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(retries);
        let fails = self.fails;
        Box::pin(async move {
            if fails {
                Err(JobBodyError::Message {
                    message: String::from("the pass failed"),
                })
            } else {
                Ok(())
            }
        })
    }
}

impl SpendFlushPassPort for RecordingPass {
    fn commit_spend_updates(&self, retries: u32) -> BoxFuture<'_, Result<(), JobBodyError>> {
        self.run(retries)
    }
}

impl DailyTagCommitPort for RecordingPass {
    fn commit_daily_tag_spend(&self, retries: u32) -> BoxFuture<'_, Result<(), JobBodyError>> {
        self.run(retries)
    }
}

pub struct RecordingTag {
    pub calls: AtomicUsize,
    pub retries: Mutex<Vec<u32>>,
    cancelled: bool,
}

impl RecordingTag {
    pub fn succeeding() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            retries: Mutex::new(Vec::new()),
            cancelled: false,
        })
    }

    pub fn cancelling() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            retries: Mutex::new(Vec::new()),
            cancelled: true,
        })
    }
}

impl DailyTagCommitPort for RecordingTag {
    fn commit_daily_tag_spend(&self, retries: u32) -> BoxFuture<'_, Result<(), JobBodyError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.retries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(retries);
        let error = if self.cancelled {
            Some(JobBodyError::Cancelled)
        } else {
            None
        };
        Box::pin(async move {
            if let Some(error) = error {
                Err(error)
            } else {
                Ok(())
            }
        })
    }
}

pub struct RecordingLogs {
    pub recover: AtomicUsize,
    pub queued: AtomicI64,
    pub update: AtomicUsize,
    pub run: AtomicUsize,
}

impl RecordingLogs {
    pub fn with_queued(queued: i64) -> Arc<Self> {
        Arc::new(Self {
            recover: AtomicUsize::new(0),
            queued: AtomicI64::new(queued),
            update: AtomicUsize::new(0),
            run: AtomicUsize::new(0),
        })
    }
}

impl SpendLogsPort for RecordingLogs {
    fn recover_parked_logs(&self) -> BoxFuture<'_, usize> {
        self.recover.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { 1_usize })
    }

    fn queued_transactions(&self) -> i64 {
        self.queued.load(Ordering::SeqCst)
    }

    fn update_spend_logs(&self) -> BoxFuture<'_, Result<(), JobBodyError>> {
        self.update.fetch_add(1, Ordering::SeqCst);
        self.queued.store(0, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn run_spend_logs(&self) -> BoxFuture<'_, Result<(), JobBodyError>> {
        self.run.fetch_add(1, Ordering::SeqCst);
        self.queued.store(0, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}

pub struct RecordingPhases {
    pub calls: Mutex<Vec<&'static str>>,
}

impl RecordingPhases {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
        })
    }

    pub fn calls(&self) -> Vec<&'static str> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ResetPhasePort for RecordingPhases {
    fn run(&self, phase: ResetPhase) -> BoxFuture<'_, Result<(), JobBodyError>> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(phase.name());
        Box::pin(async { Ok(()) })
    }
}

pub struct RecordingRows {
    pub schedule_reads: AtomicUsize,
    pub recorded_runs: AtomicUsize,
    pub beta_reads: AtomicUsize,
    pub beta_writes: AtomicUsize,
    pub beta_evicts: AtomicUsize,
    schedule: Option<ReloadSchedule>,
    beta_headers: Option<ConfigParamRow>,
}

impl RecordingRows {
    pub fn empty() -> Arc<Self> {
        Self::with_rows(None, None)
    }

    pub fn with_rows(
        schedule: Option<ReloadSchedule>,
        beta_headers: Option<ConfigParamRow>,
    ) -> Arc<Self> {
        Arc::new(Self {
            schedule_reads: AtomicUsize::new(0),
            recorded_runs: AtomicUsize::new(0),
            beta_reads: AtomicUsize::new(0),
            beta_writes: AtomicUsize::new(0),
            beta_evicts: AtomicUsize::new(0),
            schedule,
            beta_headers,
        })
    }
}

#[async_trait]
impl ReloadRowsPort for RecordingRows {
    async fn read_schedule(&self) -> Result<Option<ReloadSchedule>, JobBodyError> {
        self.schedule_reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.schedule.clone())
    }

    async fn record_run(&self, _ran_at: DateTime<Utc>) -> Result<(), JobBodyError> {
        self.recorded_runs.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn read_beta_headers(&self) -> Result<Option<ConfigParamRow>, JobBodyError> {
        self.beta_reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.beta_headers.clone())
    }

    async fn write_beta_headers(&self, _value: JsonData) -> Result<(), JobBodyError> {
        self.beta_writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn evict_beta_headers(&self) -> Result<(), JobBodyError> {
        self.beta_evicts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

pub struct RecordingMetric {
    pub calls: AtomicUsize,
    fails: bool,
}

impl RecordingMetric {
    pub fn succeeding() -> Arc<Self> {
        Arc::new(Self {
            calls: AtomicUsize::new(0),
            fails: false,
        })
    }
}

#[async_trait]
impl FallbackMetricPort for RecordingMetric {
    async fn fallback_metric(&self) -> Result<String, JobBodyError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fails {
            Err(JobBodyError::Message {
                message: String::from("the metric failed"),
            })
        } else {
            Ok(String::from("fallback total: 3"))
        }
    }
}

pub struct RecordingAlert {
    pub messages: Mutex<Vec<String>>,
}

impl RecordingAlert {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            messages: Mutex::new(Vec::new()),
        })
    }

    pub fn messages(&self) -> Vec<String> {
        self.messages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl ModelAlertPort for RecordingAlert {
    async fn send_alert(&self, alert: Alert<'_>) -> Result<(), JobBodyError> {
        self.messages
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(alert.message.to_owned());
        Ok(())
    }
}

pub struct RecordingPartitions {
    partitioned: bool,
    pub probe_calls: AtomicUsize,
    pub ensure_calls: AtomicUsize,
    pub drop_calls: AtomicUsize,
}

impl RecordingPartitions {
    pub fn new(partitioned: bool) -> Arc<Self> {
        Arc::new(Self {
            partitioned,
            probe_calls: AtomicUsize::new(0),
            ensure_calls: AtomicUsize::new(0),
            drop_calls: AtomicUsize::new(0),
        })
    }
}

impl PartitionPort for RecordingPartitions {
    async fn is_partitioned(&self, _client: &mut Client, _remaining: RemainingBudget<'_>) -> bool {
        self.probe_calls.fetch_add(1, Ordering::SeqCst);
        self.partitioned
    }

    async fn ensure_upcoming(&self, _client: &mut Client, _remaining: RemainingBudget<'_>) {
        self.ensure_calls.fetch_add(1, Ordering::SeqCst);
    }

    async fn drop_expired(
        &self,
        _client: &mut Client,
        _cutoff: DateTime<Utc>,
        _remaining: RemainingBudget<'_>,
    ) -> Result<Vec<String>, PartitionMaintenanceError> {
        self.drop_calls.fetch_add(1, Ordering::SeqCst);
        Ok(Vec::new())
    }
}

pub struct RecordingRegenerator;

#[async_trait]
impl KeyRegenerator for RecordingRegenerator {
    async fn regenerate(
        &self,
        _request: &RegenerateKeyRequest,
        _existing: &LiteLLMVerificationToken,
        _caller: &CreateCaller,
        _changed_by: &str,
    ) -> Result<Regenerated, CaughtFailure> {
        Err(CaughtFailure::Failure {
            class: "Test",
            message: String::from("unexpected regenerator call"),
        })
    }
}

pub struct RecordingRotatedHook;

#[async_trait]
impl RotatedHook for RecordingRotatedHook {
    async fn rotated(
        &self,
        _event: RotatedEvent,
        _caller: &CreateCaller,
        _changed_by: &str,
    ) -> Result<(), CaughtFailure> {
        Err(CaughtFailure::Failure {
            class: "Test",
            message: String::from("unexpected rotated hook call"),
        })
    }
}

pub struct RecordingDeleter;

#[async_trait]
impl VerificationTokenDeleter for RecordingDeleter {
    async fn delete(
        &self,
        _tokens: &[String],
        _caller: &DeleteCaller,
        _litellm_changed_by: Option<&str>,
    ) -> Result<SessionDeletion, SessionDeletionError> {
        Err(SessionDeletionError::Response(
            serde_json::from_str::<u8>("bad").unwrap_err(),
        ))
    }
}

pub struct RecordingDeletedHook;

#[async_trait]
impl DeletedKeyHook for RecordingDeletedHook {
    async fn deleted(&self, _call: DeletedKeyHookCall<'_>) -> Result<(), HookError> {
        Err(HookError {
            message: String::from("unexpected deleted hook call"),
        })
    }
}

pub struct FakeCostMapSource;

impl ModelCostMapSource for FakeCostMapSource {
    fn refetch_cost_map(&self) -> CostMapFuture<'_> {
        Box::pin(std::future::pending::<ReloadOutcome>())
    }
}

pub struct FakeBetaHeadersSource;

impl BetaHeadersSource for FakeBetaHeadersSource {
    fn reload(&self) -> BetaMatrixFuture<'_> {
        Box::pin(std::future::pending::<Arc<BetaMatrix>>())
    }
}

pub fn reload_sources() -> ReloadSources {
    ReloadSources {
        clock: Arc::new(FixedClock::at_fixed_now()),
        cost_map: Arc::new(FakeCostMapSource),
        beta_headers: Arc::new(FakeBetaHeadersSource),
    }
}

pub fn catalog_provenance() -> CatalogProvenance {
    CatalogProvenance::default()
}

pub fn general_settings() -> SettingsStore {
    SettingsStore::from(Section::GeneralSettings)
}

pub fn reset_settings() -> BudgetResetSettings {
    BudgetResetSettings::default()
}

pub fn rotation_settings() -> KeyRotationSettings {
    KeyRotationSettings::default()
}

pub fn rotation_reset_settings() -> RotationResetSettings {
    RotationResetSettings::default()
}

pub struct TestPricing {
    lookup: NoPrices,
    zone: TimeZoneDatabase,
}

pub struct NoPrices;

impl PriceLookup for NoPrices {
    fn effective_model_info(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        None
    }

    fn raw_cost_map_entry(&self, _key: &str) -> Option<PriceRecord> {
        None
    }

    fn effective_priced_model(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        None
    }
}

impl SpendPricingSource for TestPricing {
    fn resolve_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<ModelIdentity> {
        Some(ModelIdentity {
            model: model.to_owned(),
            provider: custom_llm_provider.unwrap_or_default().to_owned(),
        })
    }

    fn deployment_price(&self, _deployment_id: Option<&str>, _model: &str) -> PriceFuture<'_> {
        Box::pin(ready(None::<PricedModel>))
    }

    fn public_lookup(&self) -> &dyn PriceLookup {
        &self.lookup
    }

    fn zone(&self) -> &TimeZoneDatabase {
        &self.zone
    }
}

pub fn runtime_settings(use_redis: bool, disable_spend_logs: Option<bool>) -> SpendRuntimeSettings {
    SpendRuntimeSettings {
        writer: SpendWriterSettings {
            disable_spend_logs,
            ..SpendWriterSettings::default()
        },
        queue: SpendQueueSettings {
            queue_capacity: 1000,
            aggregation_threshold: 800,
            flush_count: 1000,
            default_lock_ttl_seconds: 60,
        },
        monitor: SpendMonitorSettings::DEFAULT,
        log_queue_bytes: 1024,
        accounting_capacity: 4,
        use_redis_transaction_buffer: use_redis,
        dequeue_count: 1,
    }
}

pub fn runtime(use_redis: bool, disable_spend_logs: Option<bool>) -> Arc<SpendRuntime> {
    let parts = SpendRuntimeParts {
        spend_logs: None,
        redis: None,
        pricing: Arc::new(TestPricing {
            lookup: NoPrices,
            zone: TimeZoneDatabase::none(),
        }),
        pod_id: PodId::try_from(Uuid::new_v4()).unwrap(),
        failures: Arc::new(NoSpendWriterFailureSink),
        pod_lock_events: Arc::new(NoPodLockEventSink),
        queue_events: Arc::new(NoSpendQueueEventSink),
        redis_events: Arc::new(NoRedisBufferEventSink),
        usage: SpendUsageQueues::default(),
    };
    SpendRuntime::new(runtime_settings(use_redis, disable_spend_logs), parts).unwrap()
}

pub struct QuietService;

impl SpendLogsService for QuietService {
    type Error = FakeError;

    fn recover_parked_logs(&self) -> ServiceFuture<'_, usize> {
        Box::pin(async { 0_usize })
    }

    fn queued_transactions(&self) -> i64 {
        0
    }

    fn update_spend_logs(&self) -> ServiceFuture<'_, Result<(), FakeError>> {
        Box::pin(async { Ok(()) })
    }

    fn run_spend_logs(&self) -> ServiceFuture<'_, Result<(), FakeError>> {
        Box::pin(async { Ok(()) })
    }
}

pub fn tracker() -> TaskTracker {
    TaskTracker::new()
}
