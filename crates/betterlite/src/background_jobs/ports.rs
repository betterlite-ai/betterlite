use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::alert_settings::types::SlackAlertingArgs;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_db::queues::pod_lock::{LockCache, PodLockManager};
use betterlite_models::capture_rate::settings::SpendCaptureRateCheckSettings;
use betterlite_server::alerting::spend_report_jobs::SpendJobSettings;
use betterlite_server_management::jobs::ptu::PtuRollupRegistration;

use crate::cleanup_schedule::ports::CleanupScheduler;
use crate::job_scheduler::{BoxFuture, JobFn, ProxyScheduler};
use crate::scheduled_job_stagger::{JobScheduler, Trigger};
use crate::startup_checks::error::StartupCheckError;

pub trait BackgroundScheduler: JobScheduler + CleanupScheduler + Send {
    fn start_scheduler(&mut self);
}

impl BackgroundScheduler for ProxyScheduler {
    fn start_scheduler(&mut self) {
        ProxyScheduler::start(self);
    }
}

pub type GatewayFlush =
    Arc<dyn Fn(Arc<GatewayRequestAccumulator>) -> BoxFuture<'static, ()> + Send + Sync>;
pub type StartTask = Arc<dyn Fn() + Send + Sync>;

// The spend writer's one PodLockManager, behind a trait so registration tests need no redis.
#[async_trait]
pub trait SpendLockManager: Send + Sync {
    async fn acquire_lock(
        &self,
        cronjob_id: &str,
        ttl: Option<i64>,
        allow_reentrant: bool,
    ) -> Option<bool>;
    async fn release_lock(&self, cronjob_id: &str);
}

#[async_trait]
impl<Cache: LockCache> SpendLockManager for PodLockManager<Cache> {
    async fn acquire_lock(
        &self,
        cronjob_id: &str,
        ttl: Option<i64>,
        allow_reentrant: bool,
    ) -> Option<bool> {
        Self::acquire_lock(self, cronjob_id, ttl, allow_reentrant).await
    }

    async fn release_lock(&self, cronjob_id: &str) {
        Self::release_lock(self, cronjob_id).await;
    }
}

// B731's ProxyWorkerHeartbeat: the first beat happens during registration and the scheduler runs the rest.
#[async_trait]
pub trait WorkerHeartbeat: Send + Sync {
    async fn beat(&self);
    async fn deregister(&self);
}

#[async_trait]
pub trait DeploymentSyncSteps: Send + Sync {
    async fn add_deployment(&self);
    fn start_config_sync(&self);
}

#[async_trait]
pub trait DbObjectReloads: Send + Sync {
    async fn init_mcp_servers(&self);
    async fn reload_search_tools(&self);
    async fn reload_mcp_servers(&self);
}

pub trait AuthInvalidation: Send + Sync {
    fn start(&self);
}

pub trait SpendReportSpawner: Send + Sync {
    fn spawn(&self, job: SpendJobSettings);
}

pub struct SlackAlerting {
    pub args: SlackAlertingArgs,
    pub spawner: Arc<dyn SpendReportSpawner>,
}

// is_vantage_setup() is true when Vantage is set up in the config callbacks or in the DB, so these are all its states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VantageSetup {
    Absent,
    InConfig,
    InDatabase,
    InConfigAndDatabase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpendExportSetup {
    pub cloudzero: bool,
    pub vantage: VantageSetup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpendExportKind {
    CloudZero,
    Focus,
    Vantage,
    Mavvrik,
}

pub struct ExportJob {
    pub id: String,
    pub trigger: Box<dyn Trigger>,
    pub run: JobFn,
    pub replace_existing: bool,
}

#[async_trait]
pub trait SpendExports: Send + Sync {
    async fn setup(&self) -> SpendExportSetup;
    async fn job(&self, kind: SpendExportKind) -> Option<ExportJob>;
    async fn register_vantage_from_db(&self);
}

// B1712's check, and the gauge clear when general_settings.spend_capture_rate_check is absent.
#[async_trait]
pub trait CaptureRateJobs: Send + Sync {
    async fn run(
        &self,
        settings: Option<SpendCaptureRateCheckSettings>,
        lock: Arc<dyn SpendLockManager>,
    );
}

#[async_trait]
pub trait PtuRollupJobs: Send + Sync {
    async fn registration(&self) -> Option<PtuRollupRegistration>;
}

// B8373's enforce_tuning_baseline with the auto-router capability limit; its error stops startup.
#[async_trait]
pub trait TuningGate: Send + Sync {
    async fn enforce(&self) -> Result<(), StartupCheckError>;
}
