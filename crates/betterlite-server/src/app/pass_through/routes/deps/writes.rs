use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use serde::Deserialize as _;
use tokio::sync::{Mutex, OwnedMutexGuard, Semaphore};
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::config::read_field;
use crate::app::pass_through::PATHS;
use crate::audit_events::record::AuditLogRecord;
use crate::audit_events::sink::{AuditEventSink, AuditLogRepository, AuditRepositoryError};
use crate::auth::body_buffering::max_body_bytes;
use crate::auth_context::AuthContext;
use crate::config_fields::error::ConfigFieldError;
use crate::config_fields::ports::{ConfigFieldCaller, ConfigFieldServices};
use crate::config_fields::records::{ConfigFieldUpdate as RowFieldUpdate, ConfigType};
use crate::config_fields::write::update_config_general_settings;
use crate::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use crate::endpoints::passthrough_config_writes::routes::{
    PassThroughWriteState, routes as writes,
};
use crate::endpoints::passthrough_config_writes::settings_port::{
    ConfigFieldInfo, ConfigFieldUpdate, GeneralSettingsError, GeneralSettingsStore,
    internal_failure,
};
use crate::passthrough::route_registration::SharedPassThroughRoutes;
use crate::proxy_config_state::snapshot::ConfigWithBaseline;
use crate::shared_ports::settings::ProxySettingsStore;

const WRITE_WAIT: Duration = Duration::from_secs(30);
const AUDIT_WAIT: Duration = Duration::from_secs(10);
pub const AUDIT_SLOTS: usize = 64;

pub struct Writer {
    pub settings: Arc<ProxySettingsStore>,
    pub order: Arc<Mutex<()>>,
    pub tasks: TaskTracker,
    pub audits: Arc<Semaphore>,
}

pub struct CallerSettings {
    pub writer: Arc<Writer>,
    pub caller: ConfigFieldCaller,
    pub turn: Mutex<Option<OwnedMutexGuard<()>>>,
}

impl GeneralSettingsStore for CallerSettings {
    async fn get_field(&self, name: &str) -> Result<ConfigFieldInfo, GeneralSettingsError> {
        let row = read_field(&self.writer.settings, &self.caller, name).await?;
        let field_value =
            JsonData::deserialize(row.field_value).map_err(|_undecodable| internal_failure())?;
        Ok(ConfigFieldInfo {
            field_name: row.field_name,
            field_value,
        })
    }

    async fn update_field(&self, update: ConfigFieldUpdate) -> Result<(), GeneralSettingsError> {
        let row = RowFieldUpdate {
            field_name: update.field_name,
            field_value: serde_json::to_value(update.field_value)
                .map_err(|_invalid| internal_failure())?,
            config_type: ConfigType::GeneralSettings,
        };
        let Some(turn) = self.turn.lock().await.take() else {
            return Err(internal_failure());
        };
        let write = commit(Arc::clone(&self.writer), self.caller.clone(), turn, row);
        let joined = self.writer.tasks.spawn(write).await;
        joined.map_err(|_stopped| internal_failure())?
    }
}

pub struct Deferred {
    pub inner: Arc<dyn AuditLogRepository>,
    pub overlay: Arc<dyn ConfigOverlayPort>,
    pub writer: Arc<Writer>,
    pub endpoints: Mutex<Option<Vec<JsonValue>>>,
}

#[async_trait]
impl AuditLogRepository for Deferred {
    fn available(&self) -> bool {
        self.inner.available()
    }

    // LiteLLM starts the audit row with asyncio.create_task; here an insert needs a free slot and has a deadline
    async fn insert_audit_log(&self, record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        let Ok(slot) = Arc::clone(&self.writer.audits).try_acquire_owned() else {
            tracing::error!("Failed Creating audit log: {AUDIT_SLOTS} inserts are already waiting");
            return Ok(());
        };
        let inner = Arc::clone(&self.inner);
        let owned = record.clone();
        let insert = async move {
            match timeout(AUDIT_WAIT, inner.insert_audit_log(&owned)).await {
                Ok(Ok(())) => (),
                Ok(Err(error)) => tracing::error!("Failed Creating audit log {error}"),
                Err(_elapsed) => tracing::error!("Failed Creating audit log: the insert timed out"),
            }
            drop(slot);
        };
        drop(self.writer.tasks.spawn(insert));
        Ok(())
    }
}

