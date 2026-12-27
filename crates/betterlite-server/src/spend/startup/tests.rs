#![cfg(test)]

use std::array;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::reservation_settlement::adjust::AdjustmentMode;
use betterlite_auth::reservation_settlement::counters::ScopeHold;
use betterlite_auth::reservation_settlement::error::SettlementError;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::reservation_settlement::reconcile::ReservationFinality;
use betterlite_auth::spend_increments::SpendIncrementInput;
use betterlite_auth::spend_increments::error::SpendIncrementError;
use betterlite_cache::configuration::cache::Cache;
use betterlite_config::collector::TracebackPolicy;
use betterlite_config::sections::settings::{DbRow, JsonValue};
use betterlite_config::spend_storage::{ENV_STORE_PROMPTS, SpendUpdates};
use betterlite_config::types::Config;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::shadow_tables::rows::{
    AttemptOutcome, FunnelCounters, FunnelStage, ShadowAttemptRow, ShadowTables as _,
};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::collector_producer::PublishOutcome;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::spend_sanitize::SpendSanitizePolicy;
use betterlite_models::decisions::Json;
use betterlite_redis::request_batch::batches::RequestRedisBatches;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::SyncSecretReader;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_server_inference::shadow_calls::{ShadowRouter, ShadowRouterProvider};
use betterlite_server_inference::shadow_eval_job_loading::attempt::SpendCounter as _;
use betterlite_server_inference::shadow_eval_logger::logger::SHADOW_EVAL_CALLBACK_NAME;
use betterlite_server_inference::shadow_eval_logger::traits::{
    ShadowEvaluation, ShadowEvaluationCall, ShadowRouterAliases,
};
use betterlite_server_inference::shadow_evaluation::pipeline::{
    FunnelRecorder, JobSpendReader as _,
};
use chrono::{DateTime, Utc};
use futures_util::FutureExt as _;
use futures_util::future::join_all;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, resume, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::shadow::{
    ShadowRead, ShadowReadFuture, ShadowSpend, ShadowSpendCounter, ShadowSpendReader, ShadowWrite,
    ShadowWriteFuture, StoreShadowTables,
};
use super::{ShadowEvalStartup, SpendSettings, SpendStartup, SpendTrackerParts, start};
use crate::alerting::budget_alerts::CustomerSpend;
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::success_logging::tests::recording::record_successes;
use crate::app::inference::success_logging::{SuccessExit, chat_reply};
use crate::app::spend::policy::event_policy;
use crate::judge_targets::router::JudgeRouter;
use crate::routes::tests::{empty_config, state_for};
use crate::spend::callbacks::logger::CALLBACK_NAME;
use crate::spend::callbacks::ports::{
    CallbackAlerts, CallbackCounters, CallbackSpend, CallbackSpendWrite, EventPolicy,
};
use crate::spend::capture_rate::credentials::BillingCredentials;
use crate::spend::estimates::ports::SystemClock;
use crate::spend::settlement::ports::{CounterBatchScope, ReservationSettlement};
use crate::spend_cache_update::SpendCacheUpdateError;
use crate::spend_cache_update::cache::{ArmedSpendRead, SpendCache};
use crate::state::ServerState;
use crate::state::shared::Shared;

// Seed the offline server's live settings before registering callbacks.
pub(crate) fn seed_storage(shared: &Shared, config: &Config) {
    shared
        .live_secrets
        .environment
        .try_lock()
        .unwrap()
        .clone_from(&shared.environment);
    if config.sections.spend_storage.store_prompts_in_spend_logs {
        let mut live = shared.config_sync.live_config.try_lock().unwrap();
        live.general_settings.load_yaml(BTreeMap::from([(
            "store_prompts_in_spend_logs".to_owned(),
            JsonValue::Bool(true),
        )]));
    }
}

