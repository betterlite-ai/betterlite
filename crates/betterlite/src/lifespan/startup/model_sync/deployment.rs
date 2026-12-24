use std::sync::Arc;

use betterlite_config::sections::Section as _;
use betterlite_config::spend_storage::Raw as SpendStorageRaw;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::PodLockManager;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_db::spend_partitions::calendar::UtcPartitionClock;
use betterlite_db::spend_partitions::manager::SpendPartitionManager;
use betterlite_db::spend_retention::runner::clock::SystemCleanupClock;
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_router_ports::proxy_router::model_info::SelfHostedLookups;
use betterlite_server_base::route_read_through::ModelReadThrough;
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use jiff::tz::TimeZoneDatabase;

use super::ModelSyncParts;
use super::leases::SpendLeases;
use crate::background_jobs::bodies::inputs::CleanupJobInputs;
use crate::background_jobs::bodies::jobs::spend_cleanup::cleanup_job;
use crate::background_jobs::bodies::partitions::SpendPartitions;
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::config_params::CachedConfigParams;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::job_scheduler::JobFn;
use crate::lifespan::error::StepError;
use crate::lifespan::ports::Env;
use crate::lifespan::production::config_json;
use crate::lifespan::started::model_sync::ModelSync;
use crate::lifespan::startup::runner::{Assembled, Booting};
use crate::lifespan::sync_wiring::deployment::{
    DeploymentInputs, JobSettings, build_deployment_sync,
};
use crate::lifespan::sync_wiring::jobs::live_general_settings;
use crate::lifespan::sync_wiring::overlay::OverlayBuild;
use crate::lifespan::sync_wiring::port::SyncPortAdapter;
use crate::lifespan::sync_wiring::read_through::{ReadThroughInputs, build_read_through};
use crate::scheduled_job_stagger::identity::{SystemIdentityEnvironment, resolve_stagger_identity};

const POLICY_STEP: &str = "spend_storage_policy";

struct Step<'run> {
    assembled: &'run Assembled,
    config: &'run Config,
    environment: Env,
    database: Option<&'run DatabaseHandle>,
    leases: &'run Arc<SpendLeases>,
    config_params: &'run Arc<CachedConfigParams>,
}

// LiteLLM's one ProxyConfig and the module-level read-through, made after the leases exist and before the jobs register
pub(in crate::lifespan::startup) async fn complete(
    booting: &Booting<'_, '_>,
    assembled: &Assembled,
    parts: ModelSyncParts,
    leases: &Arc<SpendLeases>,
) -> Result<ModelSync, StepError> {
    let inputs = &booting.runner.inputs;
    let step = Step {
        assembled,
        config: &inputs.config,
        environment: assembled.shared.environment.lock().await.clone(),
        database: booting.opened.as_ref().map(|open| &open.handle),
        leases,
        config_params: &parts.config_params,
    };
    let jobs = job_settings(step.config, &step.environment, inputs.startup.timezones());
    let cleanup = cleanup_body(&step, &jobs)?;
    let deployment_sync = one_deployment_sync(&step, &jobs, &cleanup);
    let (sync_port, model_read_through) = route_ports(&step, &deployment_sync);
    Ok(ModelSync {
        reload_sources: parts.reload.sources,
        cost_map: parts.reload.cost_map,
        beta_headers: parts.reload.beta_headers,
        config_params: parts.config_params,
        spend_leases: Arc::clone(leases),
        deployment_sync,
        sync_port,
        model_read_through,
        cleanup_job: cleanup,
        job_settings: jobs,
    })
}

fn job_settings(config: &Config, environment: &Env, timezones: TimeZoneDatabase) -> JobSettings {
    let stagger = config.sections.scheduled_job_stagger.clone();
    let configured = stagger.identity.as_deref();
    let identity = resolve_stagger_identity(configured, environment, &SystemIdentityEnvironment);
    // duration_in_seconds counts a "mo" interval in the process zone; betterlite reads none, so it runs in UTC
    JobSettings {
        stagger,
        identity,
        timezone: None,
        timezones,
    }
}

// the one body the startup registration and _update_general_settings' reschedule both add
fn cleanup_body(step: &Step<'_>, jobs: &JobSettings) -> Result<JobFn, StepError> {
    let document = config_json(&step.config.document.values);
    let raw: SpendStorageRaw =
        serde_json::from_value(document).map_err(|source| StepError::new(POLICY_STEP, source))?;
    let policy = raw
        .convert(&step.environment)
        .map_err(|source| StepError::new(POLICY_STEP, source))?;
    let store = step.database.map_or_else(
        || Arc::new(PostgresStore { pool: None }),
        |handle| Arc::clone(&handle.store),
    );
    let manager = SpendPartitionManager {
        interval: policy.partition_interval,
        precreate_ahead: policy.precreate_ahead,
        clock: UtcPartitionClock,
    };
    Ok(cleanup_job(CleanupJobInputs {
        store,
        lock: Arc::<PodLockManager<RedisLockCache>>::clone(&step.leases.manager),
        current_settings: live_general_settings(Arc::clone(&step.assembled.config_sync.overlay)),
        environment: step.environment.clone(),
        partitions: Arc::new(SpendPartitions { manager }),
        clock: Arc::new(SystemCleanupClock),
        registry: Arc::clone(&step.assembled.shared.prometheus_registry),
        timezone: jobs.timezone.clone(),
        timezones: jobs.timezones.clone(),
    }))
}

fn one_deployment_sync(
    step: &Step<'_>,
    jobs: &JobSettings,
    cleanup: &JobFn,
) -> Arc<DeploymentSync> {
    let (shared, sync) = (&step.assembled.shared, &step.assembled.config_sync);
    let overlay = OverlayBuild {
        state: Arc::clone(&sync.overlay),
        port: Arc::clone(&sync.config_overlay),
        installer: Arc::clone(&sync.route_installer),
    };
    let lookups = SelfHostedLookups {
        client: step.assembled.chat.client.clone(),
        credentials: SelfHostedCredentials::from_config(step.config),
    };
    build_deployment_sync(&DeploymentInputs {
        values: &step.assembled.loaded.values,
        overlay: &overlay,
        environment: &shared.environment,
        secrets: shared.secrets.as_ref(),
        config_params: step.config_params,
        object_sync: &sync.object_sync,
        router: &shared.router,
        lookups: &lookups,
        callbacks: &shared.callbacks,
        credentials: &shared.credentials,
        auth_cache: &shared.auth_cache.cache,
        plugins: &shared.plugins,
        jobs,
        cleanup_job: cleanup,
        master_key_set: step.config.general_settings.master_key.is_some(),
        reconcile_lock: &shared.model_reconcile_lock,
    })
}

// the config write routes' add_deployment and the model routes' read-through, both over the one DeploymentSync
fn route_ports(
    step: &Step<'_>,
    sync: &Arc<DeploymentSync>,
) -> (
    Arc<dyn DeploymentSyncPort>,
    Option<Arc<dyn ModelReadThrough>>,
) {
    let shared = &step.assembled.shared;
    let port: Arc<dyn DeploymentSyncPort> = Arc::new(SyncPortAdapter {
        sync: Arc::clone(sync),
        database: step.database.cloned(),
    });
    let read_through = build_read_through(&ReadThroughInputs {
        database: step.database,
        deployment_sync: sync,
        router: &shared.router,
        reconcile_lock: &shared.model_reconcile_lock,
        proxy_config: &step.assembled.loaded.proxy_config,
    });
    (port, read_through)
}
