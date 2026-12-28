use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::settings::SettingsStore;
use betterlite_db::gateway_request_tracking::gateway_request_accumulator::GatewayRequestAccumulator;
use betterlite_mcp::credential_contracts::byok_cache::ByokCredentialCache;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::app::callbacks::alerting::jobs::SpendReportTarget;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_router::handle::RouterHandle;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::task::TaskTracker;

use super::deployment::JobSettings;
use super::values::SyncValues;
use crate::background_jobs::adapters::auth_pubsub::AuthPubSub;
use crate::background_jobs::adapters::object_reloads::ObjectReloads;
use crate::background_jobs::adapters::spend_reports::{SpendReports, SpendReportsParts};
use crate::background_jobs::adapters::sync_steps::SyncSteps;
use crate::background_jobs::adapters::tuning_baseline::{TuningBaseline, TuningBaselineParts};
use crate::background_jobs::inputs::{
    BackgroundJobHandles, BackgroundJobInputs, CurrentAlerting, CurrentGeneralSettings,
    PrometheusBudget,
};
use crate::background_jobs::ports::{
    CaptureRateJobs, GatewayFlush, PtuRollupJobs, SlackAlerting, SpendExports, SpendLockManager,
    SpendReportSpawner, WorkerHeartbeat,
};
use crate::db_config_overlay::state::OverlayState;
use crate::db_object_sync::DbObjectSync;
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::config_params::CachedConfigParams;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::env::JobDefaults;
use crate::job_scheduler::{BoxFuture, Clock};

// The instances the deployment sync, the object sync and the overlay already hold, handed to the jobs unchanged
pub struct JobShared<'inputs> {
    pub values: &'inputs SyncValues,
    pub database: &'inputs DatabaseHandle,
    pub deployment_sync: &'inputs Arc<DeploymentSync>,
    pub object_sync: &'inputs Arc<DbObjectSync>,
    pub overlay: &'inputs Arc<AsyncMutex<OverlayState>>,
    pub environment: &'inputs Arc<AsyncMutex<BTreeMap<String, String>>>,
    pub config_params: &'inputs Arc<CachedConfigParams>,
    pub router: &'inputs Arc<RouterHandle>,
    pub secrets: &'inputs SecretLookup,
    pub redis: Option<&'inputs Arc<RedisCache>>,
    pub auth_cache: &'inputs Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    pub jobs: &'inputs JobSettings,
}

// What startup builds elsewhere and the jobs take as they are: B10291's bodies, the lock, the clock and the job ports
pub struct JobParts {
    pub additional_caches: Vec<Arc<LocalMemoryOps>>,
    pub byok_credentials: Arc<ByokCredentialCache>,
    pub logging: Arc<ProxyLogging>,
    pub tasks: TaskTracker,
    pub clock: Arc<dyn Clock>,
    pub defaults: JobDefaults,
    pub spend_lock: Arc<dyn SpendLockManager>,
    pub current_general_settings: CurrentGeneralSettings,
    pub gateway_flush: GatewayFlush,
    pub gateway_requests: Arc<GatewayRequestAccumulator>,
    pub handles: BackgroundJobHandles,
    pub heartbeat: Arc<dyn WorkerHeartbeat>,
    pub prometheus_budget: PrometheusBudget,
    pub ptu_rollup: Arc<dyn PtuRollupJobs>,
    pub spend_capture_rate: Arc<dyn CaptureRateJobs>,
    pub spend_exports: Arc<dyn SpendExports>,
}

// _current_general_settings: each call reads the ProxyConfigState a reload last bound, never a startup copy
#[must_use]
pub fn live_general_settings(overlay: Arc<AsyncMutex<OverlayState>>) -> CurrentGeneralSettings {
    Arc::new(move || -> BoxFuture<'static, SettingsStore> {
        let state = Arc::clone(&overlay);
        Box::pin(async move {
            let live = state.lock().await.live_config();
            live.lock().await.general_settings.clone()
        })
    })
}

