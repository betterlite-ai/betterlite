use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::ready;
use std::io::{Error as IoError, Result as IoResult, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::alert_settings::types::SlackAlertingArgs;
use betterlite_config::sections::prometheus_budget_refresh::Settings as PrometheusBudgetSettings;
use betterlite_config::sections::scheduled_job_stagger::Settings as StaggerSettings;
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::capture_rate::settings::SpendCaptureRateCheckSettings;
use betterlite_server::alerting::spend_report_jobs::SpendJobSettings;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server_management::jobs::ptu::{
    JobTick, PTU_ROLLUP_SCHEDULE, PtuRollupRegistration,
};
use chrono::{DateTime, Utc};
use futures_util::future::BoxFuture as FuturesBoxFuture;
use jiff::tz::TimeZoneDatabase;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::yield_now;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use crate::background_jobs::error::BackgroundJobError;
use crate::background_jobs::inputs::{
    BackgroundJobHandles, BackgroundJobInputs, CurrentAlerting, CurrentGeneralSettings,
    LockedJobFactory, PrometheusBudget,
};
use crate::background_jobs::ports::{
    AuthInvalidation, BackgroundScheduler, CaptureRateJobs, DbObjectReloads, DeploymentSyncSteps,
    ExportJob, GatewayFlush, PtuRollupJobs, SlackAlerting, SpendExportKind, SpendExportSetup,
    SpendExports, SpendLockManager, SpendReportSpawner, StartTask, TuningGate, VantageSetup,
    WorkerHeartbeat,
};
use crate::background_jobs::register::register_on;
use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::cleanup_schedule::ports::CleanupScheduler;
use crate::deployment_sync::ports::{ConfigParamError, ConfigParams, DatabaseHandle};
use crate::job_scheduler::env::JobDefaults;
use crate::job_scheduler::triggers::IntervalTrigger;
use crate::job_scheduler::{
    BoxFuture, Clock, JobFn, JobSpec, ProxyScheduler, SchedulerError, SchedulerState,
};
use crate::scheduled_job_stagger::{
    JobScheduler, JobSnapshot, NextRunTime, SubmissionListener, Trigger,
};
use crate::startup_checks::error::StartupCheckError;

// 2026-06-01T00:00:00Z, a plain Pacific daylight time instant.
pub(super) fn origin() -> DateTime<Utc> {
    DateTime::from_timestamp(1_780_272_000, 0).unwrap()
}

pub(super) fn store(pairs: &[(&str, JsonValue)]) -> SettingsStore {
    let mut store = SettingsStore::from(Section::GeneralSettings);
    let values: BTreeMap<String, JsonValue> = pairs
        .iter()
        .map(|(key, value)| ((*key).to_owned(), value.clone()))
        .collect();
    store.load_yaml(values);
    store
}

#[derive(Clone, Default)]
pub(super) struct EventLog(Arc<Mutex<Vec<String>>>);

impl EventLog {
    pub(super) fn record(&self, event: &str) {
        let mut events = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        events.push(event.to_owned());
    }

    pub(super) fn events(&self) -> Vec<String> {
        let events = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        events.clone()
    }

    pub(super) fn position(&self, event: &str) -> Option<usize> {
        let events = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        events.iter().position(|entry| entry == event)
    }
}

pub(super) struct FixedClock {
    pub(super) now: DateTime<Utc>,
}

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.now
    }
}

pub(super) struct FixedRng(pub(super) u64);

impl rand::TryRng for FixedRng {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        Ok(u32::try_from(self.0).unwrap_or(u32::MAX))
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        Ok(self.0)
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
        dst.fill(0);
        Ok(())
    }
}

#[derive(Clone, Default)]
pub(super) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(super) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.clone()).unwrap()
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

impl<'writer> MakeWriter<'writer> for LogBuffer {
    type Writer = Self;

    fn make_writer(&'writer self) -> Self::Writer {
        self.clone()
    }
}

