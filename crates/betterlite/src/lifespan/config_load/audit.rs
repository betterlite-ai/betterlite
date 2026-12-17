#![allow(
    clippy::disallowed_types,
    reason = "the audit repository receives start's shared store slot, which stays empty until the database opens"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::audit::Settings as AuditSettings;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::audit_events::LITELLM_STORE_AUDIT_LOGS_ENV;
use betterlite_config::sections::callback_settings::CallbackEntry;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::audit::callbacks::{
    CatalogAuditLoggerBuilder, DedicatedAuditLoggerBuilder, NamedAuditCallbacks,
};
use betterlite_logging::audit::delivery::AuditDelivery;
use betterlite_logging::aws_credentials::AwsCredentials;
use betterlite_logging::callback_logger::resolver::LoggerResolver;
use betterlite_logging::registry::catalog::{CatalogInputs, LoggerCatalog};
use betterlite_logging::worker::{LoggingWorker, WorkerSettings};
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::app::callbacks::audit_startup::install_audit_callbacks;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::sink::{
    AuditClock, AuditLogRepository, AuditRepositoryError, SystemAuditClock,
};
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use betterlite_server_management::audit::service::{AuditService, AuditServiceDeps};
use betterlite_server_management::python_hooks::PythonHooks;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use super::error::ConfigLoadError;
use super::values::convert_node;
use crate::config_boot::error::ConfigBootError;

pub struct AuditInputs<'config> {
    pub config: &'config Config,
    pub environment: &'config BTreeMap<String, String>,
    pub secrets: Arc<SecretLookup>,
    pub client: ProxiedClient,
    pub tasks: TaskTracker,
    pub shutdown: CancellationToken,
    pub store_slot: Arc<OnceLock<Arc<PostgresStore>>>,
    pub python_hooks: &'config PythonHooks,
}

pub struct SlotAuditRepository {
    pub slot: Arc<OnceLock<Arc<PostgresStore>>>,
}

#[async_trait]
impl AuditLogRepository for SlotAuditRepository {
    fn available(&self) -> bool {
        self.slot.get().is_some_and(|store| store.pool.is_some())
    }

    async fn insert_audit_log(&self, record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        let Some(store) = self.slot.get().filter(|store| store.pool.is_some()) else {
            return Err(AuditRepositoryError::Unavailable);
        };
        let repository = PostgresAuditLogRepository {
            store: store.as_ref().clone(),
        };
        repository.insert_audit_log(record).await
    }
}

fn configured_audit_callbacks(config: &Config) -> Result<Option<Vec<String>>, ConfigLoadError> {
    let settings = match config.document.values.get("litellm_settings") {
        Some(ConfigValue::Object(fields)) => fields,
        Some(ConfigValue::Null) | None => return Ok(None),
        Some(
            ConfigValue::Bool(_)
            | ConfigValue::Number(_)
            | ConfigValue::Text(_)
            | ConfigValue::List(_),
        ) => {
            return Err(ConfigLoadError::ConfigBoot(Box::new(
                ConfigBootError::FieldType {
                    field: "litellm_settings",
                    expected: "a mapping",
                },
            )));
        }
    };
    match settings.get("audit_log_callbacks") {
        Some(value) => callback_list(value),
        None => Ok(None),
    }
}

fn callback_list(value: &ConfigValue) -> Result<Option<Vec<String>>, ConfigLoadError> {
    if matches!(value, ConfigValue::Null) {
        return Ok(None);
    }
    serde_json::from_value::<Vec<String>>(convert_node::<JsonValue>(value))
        .map(Some)
        .map_err(|source| {
            ConfigLoadError::ConfigBoot(Box::new(ConfigBootError::Step {
                step: "reading litellm_settings.audit_log_callbacks",
                source: Box::new(source),
            }))
        })
}