// initialize_scheduled_background_jobs reads general_settings and the environment as they stand when it runs
pub async fn job_inputs(shared: &JobShared<'_>, parts: JobParts) -> BackgroundJobInputs {
    let environment = shared.environment.lock().await.clone();
    let general_settings = (parts.current_general_settings)().await;
    let current_alerting = spend_report_alerting(shared, &parts);
    let auth_invalidation = auth_pubsub(shared, parts.additional_caches, parts.byok_credentials);
    BackgroundJobInputs {
        auth_invalidation: Arc::new(auth_invalidation),
        cleanup_timezone: shared.jobs.timezone.clone(),
        clock: parts.clock,
        config_params: Arc::<CachedConfigParams>::clone(shared.config_params),
        current_alerting,
        current_environment: Arc::clone(shared.environment),
        current_general_settings: parts.current_general_settings,
        database: shared.database.clone(),
        db_object_sync: Arc::new(ObjectReloads::new(Arc::clone(shared.object_sync))),
        defaults: parts.defaults,
        deployment_sync: Arc::new(deployment_steps(shared)),
        environment,
        gateway_flush: parts.gateway_flush,
        gateway_requests: parts.gateway_requests,
        general_settings,
        handles: parts.handles,
        heartbeat: parts.heartbeat,
        prometheus_budget: parts.prometheus_budget,
        ptu_rollup: parts.ptu_rollup,
        router: Arc::clone(shared.router),
        slack_alerting: None,
        spend_capture_rate: parts.spend_capture_rate,
        spend_exports: parts.spend_exports,
        spend_lock: parts.spend_lock,
        stagger: shared.jobs.stagger.clone(),
        stagger_identity: shared.jobs.identity.clone(),
        timezones: shared.jobs.timezones.clone(),
        tuning: Arc::new(TuningBaseline::new(tuning_parts(shared))),
    }
}

fn deployment_steps(shared: &JobShared<'_>) -> SyncSteps {
    SyncSteps::new(
        Arc::clone(shared.deployment_sync),
        shared.database.clone(),
        shared.redis.map(Arc::clone),
    )
}

// AuthCacheInvalidationSubscriber over the user cache plus spend_counter_cache's memory tier and byok_credential_cache
fn auth_pubsub(
    shared: &JobShared<'_>,
    additional: Vec<Arc<LocalMemoryOps>>,
    byok_credentials: Arc<ByokCredentialCache>,
) -> AuthPubSub<DualCache<LocalMemoryOps>> {
    let eviction: Arc<dyn LocalEviction> = byok_credentials;
    AuthPubSub::new(
        Arc::clone(shared.deployment_sync),
        shared.redis.map(Arc::clone),
        Arc::clone(shared.auth_cache),
        additional,
        vec![eviction],
    )
}

// the spend reports run against the database initialize_scheduled_background_jobs is always given
fn spend_report_alerting(shared: &JobShared<'_>, parts: &JobParts) -> CurrentAlerting {
    let logging = Arc::clone(&parts.logging);
    let target = SpendReportTarget {
        logging: Arc::clone(&parts.logging),
        db: Some(Arc::clone(&shared.database.store)),
    };
    let reports = SpendReports::new(SpendReportsParts {
        tasks: parts.tasks.clone(),
        lock: Arc::clone(&parts.spend_lock),
        target: Arc::new(target),
        has_database: true,
        clock: Arc::clone(&parts.clock),
        stagger: shared.jobs.stagger.clone(),
        identity: shared.jobs.identity.clone(),
        defaults: parts.defaults,
    });
    let spawner: Arc<dyn SpendReportSpawner> = Arc::new(reports);
    Arc::new(move || {
        let settings = logging.slack_alerting().snapshot().settings;
        settings.alerting.map(|_| SlackAlerting {
            args: settings.alerting_args,
            spawner: Arc::clone(&spawner),
        })
    })
}

fn tuning_parts(shared: &JobShared<'_>) -> TuningBaselineParts {
    TuningBaselineParts {
        database: shared.database.clone(),
        deployment_sync: Arc::clone(shared.deployment_sync),
        overlay: Arc::clone(shared.overlay),
        router: Arc::clone(shared.router),
        workers: Arc::clone(&shared.values.workers),
        cipher: Arc::clone(&shared.values.cipher),
        warnings: Arc::clone(&shared.values.warnings),
        secrets: shared.secrets.clone(),
        environment: Arc::clone(shared.environment),
    }
}
