use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use betterlite_auth::auth_cache::AuthCache;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::sections::scheduled_job_stagger::Settings as StaggerSettings;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_router_ports::proxy_router::model_info::SelfHostedLookups;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::state::shared::StrategiesSlot;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_ops::credentials::registry::CredentialRegistry;
use betterlite_server_ops::plugin_routes::config::PluginRegistry;
use jiff::tz::TimeZoneDatabase;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::task::TaskTracker;

use super::overlay::OverlayBuild;
use super::values::SyncValues;
use crate::db_config_overlay::route_installer::RouteInstaller;
use crate::db_object_sync::DbObjectSync;
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::callback_lists::RegistryCallbackLists;
use crate::deployment_sync::config_params::CachedConfigParams;
use crate::deployment_sync::database::{
    DatabaseCredentialRows, DatabaseModelRows, DatabaseNonLlmObjects, DatabaseUiSettings,
};
use crate::deployment_sync::ports::{DeploymentSyncPorts, GeneralSettingsEffects, ReconcileData};
use crate::deployment_sync::router_port::{HandleRouter, RouterSlots};
use crate::job_scheduler::JobFn;

// The stagger, identity and cleanup timezone the scheduled jobs and _update_general_settings both schedule with
#[derive(Clone)]
pub struct JobSettings {
    pub stagger: StaggerSettings,
    pub identity: String,
    pub timezone: Option<String>,
    pub timezones: TimeZoneDatabase,
}

pub struct DeploymentInputs<'inputs> {
    pub values: &'inputs SyncValues,
    pub overlay: &'inputs OverlayBuild,
    pub environment: &'inputs Arc<AsyncMutex<BTreeMap<String, String>>>,
    // a clone of Started.secrets, so the reconcile shares its manager cell
    pub secrets: &'inputs SecretLookup,
    pub config_params: &'inputs Arc<CachedConfigParams>,
    pub object_sync: &'inputs Arc<DbObjectSync>,
    pub router: &'inputs Arc<RouterHandle>,
    pub strategies: &'inputs StrategiesSlot,
    pub tasks: &'inputs TaskTracker,
    pub lookups: &'inputs SelfHostedLookups,
    pub callbacks: &'inputs Arc<RwLock<CallbackRegistry>>,
    pub credentials: &'inputs Arc<CredentialRegistry>,
    pub auth_cache: &'inputs Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    pub plugins: &'inputs Arc<PluginRegistry>,
    pub jobs: &'inputs JobSettings,
    // B10291's cleanup body, the job _update_general_settings schedules when the retention changes
    pub cleanup_job: &'inputs JobFn,
    pub master_key_set: bool,
    pub reconcile_lock: &'inputs ModelReconcileLock,
}

// add_deployment's reads and writes: the overlay state and the port are the ones build_overlay made
#[must_use]
pub fn sync_ports(inputs: &DeploymentInputs<'_>) -> DeploymentSyncPorts {
    let mut router = HandleRouter::new(
        RouterSlots {
            handle: inputs.router,
            strategies: inputs.strategies,
        },
        Arc::clone(inputs.environment),
        inputs.secrets.clone(),
        inputs.jobs.timezones.clone(),
        inputs.lookups.clone(),
    );
    router.tasks = Some(inputs.tasks.clone());
    let objects = DatabaseNonLlmObjects {
        sync: Arc::clone(inputs.object_sync),
        database: inputs.object_sync.database.as_ref().map(Arc::clone),
    };
    DeploymentSyncPorts {
        overlay: Arc::clone(&inputs.overlay.state),
        config: Arc::clone(&inputs.overlay.port),
        config_params: Arc::<CachedConfigParams>::clone(inputs.config_params),
        rows: Arc::new(DatabaseModelRows),
        ui_settings: Arc::new(DatabaseUiSettings),
        router: Arc::new(router),
        credentials: Arc::new(DatabaseCredentialRows),
        registry: Arc::clone(inputs.credentials),
        objects: Arc::new(objects),
        callbacks: Arc::new(RegistryCallbackLists::new(Arc::clone(inputs.callbacks))),
    }
}

// _update_general_settings: the scheduler exists only after register_jobs, which needs this DeploymentSync first
fn general_effects(inputs: &DeploymentInputs<'_>) -> GeneralSettingsEffects {
    GeneralSettingsEffects {
        scheduler: Arc::clone(&inputs.values.cleanup_scheduler),
        cache: Arc::<AuthCache<DualCache<LocalMemoryOps>>>::clone(inputs.auth_cache),
        plugins: Arc::clone(inputs.plugins),
        stagger: inputs.jobs.stagger.clone(),
        identity: inputs.jobs.identity.clone(),
        timezone: inputs.jobs.timezone.clone(),
        timezones: inputs.jobs.timezones.clone(),
        job: Arc::clone(inputs.cleanup_job),
    }
}

#[must_use]
pub fn reconcile_data(inputs: &DeploymentInputs<'_>) -> ReconcileData {
    ReconcileData {
        cipher: Arc::clone(&inputs.values.cipher),
        warnings: Arc::clone(&inputs.values.warnings),
        environment: Arc::clone(inputs.environment),
        secrets: inputs.secrets.clone(),
        installer: Arc::<RouteInstaller>::clone(&inputs.overlay.installer),
        effects: general_effects(inputs),
    }
}

#[must_use]
pub fn build_deployment_sync(inputs: &DeploymentInputs<'_>) -> Arc<DeploymentSync> {
    let sync = DeploymentSync::new(
        sync_ports(inputs),
        reconcile_data(inputs),
        inputs.master_key_set,
        inputs.reconcile_lock.clone(),
    );
    Arc::new(sync)
}
