use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_config::sections::includes::ConfigMap;
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_redact::setting_redaction::redact_setting_value;
use deadpool_postgres::{Client, Transaction};
use serde::Deserialize as _;
use tokio::sync::{OnceCell, Semaphore, oneshot};
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::publication::{publish, record};
use crate::app::pass_through::PATHS;
use crate::audit_events::sink::AuditEventSink;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::auth_context::AuthContext;
use crate::config_fields::error::ConfigFieldError;
use crate::config_fields::ports::{
    AdminGate, ConfigFieldCaller, PROXY_ADMIN_ROLE, require_admin, require_database,
};
use crate::config_fields::records::GENERAL_SETTINGS;
use crate::config_fields::validation::validate_field;
use crate::endpoints::passthrough_config_reads::db_read::PASS_THROUGH_FIELD;
use crate::endpoints::passthrough_config_writes::error::PassthroughWriteError;
use crate::endpoints::passthrough_config_writes::routes::{
    PassThroughWriteState, routes as writes,
};
use crate::endpoints::passthrough_config_writes::settings_port::{
    ConfigFieldInfo, ConfigFieldUpdate, GeneralSettingsError, GeneralSettingsStore,
    internal_failure,
};
use crate::proxy_config_state::database::ConfigSectionTransaction as _;
use crate::proxy_config_state::error::ConfigStateError;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

const SECTION: Section = Section::GeneralSettings;
const LOCK_ROW: &str = r#"SELECT 1 FROM "LiteLLM_Config" WHERE param_name = $1 FOR UPDATE"#;

pub struct Writer {
    pub state: Arc<ServerState>,
    pub database: Option<Arc<PostgresStore>>,
    pub tasks: TaskTracker,
    pub slots: Arc<Semaphore>,
    pub audits: Arc<Semaphore>,
    pub audit: Arc<AuditEventSink>,
    pub database_wait: Duration,
    pub publish_wait: Duration,
    pub issued: AtomicU64,
    pub applied: AtomicU64,
}

pub struct Snapshot {
    pub version: u64,
    pub endpoints: JsonValue,
}

struct Edit {
    caller: ConfigFieldCaller,
    original: JsonValue,
    changed: OnceCell<JsonValue>,
    connected: bool,
}

impl GeneralSettingsStore for Edit {
    async fn get_field(&self, name: &str) -> Result<ConfigFieldInfo, GeneralSettingsError> {
        require_admin(&self.caller, AdminGate::View)?;
        let admin = self.caller.user_role.as_deref() == Some(PROXY_ADMIN_ROLE);
        let value = redact_setting_value(name, &self.original, admin);
        let field_value = JsonData::deserialize(value).map_err(|_invalid| internal_failure())?;
        Ok(ConfigFieldInfo {
            field_name: name.to_owned(),
            field_value,
        })
    }

    async fn update_field(&self, update: ConfigFieldUpdate) -> Result<(), GeneralSettingsError> {
        if !self.connected {
            require_database(None)?;
        }
        require_admin(&self.caller, AdminGate::Proxy)?;
        let value =
            serde_json::to_value(update.field_value).map_err(|_invalid| internal_failure())?;
        validate_field(&update.field_name, &value)?;
        self.changed
            .set(value)
            .map_err(|_duplicate| internal_failure())
    }
}

impl Writer {
    #[must_use]
    pub fn new(state: Arc<ServerState>) -> Self {
        let tracker = state.shared.audit.tasks.lock();
        let tasks = tracker.unwrap_or_else(PoisonError::into_inner).clone();
        Self {
            database: routed_stores(&state).map(|stores| stores.writer),
            tasks,
            audit: Arc::clone(&state.shared.general_settings.state.audit),
            state,
            slots: Arc::new(Semaphore::new(32)),
            audits: Arc::new(Semaphore::new(64)),
            database_wait: Duration::from_secs(20),
            publish_wait: Duration::from_secs(5),
            issued: AtomicU64::new(0),
            applied: AtomicU64::new(0),
        }
    }

    async fn run(&self, request: Request) -> Result<Response, ConfigFieldError> {
        let (reply, committed) = timeout(self.database_wait, self.transaction(request))
            .await
            .map_err(|_elapsed| ConfigFieldError::Internal)??;
        if let Some(snapshot) = committed {
            publish(self, &snapshot).await?;
        }
        Ok(reply)
    }