pub(crate) fn install_vault(shared: &Shared, reader: Arc<dyn SyncSecretReader>) {
    let manager = ManagerState {
        client: SecretManagerClient::Vault(reader),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::HashicorpVault),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    };
    *shared.live_secrets.lookup.manager.write().unwrap() = Some(Arc::new(manager));
}

pub(crate) struct ColdVault {
    pub name: &'static str,
    pub value: Option<&'static str>,
}

impl SyncSecretReader for ColdVault {
    fn sync_read_secret(&self, name: &str) -> Option<SecretString> {
        assert_eq!(name, self.name);
        Handle::try_current().unwrap_err();
        self.value.map(SecretString::from)
    }
}

struct WaitingVault {
    name: &'static str,
    started: Notify,
    release: Mutex<Option<oneshot::Receiver<()>>>,
}

impl SyncSecretReader for WaitingVault {
    fn sync_read_secret(&self, name: &str) -> Option<SecretString> {
        assert_eq!(name, self.name);
        self.started.notify_one();
        let mut gate = self.release.lock().unwrap();
        if let Some(receiver) = gate.take() {
            let _released = receiver.blocking_recv();
        }
        drop(gate);
        Some(SecretString::from("true"))
    }
}

fn waiting_vault(shared: &Shared, name: &'static str) -> (Arc<WaitingVault>, oneshot::Sender<()>) {
    let (release, receiver) = oneshot::channel();
    let reader = Arc::new(WaitingVault {
        name,
        started: Notify::new(),
        release: Mutex::new(Some(receiver)),
    });
    install_vault(shared, Arc::<WaitingVault>::clone(&reader));
    (reader, release)
}

pub(crate) async fn cancel_lookup(shared: &Shared, credentials: Arc<dyn BillingCredentials>) {
    let runtime = shared.spend_runtime.get().unwrap();
    let (reader, release) = waiting_vault(shared, "OPENAI_ADMIN_KEY");
    let accounting = runtime.tasks.len();
    let mut requests = JoinSet::new();
    let request = requests.spawn(async move { credentials.resolve().await });
    timeout(Duration::from_secs(5), reader.started.notified())
        .await
        .unwrap();
    request.abort();
    assert!(
        requests
            .join_next()
            .await
            .unwrap()
            .unwrap_err()
            .is_cancelled()
    );
    assert!(runtime.tasks.len() > accounting);
    runtime.sender.lock().unwrap().take();
    runtime.shutdown_signal.cancel();
    runtime.tasks.close();
    assert!(runtime.tasks.wait().now_or_never().is_none());
    release.send(()).unwrap();
    runtime.tasks.wait().await;
}

struct PolicyProbe {
    policy: Arc<dyn EventPolicy>,
    observed: mpsc::Sender<bool>,
}

#[async_trait]
impl CallbackLogger for PolicyProbe {
    fn callback_name(&self) -> &'static str {
        "spend_policy_probe"
    }

    async fn async_log_success_event(&self, _event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let (policy, _) = self.policy.snapshot().await;
        self.observed.try_send(policy.store_bodies).unwrap();
        Ok(())
    }
}

pub(crate) async fn dispatch_prompt() -> bool {
    let state = state_for(&empty_config());
    let tasks = TaskTracker::new();
    let (observed, mut results) = mpsc::channel(1);
    let probe = Arc::new(PolicyProbe {
        policy: event_policy(&state, &tasks),
        observed,
    });
    record_successes(&state, &probe);
    let exit = SuccessExit::for_server(&state).unwrap();
    PromptSource::Managed.change(&state.shared, true).await;
    let call = logging(0.0);
    let answered = DateTime::parse_from_rfc3339("2026-01-01T00:00:02Z").unwrap();
    let body = br#"{"id":"c1","object":"chat.completion","created":7,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#;
    exit.log_full_reply(&call.state, chat_reply(body, answered).unwrap());
    state.shared.shutdown.start_shutdown();
    exit.tracker.close();
    if timeout(Duration::from_secs(8), exit.tracker.wait())
        .await
        .is_err()
    {
        return false;
    }
    tasks.close();
    tasks.wait().await;
    results.try_recv().unwrap()
}

