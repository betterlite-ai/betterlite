use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use axum::routing::post;
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_redact::setting_redaction::redact_setting_value;
use deadpool_postgres::Client;
use serde::Deserialize as _;
use tokio::runtime::Handle;
use tokio::sync::{OnceCell, Semaphore};
use tokio::time::timeout;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::publication::{publish, record};
use super::resolution::check_files;
use crate::app::pass_through::PATHS;
use crate::audit_events::sink::AuditEventSink;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::auth_context::AuthContext;
use crate::config_fields::error::ConfigFieldError;
use crate::config_fields::ports::{
    AdminGate, ConfigFieldCaller, PROXY_ADMIN_ROLE, require_admin, require_database,
};
use crate::config_fields::validation::validate_field;
use crate::endpoints::passthrough_config_reads::db_read::PASS_THROUGH_FIELD;
use crate::endpoints::passthrough_config_writes::error::PassthroughWriteError;
use crate::endpoints::passthrough_config_writes::routes::{
    PassThroughWriteState, decode_body, routes as writes,
};
use crate::endpoints::passthrough_config_writes::settings_port::{
    ConfigFieldInfo, ConfigFieldUpdate, GeneralSettingsError, GeneralSettingsStore,
    internal_failure,
};
use crate::proxy_config_state::database::{
    ConfigSectionTransaction as _, database_error, locked_general,
};
use crate::proxy_config_state::error::ConfigStateError;
use crate::state::ServerState;
use crate::state::shared::routed_stores;

const SECTION: Section = Section::GeneralSettings;

pub struct Writer {
    pub state: Arc<ServerState>,
    pub database: Option<Arc<PostgresStore>>,
    pub tasks: TaskTracker,
    pub slots: Arc<Semaphore>,
    pub lookups: Arc<Semaphore>,
    pub lookup_wait: Duration,
    pub audits: Arc<Semaphore>,
    pub audit: Arc<AuditEventSink>,
    pub database_wait: Duration,
    pub publish_wait: Duration,
    pub issued: AtomicU64,
    pub applied: AtomicU64,
}

#[derive(Clone)]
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
            lookups: Arc::new(Semaphore::new(32)),
            lookup_wait: Duration::from_secs(4),
            audits: Arc::new(Semaphore::new(64)),
            database_wait: Duration::from_secs(20),
            publish_wait: Duration::from_secs(5),
            issued: AtomicU64::new(0),
            applied: AtomicU64::new(0),
        }
    }

    async fn run(
        &self,
        mut request: Request<Bytes>,
        context: AuthContext,
    ) -> Result<Response, ConfigFieldError> {
        let caller = ConfigFieldCaller::from_principal(&context.principal)
            .map_err(|_invalid| ConfigFieldError::Internal)?;
        request.extensions_mut().insert(context);
        let (reply, committed) = timeout(self.database_wait, self.transaction(request, &caller))
            .await
            .map_err(|_elapsed| ConfigFieldError::Internal)??;
        if let Some(snapshot) = committed {
            publish(self, &snapshot).await?;
        }
        Ok(reply)
    }

    async fn transaction(
        &self,
        request: Request<Bytes>,
        caller: &ConfigFieldCaller,
    ) -> Result<(Response, Option<Snapshot>), ConfigFieldError> {
        let [root, ..] = PATHS;
        let create = request.method() == Method::POST && request.uri().path() == root;
        loop {
            let original = match self.read().await {
                Ok(snapshot) => snapshot.endpoints,
                Err(ConfigFieldError::Unavailable) => JsonValue::Null,
                Err(ConfigFieldError::Save(ConfigStateError::Database { .. })) if !create => {
                    JsonValue::Null
                }
                Err(error) => return Err(error),
            };
            let (response, edit) = self.edit(request.clone(), original, caller.clone()).await?;
            let Some(value) = edit.changed.get() else {
                return Ok((response, None));
            };
            // The edit ran without locks. Retry only when its input changed under it.
            if let Some(snapshot) = self.commit(&edit, value).await? {
                return Ok((response, Some(snapshot)));
            }
        }
    }

    async fn commit(
        &self,
        edit: &Edit,
        value: &JsonValue,
    ) -> Result<Option<Snapshot>, ConfigFieldError> {
        let mut client = self.session().await?;
        let (tx, stored) = locked_general(&mut client).await?;
        let mut row = stored.unwrap_or_default();
        if row.get(PASS_THROUGH_FIELD).unwrap_or(&JsonValue::Null) != &edit.original {
            return Ok(None);
        }
        let before = JsonValue::Object(row.clone().into_iter().collect());
        row.insert(PASS_THROUGH_FIELD.to_owned(), value.clone());
        tx.write_values(SECTION, &row).await?;
        let version = self.issued.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
        tx.commit().await.map_err(database_error)?;
        drop(client);
        let after = JsonValue::Object(row.into_iter().collect());
        record(self, &edit.caller, before, after);
        let endpoints = value.clone();
        Ok(Some(Snapshot { version, endpoints }))
    }

    async fn edit(
        &self,
        request: Request<Bytes>,
        original: JsonValue,
        caller: ConfigFieldCaller,
    ) -> Result<(Response, Arc<Edit>), ConfigFieldError> {
        let edit = Arc::new(Edit {
            caller,
            original,
            changed: OnceCell::new(),
            connected: self.database.is_some(),
        });
        self.resolve(move |secrets, environment| {
            check_header_files(&request, &edit.original, &environment)?;
            let staging = PassThroughWriteState {
                settings: Arc::clone(&edit),
                routes: Arc::default(),
                secrets,
                environment,
            };
            let router = writes(staging).layer(DefaultBodyLimit::disable());
            let Ok(response) = Handle::current().block_on(router.oneshot(request.map(Body::from)));
            Ok((response, edit))
        })
        .await
    }

    pub async fn read(&self) -> Result<Snapshot, ConfigFieldError> {
        let mut client = self.session().await?;
        let (tx, stored) = locked_general(&mut client).await?;
        let mut row = stored.unwrap_or_default();
        let version = self.issued.load(Ordering::Acquire);
        tx.commit().await.map_err(database_error)?;
        Ok(Snapshot {
            version,
            endpoints: row.remove(PASS_THROUGH_FIELD).unwrap_or_default(),
        })
    }

    async fn session(&self) -> Result<Client, ConfigFieldError> {
        self.database
            .as_ref()
            .ok_or(ConfigFieldError::Unavailable)?
            .session()
            .await
            .map_err(|source| ConfigFieldError::Save(ConfigStateError::Database { source }))
    }
}

