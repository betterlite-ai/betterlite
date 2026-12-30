use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_ops::signup_defaults_routes::state::SettingsSource as _;
use serde::Deserialize as _;
use tokio::sync::Mutex;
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
use crate::endpoints::passthrough_config_writes::routes::{
    PassThroughWriteState, routes as writes,
};
use crate::endpoints::passthrough_config_writes::settings_port::{
    ConfigFieldInfo, ConfigFieldUpdate, GeneralSettingsError, GeneralSettingsStore,
    internal_failure,
};
use crate::passthrough::route_registration::SharedPassThroughRoutes;
use crate::shared_ports::settings::ProxySettingsStore;

// a write that waits this long behind earlier ones answers an error and changes nothing
const WRITE_WAIT: Duration = Duration::from_secs(30);

pub struct CallerSettings {
    pub settings: Arc<ProxySettingsStore>,
    pub caller: ConfigFieldCaller,
    pub order: Arc<Mutex<()>>,
    pub tasks: TaskTracker,
}

impl GeneralSettingsStore for CallerSettings {
    async fn get_field(&self, name: &str) -> Result<ConfigFieldInfo, GeneralSettingsError> {
        let row = read_field(&self.settings, &self.caller, name).await?;
        let field_value =
            JsonData::deserialize(row.field_value).map_err(|_undecodable| internal_failure())?;
        Ok(ConfigFieldInfo {
            field_name: row.field_name,
            field_value,
        })
    }

    // a tracked task, so a request that goes away still publishes what it stored
    async fn update_field(&self, update: ConfigFieldUpdate) -> Result<(), GeneralSettingsError> {
        let row = RowFieldUpdate {
            field_name: update.field_name,
            field_value: serde_json::to_value(update.field_value)
                .map_err(|_invalid| internal_failure())?,
            config_type: ConfigType::GeneralSettings,
        };
        let settings = Arc::clone(&self.settings);
        let order = Arc::clone(&self.order);
        let tasks = self.tasks.clone();
        let write = commit(settings, self.caller.clone(), order, tasks, row);
        self.tasks
            .spawn(write)
            .await
            .map_err(|_stopped| internal_failure())?
    }
}

// update_config_general_settings starts the audit row with asyncio.create_task, so no write waits for its insert
struct TrackedAudit {
    inner: Arc<dyn AuditLogRepository>,
    tasks: TaskTracker,
}

#[async_trait]
impl AuditLogRepository for TrackedAudit {
    fn available(&self) -> bool {
        self.inner.available()
    }

    async fn insert_audit_log(&self, record: &AuditLogRecord) -> Result<(), AuditRepositoryError> {
        let inner = Arc::clone(&self.inner);
        let owned = record.clone();
        let insert = async move {
            if let Err(error) = inner.insert_audit_log(&owned).await {
                tracing::error!("Failed Creating audit log {error}");
            }
        };
        drop(self.tasks.spawn(insert));
        Ok(())
    }
}

// one write at a time against a copy of the live config, so lists publish in the order their rows were stored
async fn commit(
    settings: Arc<ProxySettingsStore>,
    caller: ConfigFieldCaller,
    order: Arc<Mutex<()>>,
    tasks: TaskTracker,
    row: RowFieldUpdate,
) -> Result<(), GeneralSettingsError> {
    let turn = timeout(WRITE_WAIT, order.lock())
        .await
        .map_err(|_busy| internal_failure())?;
    let store = &settings.state;
    let sink = &store.audit;
    let audit = AuditEventSink {
        settings: Arc::clone(&sink.settings),
        callbacks: Arc::clone(&sink.callbacks),
        repository: Arc::new(TrackedAudit {
            inner: Arc::clone(&sink.repository),
            tasks,
        }),
        clock: Arc::clone(&sink.clock),
        new_id: Arc::clone(&sink.new_id),
    };
    let mut copy = store.config.settings_snapshot().await;
    let services = ConfigFieldServices {
        state: &mut copy,
        database: store.database.as_ref(),
        runtime: store.runtime.as_ref(),
        plugins: store.plugins.as_ref(),
        audit: &audit,
        overlay: settings.overlay.as_ref(),
    };
    Box::pin(update_config_general_settings(services, &caller, &row)).await?;
    drop(turn);
    Ok(())
}

pub struct WriteBase {
    pub settings: Arc<ProxySettingsStore>,
    pub order: Arc<Mutex<()>>,
    pub tasks: TaskTracker,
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
    // the request stack's extractor limit stays with the parts this function drops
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
    // this router's path params would double the inner router's, so the inner request carries only the caller
    let mut inner = Request::new(body);
    *inner.method_mut() = parts.method;
    *inner.uri_mut() = parts.uri;
    *inner.version_mut() = parts.version;
    *inner.headers_mut() = parts.headers;
    if let Some(found) = context {
        inner.extensions_mut().insert(found);
    }
    let state = PassThroughWriteState {
        settings: Arc::new(CallerSettings {
            settings: Arc::clone(&base.settings),
            caller,
            order: Arc::clone(&base.order),
            tasks: base.tasks.clone(),
        }),
        routes: Arc::clone(&base.routes),
        secrets: Arc::clone(&base.secrets),
        environment: Arc::clone(&base.environment),
    };
    let inner_routes = writes(state).layer(DefaultBodyLimit::max(limit));
    let Ok(response) = inner_routes.oneshot(inner).await;
    response
}