pub(crate) async fn stalled_prompts(state: &ServerState) {
    let tasks = TaskTracker::new();
    let policy = event_policy(state, &tasks);
    let (reader, release) = waiting_vault(&state.shared, ENV_STORE_PROMPTS);
    let reads = array::from_fn::<_, 4, _>(|_| policy.snapshot());
    let limit = Duration::from_secs(6);
    let first = Instant::now();
    let denied = timeout(limit, join_all(reads)).await.unwrap();
    assert!(first.elapsed() >= Duration::from_secs(5));
    assert!(denied.iter().all(|(settings, _)| !settings.store_bodies));
    assert_eq!(tasks.len(), 4);
    let next = Instant::now();
    let (settings, _) = timeout(limit, policy.snapshot()).await.unwrap();
    assert!(!settings.store_bodies);
    assert!(next.elapsed() >= Duration::from_secs(5));
    assert_eq!(tasks.len(), 4);
    tasks.close();
    assert!(tasks.wait().now_or_never().is_none());
    resume();
    timeout(limit, reader.started.notified()).await.unwrap();
    release.send(()).unwrap();
    timeout(limit, tasks.wait()).await.unwrap();
    tasks.reopen();
    let (restored, _) = timeout(limit, policy.snapshot()).await.unwrap();
    assert!(restored.store_bodies);
    tasks.close();
    timeout(limit, tasks.wait()).await.unwrap();
}

pub(crate) enum PromptSource {
    Environment,
    Database,
    Managed,
    MissingSecret,
    Yaml,
}

impl PromptSource {
    pub(crate) async fn change(&self, shared: &Shared, enabled: bool) {
        match self {
            Self::Database | Self::Yaml => {
                let key = "store_prompts_in_spend_logs".to_owned();
                let mut live = shared.config_sync.live_config.lock().await;
                let database = if matches!(self, Self::Yaml) {
                    let text = if enabled { "TRUE" } else { " true " };
                    live.general_settings.load_yaml(BTreeMap::from([(
                        key.clone(),
                        JsonValue::String(text.to_owned()),
                    )]));
                    !enabled
                } else {
                    enabled
                };
                live.general_settings.apply_db_row(
                    DbRow::GeneralSettings,
                    BTreeMap::from([(key, JsonValue::Bool(database))]),
                );
            }
            Self::Environment | Self::Managed | Self::MissingSecret => {
                self.change_secret(shared, enabled).await;
            }
        }
    }

    async fn change_secret(&self, shared: &Shared, enabled: bool) {
        let managed = matches!(self, Self::Managed);
        let fallback = if managed { !enabled } else { enabled };
        shared
            .live_secrets
            .environment
            .lock()
            .await
            .insert(ENV_STORE_PROMPTS.to_owned(), fallback.to_string());
        if !matches!(self, Self::Environment) {
            let text = if enabled { "true" } else { "false" };
            install_vault(
                shared,
                Arc::new(ColdVault {
                    name: ENV_STORE_PROMPTS,
                    value: managed.then_some(text),
                }),
            );
        }
    }
}

#[async_trait]
impl EventPolicy for SpendSanitizePolicy {
    async fn snapshot(&self) -> (SpendSanitizePolicy, Option<Arc<Cache>>) {
        (*self, None)
    }
}

struct FakeWrite;

#[async_trait]
impl CallbackSpendWrite for FakeWrite {
    async fn write(&self, _spend: &CallbackSpend<'_>) -> bool {
        true
    }
}

struct FakeCounters;