pub(super) fn capture_logs() -> (LogBuffer, DefaultGuard) {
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

pub(super) struct FakeHeartbeat {
    pub(super) events: EventLog,
    pub(super) beats: AtomicUsize,
    pub(super) deregisters: AtomicUsize,
}

impl FakeHeartbeat {
    fn new(events: &EventLog) -> Self {
        Self {
            events: events.clone(),
            beats: AtomicUsize::new(0),
            deregisters: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl WorkerHeartbeat for FakeHeartbeat {
    async fn beat(&self) {
        yield_now().await;
        self.beats.fetch_add(1, Ordering::SeqCst);
        self.events.record("heartbeat:beat");
    }

    async fn deregister(&self) {
        yield_now().await;
        self.deregisters.fetch_add(1, Ordering::SeqCst);
        self.events.record("heartbeat:deregister");
    }
}

pub(super) enum ConfigResponse {
    Missing,
    Row(JsonValue),
    Failure(String),
}

pub(super) struct FakeConfigParams {
    pub(super) events: EventLog,
    pub(super) response: Mutex<ConfigResponse>,
}

impl FakeConfigParams {
    fn new(events: &EventLog) -> Self {
        Self {
            events: events.clone(),
            response: Mutex::new(ConfigResponse::Missing),
        }
    }

    pub(super) fn return_row(&self, value: JsonValue) {
        let mut response = self.response.lock().unwrap_or_else(PoisonError::into_inner);
        *response = ConfigResponse::Row(value);
    }

    pub(super) fn fail(&self, message: &str) {
        let mut response = self.response.lock().unwrap_or_else(PoisonError::into_inner);
        *response = ConfigResponse::Failure(message.to_owned());
    }
}

#[async_trait]
impl ConfigParams for FakeConfigParams {
    async fn prefetch(&self, _names: &[&str]) {
        yield_now().await;
    }

    async fn read(&self, name: &str) -> Result<Option<JsonValue>, ConfigParamError> {
        yield_now().await;
        self.events.record("config:read");
        let response = self.response.lock().unwrap_or_else(PoisonError::into_inner);
        match &*response {
            ConfigResponse::Missing => Ok(None),
            ConfigResponse::Row(value) => Ok(Some(value.clone())),
            ConfigResponse::Failure(text) => Err(ConfigParamError {
                name: name.to_owned(),
                source: Box::new(IoError::other(text.clone())),
            }),
        }
    }
}

pub(super) struct FakeDeploymentSync {
    pub(super) events: EventLog,
}

impl FakeDeploymentSync {
    fn new(events: &EventLog) -> Self {
        Self {
            events: events.clone(),
        }
    }
}

#[async_trait]
impl DeploymentSyncSteps for FakeDeploymentSync {
    async fn add_deployment(&self) {
        yield_now().await;
        self.events.record("deployment:add");
    }

    fn start_config_sync(&self) {
        self.events.record("deployment:sync");
    }
}

pub(super) struct FakeDbObjectSync {
    pub(super) events: EventLog,
}

impl FakeDbObjectSync {
    fn new(events: &EventLog) -> Self {
        Self {
            events: events.clone(),
        }
    }
}

#[async_trait]
impl DbObjectReloads for FakeDbObjectSync {
    async fn init_mcp_servers(&self) {
        yield_now().await;
        self.events.record("db:init_mcp");
    }

    async fn reload_search_tools(&self) {
        yield_now().await;
        self.events.record("db:reload_search_tools");
    }

    async fn reload_mcp_servers(&self) {
        yield_now().await;
        self.events.record("db:reload_mcp");
    }
}

pub(super) struct FakeAuthInvalidation {
    pub(super) events: EventLog,
}

impl FakeAuthInvalidation {
    fn new(events: &EventLog) -> Self {
        Self {
            events: events.clone(),
        }
    }
}

impl AuthInvalidation for FakeAuthInvalidation {
    fn start(&self) {
        self.events.record("auth:start");
    }
}

pub(super) struct FakeSpawner {
    pub(super) events: EventLog,
    pub(super) jobs: Mutex<Vec<SpendJobSettings>>,
}

impl FakeSpawner {
    fn new(events: &EventLog) -> Self {
        Self {
            events: events.clone(),
            jobs: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn jobs(&self) -> Vec<SpendJobSettings> {
        let jobs = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        jobs.clone()
    }
}

impl SpendReportSpawner for FakeSpawner {
    fn spawn(&self, job: SpendJobSettings) {
        self.events.record(&format!("spawn:{}", job.id));
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(job);
    }
}

pub(super) struct FakeExports {
    pub(super) events: EventLog,
    pub(super) setup: Mutex<SpendExportSetup>,
    pub(super) offered: Mutex<Vec<SpendExportKind>>,
}

impl FakeExports {
    fn new(events: &EventLog, offered: &[SpendExportKind]) -> Self {
        Self {
            events: events.clone(),
            setup: Mutex::new(SpendExportSetup {
                cloudzero: false,
                vantage: VantageSetup::Absent,
            }),
            offered: Mutex::new(offered.to_vec()),
        }
    }

    pub(super) fn configure(&self, setup: SpendExportSetup, offered: &[SpendExportKind]) {
        *self.setup.lock().unwrap_or_else(PoisonError::into_inner) = setup;
        *self.offered.lock().unwrap_or_else(PoisonError::into_inner) = offered.to_vec();
    }
}

fn export_id(kind: SpendExportKind) -> &'static str {
    match kind {
        SpendExportKind::CloudZero => "cloudzero_export_job",
        SpendExportKind::Focus => "focus_export_job",
        SpendExportKind::Vantage => "vantage_export_usage_data",
        SpendExportKind::Mavvrik => "mavvrik_focus_export_job",
    }
}

#[async_trait]
impl SpendExports for FakeExports {
    async fn setup(&self) -> SpendExportSetup {
        yield_now().await;
        self.events.record("exports:setup");
        let setup = self.setup.lock().unwrap_or_else(PoisonError::into_inner);
        *setup
    }

    async fn job(&self, kind: SpendExportKind) -> Option<ExportJob> {
        yield_now().await;
        let offered = self.offered.lock().unwrap_or_else(PoisonError::into_inner);
        if !offered.contains(&kind) {
            return None;
        }
        drop(offered);
        self.events
            .record(&format!("exports:job:{}", export_id(kind)));
        Some(ExportJob {
            id: export_id(kind).to_owned(),
            trigger: Box::new(IntervalTrigger { seconds: 60 }),
            run: noop_job(),
            replace_existing: true,
        })
    }

    async fn register_vantage_from_db(&self) {
        yield_now().await;
        self.events.record("exports:vantage_from_db");
    }
}

pub(super) type CaptureRun = (
    Option<SpendCaptureRateCheckSettings>,
    Arc<dyn SpendLockManager>,
);

pub(super) struct FakeCapture {
    pub(super) events: EventLog,
    pub(super) runs: Mutex<Vec<CaptureRun>>,
}

impl FakeCapture {
    fn new(events: &EventLog) -> Self {
        Self {
            events: events.clone(),
            runs: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn runs(&self) -> Vec<CaptureRun> {
        let runs = self.runs.lock().unwrap_or_else(PoisonError::into_inner);
        runs.clone()
    }
}

#[async_trait]
impl CaptureRateJobs for FakeCapture {
    async fn run(
        &self,
        settings: Option<SpendCaptureRateCheckSettings>,
        lock: Arc<dyn SpendLockManager>,
    ) {
        yield_now().await;
        self.events.record("capture:run");
        self.runs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((settings, lock));
    }
}

pub(super) struct FakePtu {
    pub(super) events: EventLog,
    pub(super) enabled: AtomicBool,
}

impl FakePtu {
    fn new(events: &EventLog) -> Self {
        Self {
            events: events.clone(),
            enabled: AtomicBool::new(false),
        }
    }

    pub(super) fn enable(&self) {
        self.enabled.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl PtuRollupJobs for FakePtu {
    async fn registration(&self) -> Option<PtuRollupRegistration> {
        yield_now().await;
        self.events.record("ptu:registration");
        if !self.enabled.load(Ordering::SeqCst) {
            return None;
        }
        let events = self.events.clone();
        let run: JobTick = Arc::new(move || -> FuturesBoxFuture<'static, ()> {
            let tick_events = events.clone();
            Box::pin(async move { tick_events.record("ptu:run") })
        });
        Some(PtuRollupRegistration {
            schedule: PTU_ROLLUP_SCHEDULE,
            run,
        })
    }
}

pub(super) struct FakeTuning {
    pub(super) events: EventLog,
    pub(super) fails: AtomicBool,
}

impl FakeTuning {
    fn new(events: &EventLog) -> Self {
        Self {
            events: events.clone(),
            fails: AtomicBool::new(false),
        }
    }

    pub(super) fn fail(&self) {
        self.fails.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl TuningGate for FakeTuning {
    async fn enforce(&self) -> Result<(), StartupCheckError> {
        yield_now().await;
        self.events.record("tuning:enforce");
        if self.fails.load(Ordering::SeqCst) {
            return Err(StartupCheckError::BudgetDurationNotSet);
        }
        Ok(())
    }
}

pub(super) struct FakeLock {
    pub(super) events: EventLog,
}

#[async_trait]
impl SpendLockManager for FakeLock {
    async fn acquire_lock(
        &self,
        cronjob_id: &str,
        _ttl: Option<i64>,
        _allow_reentrant: bool,
    ) -> Option<bool> {
        yield_now().await;
        self.events.record(&format!("lock:acquire:{cronjob_id}"));
        Some(true)
    }

    async fn release_lock(&self, cronjob_id: &str) {
        yield_now().await;
        self.events.record(&format!("lock:release:{cronjob_id}"));
    }
}

pub(super) type LockEntry = (String, Arc<dyn SpendLockManager>);

#[derive(Clone, Default)]
pub(super) struct LockRegistry(pub(super) Arc<Mutex<Vec<LockEntry>>>);

impl LockRegistry {
    fn record(&self, name: &str, lock: &Arc<dyn SpendLockManager>) {
        let mut entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        entries.push((name.to_owned(), Arc::clone(lock)));
    }

    pub(super) fn entries(&self) -> Vec<LockEntry> {
        let entries = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        entries.clone()
    }
}

pub(super) async fn register(
    harness: &Harness,
    sample: u64,
) -> (
    RecordingScheduler,
    Result<CleanupScheduleState, BackgroundJobError>,
) {
    let mut scheduler = recording(harness);
    let mut inputs = harness.inputs();
    let mut rng = FixedRng(sample);
    let outcome = register_on(&mut scheduler, &mut inputs, &mut rng).await;
    (scheduler, outcome)
}

pub(super) async fn registered(harness: &Harness, sample: u64) -> RecordingScheduler {
    let (scheduler, outcome) = register(harness, sample).await;
    outcome.unwrap();
    scheduler
}

pub(super) fn period(scheduler: &RecordingScheduler, id: &str) -> Option<u32> {
    let job = scheduler.inner.get_job(id)?;
    job.period_seconds
}

pub(super) fn assert_before(events: &EventLog, first: &str, second: &str) {
    let earlier = events.position(first).unwrap();
    let later = events.position(second).unwrap();
    assert!(earlier < later, "{first} must come before {second}");
}

pub(super) fn noop_job() -> JobFn {
    Arc::new(|| {
        let future: BoxFuture<'static, ()> = Box::pin(async {});
        future
    })
}

pub(super) struct RecordedSpec {
    pub(super) run: JobFn,
    pub(super) replace_existing: bool,
    pub(super) next_run_time: NextRunTime,
    pub(super) misfire_grace_seconds: Option<u64>,
}

pub(super) struct RecordingScheduler {
    pub(super) inner: ProxyScheduler,
    pub(super) events: EventLog,
    pub(super) specs: BTreeMap<String, RecordedSpec>,
    pub(super) modified: Vec<String>,
}

pub(super) fn recording(harness: &Harness) -> RecordingScheduler {
    let clock: Arc<dyn Clock> = Arc::<FixedClock>::clone(&harness.clock);
    RecordingScheduler {
        inner: ProxyScheduler::new(harness.defaults, clock),
        events: harness.events.clone(),
        specs: BTreeMap::new(),
        modified: Vec::new(),
    }
}

impl JobScheduler for RecordingScheduler {
    fn running(&self) -> bool {
        self.inner.running()
    }

    fn jobs(&mut self) -> Vec<JobSnapshot> {
        self.inner.jobs()
    }

    fn modify_job(&mut self, job_id: &str, trigger: Box<dyn Trigger>) {
        self.events.record(&format!("modify:{job_id}"));
        self.modified.push(job_id.to_owned());
        self.inner.modify_job(job_id, trigger);
    }

    fn add_submission_listener(&mut self, listener: SubmissionListener) {
        self.events.record("listener");
        self.inner.add_submission_listener(listener);
    }
}

impl CleanupScheduler for RecordingScheduler {
    fn scheduler_state(&self) -> SchedulerState {
        self.inner.state()
    }

    fn has_job(&self, id: &str) -> bool {
        self.inner.get_job(id).is_some()
    }

    fn insert_job(&mut self, spec: JobSpec) -> Result<(), SchedulerError> {
        let id = spec.id.clone();
        self.events.record(&format!("insert:{id}"));
        self.specs.insert(
            id,
            RecordedSpec {
                run: Arc::clone(&spec.run),
                replace_existing: spec.replace_existing,
                next_run_time: spec.next_run_time,
                misfire_grace_seconds: spec.misfire_grace_seconds,
            },
        );
        self.inner.insert_job(spec)
    }

    fn remove_existing_job(&mut self, id: &str) -> Result<(), SchedulerError> {
        self.inner.remove_existing_job(id)
    }
}

impl BackgroundScheduler for RecordingScheduler {
    fn start_scheduler(&mut self) {
        self.events.record("start");
        self.inner.start_scheduler();
    }
}

pub(super) struct Harness {
    pub(super) events: EventLog,
    pub(super) heartbeat: Arc<FakeHeartbeat>,
    pub(super) config_params: Arc<FakeConfigParams>,
    pub(super) deployment_sync: Arc<FakeDeploymentSync>,
    pub(super) db_object_sync: Arc<FakeDbObjectSync>,
    pub(super) auth_invalidation: Arc<FakeAuthInvalidation>,
    pub(super) spawner: Arc<FakeSpawner>,
    pub(super) exports: Arc<FakeExports>,
    pub(super) capture: Arc<FakeCapture>,
    pub(super) ptu: Arc<FakePtu>,
    pub(super) tuning: Arc<FakeTuning>,
    pub(super) locks: LockRegistry,
    pub(super) lock: Arc<dyn SpendLockManager>,
    pub(super) gateway_requests: Arc<GatewayRequestAccumulator>,
    pub(super) clock: Arc<FixedClock>,
    pub(super) settings: SettingsStore,
    pub(super) live_settings: Arc<Mutex<SettingsStore>>,
    pub(super) environment: BTreeMap<String, String>,
    pub(super) defaults: JobDefaults,
    pub(super) stagger: StaggerSettings,
    pub(super) prometheus: PrometheusBudgetSettings,
    pub(super) prometheus_refresh: Option<JobFn>,
    pub(super) slack_enabled: bool,
    pub(super) monitor_enabled: bool,
}

pub(super) fn harness() -> Harness {
    let events = EventLog::default();
    let empty = SettingsStore::from(Section::GeneralSettings);
    let lock: Arc<dyn SpendLockManager> = Arc::new(FakeLock {
        events: events.clone(),
    });
    Harness {
        heartbeat: Arc::new(FakeHeartbeat::new(&events)),
        config_params: Arc::new(FakeConfigParams::new(&events)),
        deployment_sync: Arc::new(FakeDeploymentSync::new(&events)),
        db_object_sync: Arc::new(FakeDbObjectSync::new(&events)),
        auth_invalidation: Arc::new(FakeAuthInvalidation::new(&events)),
        spawner: Arc::new(FakeSpawner::new(&events)),
        exports: Arc::new(FakeExports::new(
            &events,
            &[SpendExportKind::Focus, SpendExportKind::Mavvrik],
        )),
        capture: Arc::new(FakeCapture::new(&events)),
        ptu: Arc::new(FakePtu::new(&events)),
        tuning: Arc::new(FakeTuning::new(&events)),
        locks: LockRegistry::default(),
        lock,
        gateway_requests: Arc::new(GatewayRequestAccumulator::default()),
        clock: Arc::new(FixedClock { now: origin() }),
        settings: empty.clone(),
        live_settings: Arc::new(Mutex::new(empty)),
        environment: BTreeMap::new(),
        defaults: JobDefaults {
            coalesce: true,
            misfire_grace_seconds: 3600,
            max_instances: 1,
        },
        stagger: StaggerSettings::default(),
        prometheus: PrometheusBudgetSettings::default(),
        prometheus_refresh: None,
        slack_enabled: false,
        monitor_enabled: true,
        events,
    }
}

pub(super) fn harness_with(pairs: &[(&str, JsonValue)]) -> Harness {
    let mut harness = harness();
    let settings = store(pairs);
    harness.settings = settings.clone();
    *harness
        .live_settings
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = settings;
    harness
}

struct HarnessPorts {
    auth_invalidation: Arc<dyn AuthInvalidation>,
    clock: Arc<dyn Clock>,
    config_params: Arc<dyn ConfigParams>,
    db_object_sync: Arc<dyn DbObjectReloads>,
    deployment_sync: Arc<dyn DeploymentSyncSteps>,
    heartbeat: Arc<dyn WorkerHeartbeat>,
    ptu_rollup: Arc<dyn PtuRollupJobs>,
    spend_capture_rate: Arc<dyn CaptureRateJobs>,
    spend_exports: Arc<dyn SpendExports>,
    tuning: Arc<dyn TuningGate>,
}

impl Harness {
    fn ports(&self) -> HarnessPorts {
        let auth_invalidation: Arc<dyn AuthInvalidation> =
            Arc::<FakeAuthInvalidation>::clone(&self.auth_invalidation);
        let clock: Arc<dyn Clock> = Arc::<FixedClock>::clone(&self.clock);
        let config_params: Arc<dyn ConfigParams> =
            Arc::<FakeConfigParams>::clone(&self.config_params);
        let db_object_sync: Arc<dyn DbObjectReloads> =
            Arc::<FakeDbObjectSync>::clone(&self.db_object_sync);
        let deployment_sync: Arc<dyn DeploymentSyncSteps> =
            Arc::<FakeDeploymentSync>::clone(&self.deployment_sync);
        let heartbeat: Arc<dyn WorkerHeartbeat> = Arc::<FakeHeartbeat>::clone(&self.heartbeat);
        let ptu_rollup: Arc<dyn PtuRollupJobs> = Arc::<FakePtu>::clone(&self.ptu);
        let spend_capture_rate: Arc<dyn CaptureRateJobs> = Arc::<FakeCapture>::clone(&self.capture);
        let spend_exports: Arc<dyn SpendExports> = Arc::<FakeExports>::clone(&self.exports);
        let tuning: Arc<dyn TuningGate> = Arc::<FakeTuning>::clone(&self.tuning);
        HarnessPorts {
            auth_invalidation,
            clock,
            config_params,
            db_object_sync,
            deployment_sync,
            heartbeat,
            ptu_rollup,
            spend_capture_rate,
            spend_exports,
            tuning,
        }
    }

    pub(super) fn inputs(&self) -> BackgroundJobInputs {
        let ports = self.ports();
        BackgroundJobInputs {
            auth_invalidation: ports.auth_invalidation,
            cleanup_timezone: None,
            clock: ports.clock,
            config_params: ports.config_params,
            current_general_settings: self.live_general_settings(),
            database: Self::database(),
            db_object_sync: ports.db_object_sync,
            defaults: self.defaults,
            deployment_sync: ports.deployment_sync,
            environment: self.environment.clone(),
            gateway_flush: self.gateway_flush(),
            gateway_requests: Arc::clone(&self.gateway_requests),
            general_settings: self.settings.clone(),
            handles: self.handles(),
            heartbeat: ports.heartbeat,
            prometheus_budget: PrometheusBudget {
                settings: self.prometheus,
                refresh: self.prometheus_refresh.clone(),
            },
            ptu_rollup: ports.ptu_rollup,
            router: Arc::new(RouterHandle::default()),
            current_environment: Arc::new(AsyncMutex::new(self.environment.clone())),
            current_alerting: self.slack_alerting(),
            slack_alerting: None,
            spend_capture_rate: ports.spend_capture_rate,
            spend_exports: ports.spend_exports,
            spend_lock: Arc::clone(&self.lock),
            stagger: self.stagger.clone(),
            stagger_identity: "test-identity".to_owned(),
            timezones: TimeZoneDatabase::from_env(),
            tuning: ports.tuning,
        }
    }

    pub(super) fn database() -> DatabaseHandle {
        DatabaseHandle {
            store: Arc::new(PostgresStore { pool: None }),
            reader: Arc::new(PostgresStore { pool: None }),
            availability: Arc::new(Availability::default()),
            reconnect: None,
        }
    }

    fn live_general_settings(&self) -> CurrentGeneralSettings {
        let live = Arc::clone(&self.live_settings);
        Arc::new(move || -> BoxFuture<'static, SettingsStore> {
            let settings = live.lock().unwrap_or_else(PoisonError::into_inner).clone();
            Box::pin(ready(settings))
        })
    }

    fn gateway_flush(&self) -> GatewayFlush {
        let events = self.events.clone();
        let expected = Arc::clone(&self.gateway_requests);
        Arc::new(
            move |accumulator: Arc<GatewayRequestAccumulator>| -> BoxFuture<'static, ()> {
                let shared = Arc::ptr_eq(&accumulator, &expected);
                events.record(if shared {
                    "gateway:flush:shared"
                } else {
                    "gateway:flush:other"
                });
                Box::pin(async {})
            },
        )
    }

    fn slack_alerting(&self) -> CurrentAlerting {
        let enabled = self.slack_enabled;
        let spawner: Arc<dyn SpendReportSpawner> = Arc::<FakeSpawner>::clone(&self.spawner);
        Arc::new(move || {
            enabled.then(|| SlackAlerting {
                args: SlackAlertingArgs::default(),
                spawner: Arc::clone(&spawner),
            })
        })
    }

    fn monitor(&self) -> Option<StartTask> {
        if !self.monitor_enabled {
            return None;
        }
        let events = self.events.clone();
        Some(Arc::new(move || events.record("monitor:start")))
    }

    fn handles(&self) -> BackgroundJobHandles {
        BackgroundJobHandles {
            budget_reset: self.factory("budget_reset"),
            update_spend: self.tick("update_spend"),
            update_daily_tag_spend: self.tick("update_daily_tag_spend"),
            spend_logs_monitor: self.monitor(),
            periodic_reload: self.tick("periodic_reload"),
            fallback_stats: self.factory("fallback_stats"),
            cleanup: self.tick("cleanup"),
        }
    }

    fn factory(&self, name: &'static str) -> LockedJobFactory {
        let events = self.events.clone();
        let locks = self.locks.clone();
        let tick = self.tick(name);
        Arc::new(move |lock: Arc<dyn SpendLockManager>| -> JobFn {
            events.record(&format!("factory:{name}"));
            locks.record(name, &lock);
            Arc::clone(&tick)
        })
    }

    pub(super) fn tick(&self, name: &'static str) -> JobFn {
        let events = self.events.clone();
        Arc::new(move || -> BoxFuture<'static, ()> {
            events.record(&format!("run:{name}"));
            Box::pin(async {})
        })
    }
}

#[tokio::test(start_paused = true)]
async fn capture_and_cleanup_use_settings_changed_during_the_first_fallback_request() {
    let mut setup = harness_with(&[(
        "spend_capture_rate_check",
        serde_json::from_str(r#"{"threshold":2}"#).unwrap(),
    )]);
    setup.slack_enabled = true;
    let mut inputs = setup.inputs();
    inputs.current_environment.lock().await.insert(
        "PROMETHEUS_URL".to_owned(),
        "http://prometheus.example".to_owned(),
    );
    let settings = Arc::clone(&setup.live_settings);
    inputs.handles.fallback_stats = Arc::new(move |_lock| {
        let current = Arc::clone(&settings);
        Arc::new(move || -> BoxFuture<'static, ()> {
            let live = Arc::clone(&current);
            Box::pin(async move {
                yield_now().await;
                *live.lock().unwrap() = store(&[(
                    "maximum_spend_logs_retention_period",
                    JsonValue::String("7d".to_owned()),
                )]);
            })
        })
    });
    let mut scheduler = recording(&setup);
    register_on(&mut scheduler, &mut inputs, &mut FixedRng(0))
        .await
        .unwrap();
    assert!(
        scheduler
            .inner
            .get_job("spend_capture_rate_check_job")
            .is_some()
    );
    assert!(scheduler.inner.get_job("spend_log_cleanup_job").is_some());
}

#[tokio::test(start_paused = true)]
async fn capture_and_cleanup_refresh_after_async_setup() {
    let setup = harness();
    let mut inputs = setup.inputs();
    let events = setup.events.clone();
    inputs.current_general_settings = Arc::new(move || {
        let current = if events.position("ptu:registration").is_some() {
            store(&[(
                "maximum_spend_logs_retention_period",
                JsonValue::String("2d".to_owned()),
            )])
        } else if events.position("insert:mavvrik_focus_export_job").is_some() {
            store(&[])
        } else {
            store(&[(
                "spend_capture_rate_check",
                serde_json::from_str(r#"{"threshold":2}"#).unwrap(),
            )])
        };
        Box::pin(ready(current))
    });
    let mut scheduler = recording(&setup);
    register_on(&mut scheduler, &mut inputs, &mut FixedRng(0))
        .await
        .unwrap();
    let capture = "insert:spend_capture_rate_check_job";
    assert_before(&setup.events, "insert:mavvrik_focus_export_job", capture);
    assert_before(&setup.events, capture, "ptu:registration");
    assert_before(
        &setup.events,
        "ptu:registration",
        "insert:spend_log_cleanup_job",
    );
}