fn audit_settings(
    inputs: &AuditInputs<'_>,
    configured: bool,
) -> Result<AuditSettings, ConfigLoadError> {
    let mut policy = inputs.config.sections.audit_events.clone();
    policy.store_audit_logs_env = inputs
        .secrets
        .get_secret_bool(inputs.environment, LITELLM_STORE_AUDIT_LOGS_ENV, None)
        .map_err(|source| ConfigLoadError::SecretLookup(Box::new(source)))?;
    Ok(AuditSettings {
        config: policy,
        audit_log_callbacks_present: configured,
    })
}

fn catalog_inputs(
    inputs: &AuditInputs<'_>,
    config: Arc<Config>,
    environment: Arc<dyn EnvironmentLookup + Send + Sync>,
    callback_settings: BTreeMap<String, CallbackEntry>,
    aws: Arc<dyn AwsCredentials>,
) -> CatalogInputs {
    CatalogInputs {
        config,
        http: inputs.client.clone(),
        env: environment,
        callback_settings,
        tracker: inputs.tasks.clone(),
        shutdown: inputs.shutdown.clone(),
        aws,
    }
}

fn build_delivery(inputs: &AuditInputs<'_>) -> Result<Arc<AuditDelivery>, ConfigLoadError> {
    let chain = AwsCredentialChain::from_environment(
        inputs.environment.clone(),
        &inputs.client,
        Arc::clone(&inputs.secrets),
    )
    .map_err(|source| ConfigLoadError::AwsCredentials(Box::new(source)))?;
    let aws: Arc<dyn AwsCredentials> = Arc::new(chain);
    let config = Arc::new(inputs.config.clone());
    let environment: Arc<dyn EnvironmentLookup + Send + Sync> =
        Arc::new(inputs.environment.clone());
    let callbacks = inputs
        .config
        .sections
        .callback_settings
        .callback_settings
        .clone();
    let resolver: Arc<dyn LoggerResolver> = Arc::new(LoggerCatalog::new(catalog_inputs(
        inputs,
        Arc::clone(&config),
        Arc::clone(&environment),
        callbacks.clone(),
        Arc::clone(&aws),
    )));
    let dedicated: Arc<dyn DedicatedAuditLoggerBuilder> = Arc::new(CatalogAuditLoggerBuilder {
        inputs: catalog_inputs(inputs, config, environment, callbacks, aws),
    });
    let named = NamedAuditCallbacks {
        resolver,
        dedicated,
        cache: Mutex::new(BTreeMap::new()),
    };
    let worker = LoggingWorker::start(WorkerSettings::default())
        .map_err(|source| ConfigLoadError::AuditWorker { source })?;
    Ok(Arc::new(AuditDelivery { named, worker }))
}

fn start_service(
    settings: AuditSettings,
    delivery: &Arc<AuditDelivery>,
    repository: Arc<dyn AuditLogRepository>,
) -> Result<AuditService, ConfigLoadError> {
    let clock: Arc<dyn AuditClock> = Arc::new(SystemAuditClock);
    AuditService::start(AuditServiceDeps {
        settings,
        callbacks: Vec::new(),
        delivery: Arc::clone(delivery),
        repository,
        clock,
        new_id: Arc::new(|| Uuid::new_v4().to_string()),
        worker_settings: WorkerSettings::default(),
    })
    .map_err(|source| ConfigLoadError::AuditWorker { source })
}

pub async fn start_audit(inputs: AuditInputs<'_>) -> Result<Arc<AuditService>, ConfigLoadError> {
    let configured = configured_audit_callbacks(inputs.config)?;
    let settings = audit_settings(&inputs, configured.is_some())?;
    let delivery = build_delivery(&inputs)?;
    let repository: Arc<dyn AuditLogRepository> = Arc::new(SlotAuditRepository {
        slot: inputs.store_slot,
    });
    let service = match start_service(settings, &delivery, repository) {
        Ok(service) => service,
        Err(error) => {
            let _report = delivery.shutdown().await;
            return Err(error);
        }
    };
    if let Err(source) = install_audit_callbacks(
        &service,
        inputs.python_hooks,
        configured.as_deref(),
        &service.settings.config,
    )
    .await
    {
        let _report = service.shutdown().await;
        return Err(ConfigLoadError::AuditStartup(Box::new(source)));
    }
    Ok(Arc::new(service))
}