fn check_header_files(
    request: &Request<Bytes>,
    original: &JsonValue,
    environment: &BTreeMap<String, String>,
) -> Result<(), ConfigFieldError> {
    let [root, ..] = PATHS;
    if (request.uri().path() == root || !original.is_null())
        && let Ok(input) = decode_body(request.body())
    {
        if let Some(headers) = input.headers {
            let values =
                serde_json::to_value(headers).map_err(|_invalid| ConfigFieldError::Internal)?;
            return check_files(&values, environment);
        }
        if request.uri().path() != root {
            return check_files(original, environment);
        }
    }
    Ok(())
}

pub fn routes(writer: Arc<Writer>) -> Router {
    let [endpoints, endpoint, _team] = PATHS;
    Router::new()
        .route(endpoints, post(caller_writes).delete(caller_writes))
        .route(endpoint, post(caller_writes))
        .with_state(writer)
}

async fn caller_writes(State(writer): State<Arc<Writer>>, mut request: Request) -> Response {
    let Some(context) = request.extensions_mut().remove::<AuthContext>() else {
        return PassthroughWriteError::Unauthenticated.into_response();
    };
    let Ok(slot) = Arc::clone(&writer.slots).try_acquire_owned() else {
        return ConfigFieldError::Internal.into_response();
    };
    let limit = max_body_bytes(&request);
    request.extensions_mut().clear();
    let (parts, body) = request.into_parts();
    let buffered = if parts.method == Method::DELETE {
        Bytes::new()
    } else {
        match timeout(Duration::from_secs(30), read_body(body, limit)).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(BufferError::TooLarge { observed })) => {
                return body_too_large_response(observed, limit);
            }
            Ok(Err(BufferError::Unreadable(_))) => return unreadable_body_response(),
            Err(_elapsed) => return StatusCode::REQUEST_TIMEOUT.into_response(),
        }
    };
    let tasks = writer.tasks.clone();
    if tasks.is_closed() {
        return ConfigFieldError::Internal.into_response();
    }
    let input = Request::from_parts(parts, buffered);
    let answer = tasks.spawn(async move {
        let result = writer.run(input, context).await;
        drop(slot);
        result
    });
    answer
        .await
        .unwrap_or(Err(ConfigFieldError::Internal))
        .into_response()
}