#[async_trait]
impl ConfigOverlayPort for Deferred {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        self.overlay.reload_config().await
    }

    async fn serve_pass_through_endpoints(
        &self,
        db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        *self.endpoints.lock().await = Some(db_endpoints.to_vec());
        Ok(())
    }
}

async fn commit(
    writer: Arc<Writer>,
    caller: ConfigFieldCaller,
    turn: OwnedMutexGuard<()>,
    row: RowFieldUpdate,
) -> Result<(), GeneralSettingsError> {
    let settings = Arc::clone(&writer.settings);
    let store = &settings.state;
    let sink = &store.audit;
    let deferred = Arc::new(Deferred {
        inner: Arc::clone(&sink.repository),
        overlay: Arc::clone(&settings.overlay),
        writer,
        endpoints: Mutex::new(None),
    });
    let audit = AuditEventSink {
        settings: Arc::clone(&sink.settings),
        callbacks: Arc::clone(&sink.callbacks),
        repository: Arc::<Deferred>::clone(&deferred),
        clock: Arc::clone(&sink.clock),
        new_id: Arc::clone(&sink.new_id),
    };
    let mut live = store.config.lock().await;
    let services = ConfigFieldServices {
        state: &mut live,
        database: store.database.as_ref(),
        runtime: store.runtime.as_ref(),
        plugins: store.plugins.as_ref(),
        audit: &audit,
        overlay: deferred.as_ref(),
    };
    let written = Box::pin(update_config_general_settings(services, &caller, &row)).await;
    drop(live);
    written?;
    let pending = deferred.endpoints.lock().await.take();
    if let Some(list) = pending {
        let served = settings.overlay.serve_pass_through_endpoints(&list).await;
        served.map_err(|error| GeneralSettingsError::from(ConfigFieldError::from(error)))?;
    }
    drop(turn);
    Ok(())
}

pub struct WriteBase {
    pub writer: Arc<Writer>,
    pub routes: SharedPassThroughRoutes,
    pub secrets: Arc<SecretLookup>,
    pub environment: Arc<BTreeMap<String, String>>,
}

pub fn routes(base: WriteBase) -> Router {
    let [endpoints, endpoint, _team] = PATHS;
    Router::new()
        .route(endpoints, post(caller_writes).delete(caller_writes))
        .route(endpoint, post(caller_writes))
        .with_state(Arc::new(base))
}

async fn caller_writes(State(base): State<Arc<WriteBase>>, request: Request) -> Response {
    let limit = max_body_bytes(&request);
    let (mut parts, body) = request.into_parts();
    let context = parts.extensions.remove::<AuthContext>();
    let caller = match context
        .as_ref()
        .map(|found| ConfigFieldCaller::from_principal(&found.principal))
    {
        Some(Ok(resolved)) => resolved,
        Some(Err(_unreadable)) => return ConfigFieldError::Internal.into_response(),
        None => ConfigFieldCaller {
            user_id: None,
            user_role: None,
            api_key: None,
        },
    };
    let waited = timeout(WRITE_WAIT, Arc::clone(&base.writer.order).lock_owned()).await;
    let Ok(turn) = waited else {
        return ConfigFieldError::Internal.into_response();
    };
    parts.extensions.clear();
    if let Some(found) = context {
        parts.extensions.insert(found);
    }
    let state = PassThroughWriteState {
        settings: Arc::new(CallerSettings {
            writer: Arc::clone(&base.writer),
            caller,
            turn: Mutex::new(Some(turn)),
        }),
        routes: Arc::clone(&base.routes),
        secrets: Arc::clone(&base.secrets),
        environment: Arc::clone(&base.environment),
    };
    let inner_routes = writes(state).layer(DefaultBodyLimit::max(limit));
    let Ok(response) = inner_routes.oneshot(Request::from_parts(parts, body)).await;
    response
}