impl CallbackCounters for FakeCounters {
    fn increment<'call>(
        &'call self,
        _input: &'call SpendIncrementInput<'call>,
    ) -> Pin<Box<dyn Future<Output = Result<(), SpendIncrementError>> + Send + 'call>> {
        Box::pin(async { Ok(()) })
    }
}

struct FakeCache;

#[async_trait]
impl SpendCache for FakeCache {
    fn management_ttl(&self) -> f64 {
        60.0
    }

    fn declare(
        &self,
        _keys: &[String],
        _batches: &RequestRedisBatches,
    ) -> Result<Option<ArmedSpendRead>, SpendCacheUpdateError> {
        Ok(None)
    }

    async fn read(
        &self,
        keys: &[String],
        _local_only: bool,
    ) -> Result<Vec<Option<Json>>, SpendCacheUpdateError> {
        Ok(vec![None; keys.len()])
    }

    async fn resolve(
        &self,
        _armed: ArmedSpendRead,
    ) -> Result<Vec<Option<Json>>, SpendCacheUpdateError> {
        Ok(Vec::new())
    }

    async fn cached_key(&self, _key: &str) -> Option<Json> {
        None
    }

    async fn write(&self, _entries: &[(String, Json)], _ttl: f64, _local_only: bool) {}
}

struct Hold;

impl ScopeHold for Hold {}

struct FakeBatch;

impl CounterBatchScope for FakeBatch {
    fn open(&self, _counter_keys: &BTreeSet<String>) -> Box<dyn ScopeHold + Send + '_> {
        Box::new(Hold)
    }
}

struct FakeAlerts;

#[async_trait]
impl CallbackAlerts for FakeAlerts {
    async fn customer_spend(&self, _spend: CustomerSpend<'_>) {}

    async fn failed_tracking(&self, _error_message: &str, _failing_model: &str) {}
}

struct FakeSettlement;

#[async_trait]
impl ReservationSettlement for FakeSettlement {
    async fn reconcile(
        &self,
        _reservation: &ReservationHandle,
        _actual_cost: Decimal,
        _finality: ReservationFinality,
        _mode: AdjustmentMode,
    ) -> Result<(), SettlementError> {
        Ok(())
    }

    async fn release(&self, _reservation: &ReservationHandle) -> Result<(), SettlementError> {
        Ok(())
    }

    async fn invalidate(&self, _reservation: &ReservationHandle) -> Result<(), SettlementError> {
        Ok(())
    }
}

fn shadow_spend() -> ShadowSpend {
    ShadowSpend {
        read_spend: Arc::new(
            |_key: String, fallback: Decimal, _max: Decimal| -> ShadowReadFuture {
                Box::pin(async move { Ok(fallback) })
            },
        ),
        write_spend: Arc::new(|_key: String, _cost: Decimal| -> ShadowWriteFuture {
            Box::pin(async { Ok(()) })
        }),
    }
}

struct NoShadowRouter;

impl ShadowRouterProvider for NoShadowRouter {
    fn shadow_router(&self) -> Option<Arc<dyn ShadowRouter>> {
        None
    }

