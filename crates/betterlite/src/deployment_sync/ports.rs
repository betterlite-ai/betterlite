#![allow(
    clippy::disallowed_types,
    reason = "the cleanup scheduler slot stays empty until start hands the live scheduler over"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as StdError;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use betterlite_auth::fallback_budget::RouterFallbackBudgetCheck;
use betterlite_config::sections::scheduled_job_stagger::Settings as StaggerSettings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auth_reconnect::serving::ServingReconnect;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::credential::CredentialError;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::router_runtime_settings::error::RouterSettingsError;
use betterlite_router::router_runtime_settings::target::RouterSettingsTarget;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::db_row_decrypt::warnings::Warnings;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPort;
use betterlite_server_ops::credentials::registry::CredentialRegistry;
use betterlite_server_ops::plugin_routes::config::PluginRegistry;
use jiff::tz::TimeZoneDatabase;
use thiserror::Error;
use tokio::sync::Mutex as AsyncMutex;

use super::callbacks::CallbackLists;
use crate::cleanup_schedule::ports::{CacheMaxSize, CleanupScheduler};
use crate::db_config_overlay::pass_through::PassThroughInstaller;
use crate::db_config_overlay::state::OverlayState;
use crate::db_object_sync::search_tools::config::ConfigSearchTool;
use crate::job_scheduler::JobFn;

#[derive(Debug, Error)]
#[error("the {name} config param could not be read: {source}")]
pub struct ConfigParamError {
    pub name: String,
    #[source]
    pub source: Box<dyn StdError + Send + Sync>,
}

// B8397's prefetch and get_config_param: the cache warms both reads, and the source reads one row's param_value
#[async_trait]
pub trait ConfigParams: Send + Sync {
    async fn prefetch(&self, names: &[&str]);

    async fn read(&self, name: &str) -> Result<Option<JsonValue>, ConfigParamError>;
}

// _get_models_from_db: Some(rows) for a read, None when it failed, which is not the same as no rows
#[async_trait]
pub trait ModelRows: Send + Sync {
    async fn read_model_rows(&self, db: Option<PrismaClient<'_>>) -> Option<Vec<ProxyModelTable>>;
}

// sync_ui_settings_to_general_settings: re-read the ui_settings row into the general_settings store, before the lock
#[async_trait]
pub trait UiSettingsSync: Send + Sync {
    async fn sync_ui_settings(&self, db: Option<PrismaClient<'_>>, state: &mut OverlayState);
}

#[async_trait]
pub trait CredentialRows: Send + Sync {
    async fn read_credentials(
        &self,
        db: Option<PrismaClient<'_>>,
    ) -> Result<Vec<JsonData>, CredentialError>;
}

#[async_trait]
pub trait NonLlmSync: Send + Sync {
    async fn sync_non_llm_objects(&self);
}

// _update_non_llm_objects_in_db reaches B8384's sync through this seam, because the binary crate wires the loaders in
pub struct RouterBuild {
    pub deployments: Vec<JsonObject>,
    pub search_tools: Option<Vec<ConfigSearchTool>>,
    pub fallback_budget_check: &'static RouterFallbackBudgetCheck<'static>,
}

// The live llm_router as add_deployment changes it; the wiring task implements this over the router handle
#[async_trait]
pub trait DeploymentRouter: Send + Sync {
    fn exists(&self) -> bool;

    fn model_ids(&self) -> BTreeSet<String>;

    fn db_model(&self, id: &str) -> Option<bool>;

    async fn build(&self, build: RouterBuild);

    fn set_search_tools(&self, tools: Vec<ConfigSearchTool>);

    fn upsert_deployment(&self, deployment: JsonObject) -> bool;

    async fn upsert_row(&self, deployment: JsonObject) -> bool {
        self.upsert_deployment(deployment)
    }

    fn delete_deployment(&self, id: &str);

    fn with_settings_target(
        &self,
        apply: &mut dyn FnMut(&mut dyn RouterSettingsTarget) -> Result<(), RouterSettingsError>,
    ) -> Result<(), RouterSettingsError>;
}

pub type LiveCleanupScheduler = Arc<AsyncMutex<dyn CleanupScheduler + Send>>;

// empty while LiteLLM's scheduler is still stopped; start sets it once register_jobs made the scheduler
pub type CleanupSchedulerSlot = OnceLock<LiveCleanupScheduler>;

pub struct GeneralSettingsEffects {
    pub scheduler: Arc<CleanupSchedulerSlot>,
    pub cache: Arc<dyn CacheMaxSize + Send + Sync>,
    pub plugins: Arc<PluginRegistry>,
    pub stagger: StaggerSettings,
    pub identity: String,
    pub timezone: Option<String>,
    pub timezones: TimeZoneDatabase,
    pub job: JobFn,
}

pub struct ReconcileData {
    pub cipher: Arc<DbCipher>,
    pub warnings: Arc<Warnings>,
    pub environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    pub secrets: SecretLookup,
    pub installer: Arc<dyn PassThroughInstaller>,
    pub effects: GeneralSettingsEffects,
}

pub struct DeploymentSyncPorts {
    pub overlay: Arc<AsyncMutex<OverlayState>>,
    pub config: Arc<dyn ConfigOverlayPort>,
    pub config_params: Arc<dyn ConfigParams>,
    pub rows: Arc<dyn ModelRows>,
    pub ui_settings: Arc<dyn UiSettingsSync>,
    pub router: Arc<dyn DeploymentRouter>,
    pub credentials: Arc<dyn CredentialRows>,
    pub registry: Arc<CredentialRegistry>,
    pub objects: Arc<dyn NonLlmSync>,
    pub callbacks: Arc<dyn CallbackLists>,
}

#[derive(Clone)]
pub struct DatabaseHandle {
    pub store: Arc<PostgresStore>,
    // the read replica's store, or the writer's own Arc when the deployment has none
    pub reader: Arc<PostgresStore>,
    pub availability: Arc<Availability>,
    // the one reconnect the database opened with; a handle over no serving pool has none
    pub reconnect: Option<Arc<ServingReconnect>>,
}

impl DatabaseHandle {
    #[must_use]
    pub fn client(&self) -> PrismaClient<'_> {
        PrismaClient {
            writer: self.store.as_ref(),
            reader: self.reader.as_ref(),
            availability: self.availability.as_ref(),
        }
    }
}

// the server reads the startup database through these same three Arcs, so it shares the reader degrade
impl From<&DatabaseHandle> for RoutedStores {
    fn from(handle: &DatabaseHandle) -> Self {
        Self {
            writer: Arc::clone(&handle.store),
            reader: Arc::clone(&handle.reader),
            availability: Arc::clone(&handle.availability),
        }
    }
}