    async fn transaction(
        &self,
        request: Request,
    ) -> Result<(Response, Option<Snapshot>), ConfigFieldError> {
        let Some(store) = &self.database else {
            let (response, _edit) = self.edit(request, &ConfigMap::new()).await?;
            return Ok((response, None));
        };
        let mut client = session(store).await?;
        let tx = locked(&mut client).await?;
        tx.query(LOCK_ROW, &[&GENERAL_SETTINGS])
            .await
            .map_err(database_error)?;
        let mut row = tx.stored_values(SECTION).await?.unwrap_or_default();
        let (response, edit) = self.edit(request, &row).await?;
        let Some(value) = edit.changed.get() else {
            return Ok((response, None));
        };
        let before = JsonValue::Object(row.clone().into_iter().collect());
        row.insert(PASS_THROUGH_FIELD.to_owned(), value.clone());
        tx.write_values(SECTION, &row).await?;
        // Reserve the order before COMMIT releases the row, including commits whose reply gets lost.
        let version = self.issued.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        tx.commit().await.map_err(database_error)?;
        drop(client);
        let after = JsonValue::Object(row.into_iter().collect());
        record(self, &edit.caller, before, after);
        let endpoints = value.clone();
        Ok((response, Some(Snapshot { version, endpoints })))
    }

    async fn edit(
        &self,
        mut request: Request,
        row: &ConfigMap,
    ) -> Result<(Response, Arc<Edit>), ConfigFieldError> {
        let context = request
            .extensions_mut()
            .remove::<AuthContext>()
            .ok_or(ConfigFieldError::Unauthenticated)?;
        let caller = ConfigFieldCaller::from_principal(&context.principal)
            .map_err(|_invalid| ConfigFieldError::Internal)?;
        let edit = Arc::new(Edit {
            caller,
            original: row.get(PASS_THROUGH_FIELD).cloned().unwrap_or_default(),
            changed: OnceCell::new(),
            connected: self.database.is_some(),
        });
        request.extensions_mut().clear();
        request.extensions_mut().insert(context);
        let shared = &self.state.shared;
        let staging = PassThroughWriteState {
            settings: Arc::clone(&edit),
            routes: Arc::default(),
            secrets: Arc::clone(&shared.secrets),
            environment: Arc::new(shared.environment.clone()),
        };
        // B8520 finishes its route edits here, on a private table, before anything is committed.
        let router = writes(staging).layer(DefaultBodyLimit::disable());
        let Ok(response) = router.oneshot(request).await;
        Ok((response, edit))
    }

    pub async fn read(&self) -> Result<Snapshot, ConfigFieldError> {
        let store = self
            .database
            .as_ref()
            .ok_or(ConfigFieldError::Unavailable)?;
        let mut client = session(store).await?;
        let tx = locked(&mut client).await?;
        let mut row = tx.stored_values(SECTION).await?.unwrap_or_default();
        let version = self.issued.load(Ordering::Acquire);
        tx.commit().await.map_err(database_error)?;
        Ok(Snapshot {
            version,
            endpoints: row.remove(PASS_THROUGH_FIELD).unwrap_or_default(),
        })
    }
}

async fn session(store: &PostgresStore) -> Result<Client, ConfigStateError> {
    store
        .session()
        .await
        .map_err(|source| ConfigStateError::Database { source })
}

async fn locked(client: &mut Client) -> Result<Transaction<'_>, ConfigFieldError> {
    let tx = client.transaction().await.map_err(database_error)?;
    tx.batch_execute("SET LOCAL statement_timeout = '20s'")
        .await
        .map_err(database_error)?;
    // The section lock also serializes the first two inserts when there is no row to lock.
    tx.lock_section(SECTION).await?;
    Ok(tx)
}

fn database_error(error: tokio_postgres::Error) -> ConfigFieldError {
    ConfigFieldError::from(ConfigStateError::Database {
        source: backend(error),
    })
}

pub fn routes(writer: Arc<Writer>) -> Router {
    let [endpoints, endpoint, _team] = PATHS;
    Router::new()
        .route(endpoints, post(caller_writes).delete(caller_writes))
        .route(endpoint, post(caller_writes))
        .with_state(writer)
}

async fn caller_writes(State(writer): State<Arc<Writer>>, request: Request) -> Response {
    if request.extensions().get::<AuthContext>().is_none() {
        return PassthroughWriteError::Unauthenticated.into_response();
    }
    let Ok(slot) = Arc::clone(&writer.slots).try_acquire_owned() else {
        return ConfigFieldError::Internal.into_response();
    };
    let limit = max_body_bytes(&request);
    let (parts, body) = request.into_parts();
    let buffered = if parts.method == Method::DELETE {
        Body::empty()
    } else {
        match timeout(Duration::from_secs(30), read_body(body, limit)).await {
            Ok(Ok(bytes)) => Body::from(bytes),
            Ok(Err(BufferError::TooLarge { observed })) => {
                return body_too_large_response(observed, limit);
            }
            Ok(Err(BufferError::Unreadable(_))) => return unreadable_body_response(),
            Err(_elapsed) => return StatusCode::REQUEST_TIMEOUT.into_response(),
        }
    };
    let (reply, answer) = oneshot::channel();
    let tasks = writer.tasks.clone();
    if tasks.is_closed() {
        return ConfigFieldError::Internal.into_response();
    }
    drop(tasks.spawn(async move {
        let result = writer.run(Request::from_parts(parts, buffered)).await;
        drop(slot);
        drop(reply.send(result));
    }));
    answer
        .await
        .unwrap_or(Err(ConfigFieldError::Internal))
        .into_response()
}