    fn judge_router(&self) -> Option<Arc<dyn JudgeRouter>> {
        None
    }
}

impl ShadowRouterAliases for NoShadowRouter {
    fn model_group_aliases(&self) -> BTreeMap<String, String> {
        BTreeMap::new()
    }
}

struct NoFunnel;

impl FunnelRecorder for NoFunnel {
    fn record(&self, _job_id: &str, _stage: FunnelStage) {}
}

struct NoEvaluation;

#[async_trait]
impl ShadowEvaluation for NoEvaluation {
    async fn evaluate(&self, _call: ShadowEvaluationCall) {}
}

fn shadow_eval() -> ShadowEvalStartup {
    ShadowEvalStartup {
        router: Arc::new(NoShadowRouter),
        funnel: Arc::new(NoFunnel),
        evaluation: Arc::new(NoEvaluation),
    }
}

fn parts() -> SpendTrackerParts {
    SpendTrackerParts {
        write: Arc::new(FakeWrite),
        counters: Arc::new(FakeCounters),
        cache: Arc::new(FakeCache),
        batch: Arc::new(FakeBatch),
        updates: None,
        alerts: Arc::new(FakeAlerts),
        identity: None,
        deployments: Arc::new(|| None),
    }
}

fn database() -> Arc<PostgresStore> {
    Arc::new(PostgresStore { pool: None })
}

fn environment() -> BTreeMap<String, String> {
    BTreeMap::new()
}

fn names(registry: &CallbackRegistry, list: CallbackList) -> Vec<String> {
    registry
        .list_identities(list)
        .iter()
        .map(|identity| identity.class_name.clone())
        .collect()
}

struct Harness {
    registry: CallbackRegistry,
    tasks: TaskTracker,
}

fn harness() -> Harness {
    Harness {
        registry: CallbackRegistry::new(10),
        tasks: TaskTracker::new(),
    }
}

async fn run(
    harness: &mut Harness,
    database: Option<Arc<PostgresStore>>,
    parts: Option<SpendTrackerParts>,
    environment: &BTreeMap<String, String>,
) -> Option<super::SpendProducerHandle> {
    run_with_shadow(harness, database, parts, environment, None).await
}

async fn run_with_shadow(
    harness: &mut Harness,
    database: Option<Arc<PostgresStore>>,
    parts: Option<SpendTrackerParts>,
    environment: &BTreeMap<String, String>,
    shadow_eval: Option<ShadowEvalStartup>,
) -> Option<super::SpendProducerHandle> {
    let (_, tracebacks) = watch::channel(TracebackPolicy::default());
    start(SpendStartup {
        database,
        settlement: Arc::new(FakeSettlement),
        shadow_spend: shadow_spend(),
        shadow_eval,
        parts,
        picker: SpendSettings {
            registry: &mut harness.registry,
            environment,
            spend_updates: SpendUpdates::Allowed,
            policy: Arc::new(SpendSanitizePolicy {
                store_bodies: false,
                max_string_length: 1024,
            }),
            end_user: EndUserCostTrackingSettings::default(),
            tasks: harness.tasks.clone(),
            clock: Arc::new(SystemClock),
            tracebacks,
        },
    })
    .await
}

async fn finish(harness: Harness) {
    harness.tasks.close();
    harness.tasks.wait().await;
}

#[tokio::test]
async fn without_a_database_nothing_registers() {
    let mut harness = harness();
    let handle = run(&mut harness, None, Some(parts()), &environment()).await;
    assert!(handle.is_none());
    assert!(names(&harness.registry, CallbackList::Callbacks).is_empty());
    assert!(names(&harness.registry, CallbackList::Success).is_empty());
    finish(harness).await;
}

#[tokio::test]
async fn without_parts_nothing_registers() {
    let mut harness = harness();
    let handle = run(&mut harness, Some(database()), None, &environment()).await;
    assert!(handle.is_none());
    assert!(names(&harness.registry, CallbackList::Callbacks).is_empty());
    assert!(names(&harness.registry, CallbackList::Success).is_empty());
    finish(harness).await;
}

#[tokio::test]
async fn with_parts_the_logger_registers_in_the_callback_and_success_lists_once() {
    let mut harness = harness();
    let handle = run(
        &mut harness,
        Some(database()),
        Some(parts()),
        &environment(),
    )
    .await;
    assert!(handle.is_none());
    assert_eq!(
        names(&harness.registry, CallbackList::Callbacks),
        vec![CALLBACK_NAME.to_owned()]
    );
    assert_eq!(
        names(&harness.registry, CallbackList::Success),
        vec![CALLBACK_NAME.to_owned()]
    );
    finish(harness).await;
}

#[tokio::test]
async fn an_enabled_collector_returns_a_handle_that_drains_and_keeps_the_registration() {
    let mut harness = harness();
    let mut environment = BTreeMap::new();
    environment.insert("LITELLM_COLLECTOR_ENABLED".to_owned(), "true".to_owned());
    environment.insert(
        "LITELLM_COLLECTOR_ADDRESS".to_owned(),
        format!("unix://{}/b069-collector.sock", env::temp_dir().display()),
    );
    environment.insert(
        "LITELLM_COLLECTOR_DRAIN_TIMEOUT_SECONDS".to_owned(),
        "0.2".to_owned(),
    );
    let started = run(&mut harness, Some(database()), Some(parts()), &environment).await;
    let handle = started.expect("an enabled collector builds a producer");
    assert_eq!(
        names(&harness.registry, CallbackList::Success),
        vec![CALLBACK_NAME.to_owned()]
    );
    handle.drain().await;
    let outcome = handle
        .producer
        .lock()
        .await
        .publish(b"{}".to_vec(), &CancellationToken::new())
        .await
        .expect("a publish after the drain is answered");
    assert_ne!(outcome, PublishOutcome::Queued);
    finish(harness).await;
}

#[tokio::test]
async fn a_bad_polling_setting_keeps_the_callback_unregistered() {
    let mut harness = harness();
    let mut environment = BTreeMap::new();
    environment.insert(
        "BACKGROUND_INTERACTION_COST_POLL_INITIAL_INTERVAL_SECONDS".to_owned(),
        "not-a-number".to_owned(),
    );
    let handle = run(&mut harness, Some(database()), Some(parts()), &environment).await;
    assert!(handle.is_none());
    assert!(names(&harness.registry, CallbackList::Callbacks).is_empty());
    assert!(names(&harness.registry, CallbackList::Success).is_empty());
    finish(harness).await;
}

#[tokio::test]
async fn a_remote_collector_address_keeps_the_callback_in_process() {
    let mut harness = harness();
    let mut environment = BTreeMap::new();
    environment.insert("LITELLM_COLLECTOR_ENABLED".to_owned(), "true".to_owned());
    environment.insert(
        "LITELLM_COLLECTOR_ADDRESS".to_owned(),
        "tcp://10.0.0.1:4000".to_owned(),
    );
    let handle = run(&mut harness, Some(database()), Some(parts()), &environment).await;
    assert!(handle.is_none());
    assert_eq!(
        names(&harness.registry, CallbackList::Callbacks),
        vec![CALLBACK_NAME.to_owned()]
    );
    assert_eq!(
        names(&harness.registry, CallbackList::Success),
        vec![CALLBACK_NAME.to_owned()]
    );
    finish(harness).await;
}

#[tokio::test]
async fn with_shadow_ports_and_a_database_the_shadow_logger_registers() {
    let mut harness = harness();
    let handle = run_with_shadow(
        &mut harness,
        Some(database()),
        Some(parts()),
        &environment(),
        Some(shadow_eval()),
    )
    .await;
    assert!(handle.is_none());
    assert_eq!(
        names(&harness.registry, CallbackList::Success),
        vec![
            SHADOW_EVAL_CALLBACK_NAME.to_owned(),
            CALLBACK_NAME.to_owned()
        ]
    );
    assert_eq!(
        names(&harness.registry, CallbackList::Callbacks),
        vec![CALLBACK_NAME.to_owned()]
    );
    finish(harness).await;
}

#[tokio::test]
async fn with_shadow_ports_but_no_database_nothing_registers() {
    let mut harness = harness();
    let handle = run_with_shadow(
        &mut harness,
        None,
        Some(parts()),
        &environment(),
        Some(shadow_eval()),
    )
    .await;
    assert!(handle.is_none());
    assert!(names(&harness.registry, CallbackList::Success).is_empty());
    finish(harness).await;
}

#[tokio::test]
async fn without_shadow_ports_only_the_spend_logger_registers() {
    let mut harness = harness();
    let handle = run_with_shadow(
        &mut harness,
        Some(database()),
        Some(parts()),
        &environment(),
        None,
    )
    .await;
    assert!(handle.is_none());
    assert_eq!(
        names(&harness.registry, CallbackList::Success),
        vec![CALLBACK_NAME.to_owned()]
    );
    finish(harness).await;
}

#[tokio::test]
async fn without_parts_the_shadow_logger_still_registers() {
    let mut harness = harness();
    let handle = run_with_shadow(
        &mut harness,
        Some(database()),
        None,
        &environment(),
        Some(shadow_eval()),
    )
    .await;
    assert!(handle.is_none());
    assert_eq!(
        names(&harness.registry, CallbackList::Success),
        vec![SHADOW_EVAL_CALLBACK_NAME.to_owned()]
    );
    finish(harness).await;
}

#[tokio::test]
async fn the_store_adapter_reports_a_missing_pool_per_call() {
    let tables = StoreShadowTables { store: database() };
    let error = tables.find_active_jobs(Utc::now()).await.unwrap_err();
    assert!(matches!(error, DbError::NoDbConnected));
}

fn attempt_row() -> ShadowAttemptRow {
    ShadowAttemptRow {
        job_id: "job-1".to_owned(),
        request_id: "request-1".to_owned(),
        router_name: "arm-a".to_owned(),
        outcome: AttemptOutcome::Shadow,
        tier: None,
        real_model: None,
        shadow_model: None,
        confidence: None,
        judge_cost: Decimal::ZERO,
        shadow_cost: Decimal::ZERO,
        shadow_classifier_cost: Decimal::ZERO,
        real_cost: None,
        real_classifier_cost: Decimal::ZERO,
        real_cache_hit: false,
        error: None,
    }
}

#[tokio::test]
async fn every_store_adapter_call_errors_without_a_pool() {
    let tables = StoreShadowTables { store: database() };
    let job_ids = ["job-1".to_owned()];
    let stats_error = tables.attempt_stats(&job_ids).await.unwrap_err();
    assert!(matches!(stats_error, DbError::NoDbConnected));
    let attempt_error = tables.insert_attempt(&attempt_row()).await.unwrap_err();
    assert!(matches!(attempt_error, DbError::NoDbConnected));
    let funnel_error = tables
        .upsert_funnel("job-1", FunnelCounters::default())
        .await
        .unwrap_err();
    assert!(matches!(funnel_error, DbError::NoDbConnected));
}

#[tokio::test]
async fn the_spend_counter_adapter_forwards_the_key_and_cost() {
    let write: ShadowWrite = Arc::new(|key: String, cost: Decimal| -> ShadowWriteFuture {
        Box::pin(async move {
            assert_eq!(key, "spend:shadow_eval:job-1");
            assert_eq!(cost, Decimal::new(5, 2));
            Ok(())
        })
    });
    let counter = ShadowSpendCounter { write };
    counter
        .add_spend("spend:shadow_eval:job-1", Decimal::new(5, 2))
        .await
        .unwrap();
}

#[tokio::test]
async fn the_job_spend_reader_forwards_the_key_fallback_and_budget() {
    let read: ShadowRead = Arc::new(
        |key: String, fallback: Decimal, max_budget: Decimal| -> ShadowReadFuture {
            Box::pin(async move {
                assert_eq!(key, "spend:shadow_eval:job-1");
                assert_eq!(fallback, Decimal::new(2, 1));
                assert_eq!(max_budget, Decimal::new(5, 0));
                Ok(Decimal::new(37, 2))
            })
        },
    );
    let reader = ShadowSpendReader { read };
    let spend = reader
        .read_spend(
            "spend:shadow_eval:job-1",
            Decimal::new(2, 1),
            Decimal::new(5, 0),
        )
        .await
        .unwrap();
    assert_eq!(spend, Decimal::new(37, 2));
}
