use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::prometheus_budget_refresh::Settings as PrometheusBudgetSettings;
use betterlite_config::sections::scheduled_job_stagger::Settings as StaggerSettings;
use betterlite_config::sections::settings::SettingsStore;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_server::proxy_router::handle::RouterHandle;
use jiff::tz::TimeZoneDatabase;
use tokio::sync::Mutex as AsyncMutex;

use super::ports::{
    AuthInvalidation, CaptureRateJobs, DbObjectReloads, DeploymentSyncSteps, GatewayFlush,
    PtuRollupJobs, SlackAlerting, SpendExports, SpendLockManager, StartTask, TuningGate,
    WorkerHeartbeat,
};
use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::deployment_sync::ports::{ConfigParams, DatabaseHandle};
use crate::job_scheduler::env::JobDefaults;
use crate::job_scheduler::{BoxFuture, Clock, JobFn, ProxyScheduler};

// _current_general_settings: the general_settings the last database sync bound, read again on every run
pub type CurrentGeneralSettings = Arc<dyn Fn() -> BoxFuture<'static, SettingsStore> + Send + Sync>;
pub type CurrentAlerting = Arc<dyn Fn() -> Option<SlackAlerting> + Send + Sync>;
pub type LockedJobFactory = Arc<dyn Fn(Arc<dyn SpendLockManager>) -> JobFn + Send + Sync>;

// One job body that locks through the spend writer's shared manager; the factory receives that one manager.
pub struct BackgroundJobHandles {
    pub budget_reset: LockedJobFactory,
    pub update_spend: JobFn,
    pub update_daily_tag_spend: JobFn,
    pub spend_logs_monitor: Option<StartTask>,
    pub periodic_reload: JobFn,
    pub fallback_stats: LockedJobFactory,
    pub cleanup: JobFn,
}

#[derive(Clone)]
pub struct PrometheusBudget {
    pub settings: PrometheusBudgetSettings,
    pub refresh: Option<JobFn>,
}

pub struct BackgroundJobInputs {
    pub auth_invalidation: Arc<dyn AuthInvalidation>,
    pub cleanup_timezone: Option<String>,
    pub clock: Arc<dyn Clock>,
    pub config_params: Arc<dyn ConfigParams>,
    pub current_alerting: CurrentAlerting,
    pub current_environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    pub current_general_settings: CurrentGeneralSettings,
    pub database: DatabaseHandle,
    pub db_object_sync: Arc<dyn DbObjectReloads>,
    pub defaults: JobDefaults,
    pub deployment_sync: Arc<dyn DeploymentSyncSteps>,
    pub environment: BTreeMap<String, String>,
    pub gateway_flush: GatewayFlush,
    pub gateway_requests: Arc<GatewayRequestAccumulator>,
    pub general_settings: SettingsStore,
    pub handles: BackgroundJobHandles,
    pub heartbeat: Arc<dyn WorkerHeartbeat>,
    pub prometheus_budget: PrometheusBudget,
    pub ptu_rollup: Arc<dyn PtuRollupJobs>,
    pub router: Arc<RouterHandle>,
    pub slack_alerting: Option<SlackAlerting>,
    pub spend_capture_rate: Arc<dyn CaptureRateJobs>,
    pub spend_exports: Arc<dyn SpendExports>,
    pub spend_lock: Arc<dyn SpendLockManager>,
    pub stagger: StaggerSettings,
    pub stagger_identity: String,
    pub timezones: TimeZoneDatabase,
    pub tuning: Arc<dyn TuningGate>,
}

pub struct RegisteredJobs {
    pub scheduler: ProxyScheduler,
    pub heartbeat: Arc<dyn WorkerHeartbeat>,
    // the schedule the startup cleanup registration tried, which the first sync after it compares against
    pub cleanup: CleanupScheduleState,
}
