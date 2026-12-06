#![cfg(test)]

use std::collections::BTreeMap;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::audit_events::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_secrets::callback_vars::{Transform, transform_callback_vars};
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredCipher};
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackConfig, AuditCallbackFuture, AuditTaskSpawner,
};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::{AuditSettings, ConfiguredAuditSettings};
use betterlite_server_base::audit_events::sink::{AuditClock, AuditRepositoryError};
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};

use crate::team_callback_policy::audit::{TeamAuditWriter, TeamCallbackAudit};
use crate::team_callback_policy::error::{ErrorDetail, HttpFailure};
use crate::team_fields::rows::TeamObjectCache;
use crate::team_logging_controls::caller::LoggingCaller;
use crate::team_logging_controls::disable::{
    DisableCall, DisableDeps, DisableResponse, disable_team_logging,
};
use crate::team_logging_controls::error::{TeamLoggingError, TeamLoggingFailure};
use crate::team_logging_controls::metadata::disable_callbacks;
use crate::team_logging_controls::read::{
    CallbackResponse, ReadCall, ReadDeps, get_team_callbacks,
};
use crate::team_logging_controls::store::{TeamLoggingStore, TeamLoggingStoreError};

const AUDIT_ID: &str = "audit-row-1";
const NOW: &str = "2026-11-21T10:30:00+00:00";

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn value(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn data(text: &str) -> JsonData {
    serde_json::from_str(text).unwrap()
}

fn team_row(text: &str) -> LiteLLMTeamTable {
    LiteLLMTeamTable::try_from(data(text)).unwrap()
}

fn team(team_id: &str, metadata: &str) -> LiteLLMTeamTable {
    team_row(&format!(
        r#"{{"team_id": "{team_id}", "organization_id": "org-1", "metadata": {metadata}, "members_with_roles": [{{"user_id": "u1", "role": "admin"}}], "object_permission": {{"object_permission_id": "op-1"}}}}"#
    ))
}

fn cipher() -> DbCipher {
    StoredCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from("team-logging-salt")),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

fn broken_cipher() -> DbCipher {
    StoredCipher {
        settings: CipherSettings {
            signing_key: None,
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

fn caller(role: Option<UserRole>, user_id: Option<&str>) -> LoggingCaller {
    LoggingCaller {
        user_id: user_id.map(str::to_owned),
        user_role: role,
        team_id: Some("team-1".to_owned()),
        api_key: Some(SecretString::from("hashed-key")),
        metadata: None,
        team_metadata: None,
        team_service_account: false,
    }
}

#[derive(Clone)]
enum StoreFailure {
    Http(HttpFailure),
    Proxy(ProxyException),
    Failed(String),
}

impl StoreFailure {
    fn error(&self) -> TeamLoggingStoreError {
        match self {
            Self::Http(failure) => TeamLoggingStoreError::RaisedHttp(failure.clone()),
            Self::Proxy(exception) => TeamLoggingStoreError::Raised(exception.clone()),
            Self::Failed(message) => TeamLoggingStoreError::Failed {
                message: message.clone(),
            },
        }
    }
}

struct FakeStore {
    team: Option<LiteLLMTeamTable>,
    find_failure: Option<StoreFailure>,
    update_failure: Option<StoreFailure>,
    update_missing: bool,
    written: Mutex<Vec<String>>,
}

fn fake_store(team: Option<LiteLLMTeamTable>) -> FakeStore {
    FakeStore {
        team,
        find_failure: None,
        update_failure: None,
        update_missing: false,
        written: Mutex::new(Vec::new()),
    }
}

impl FakeStore {
    fn written(&self) -> Vec<String> {
        self.written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn metadata_map(metadata: &str) -> BTreeMap<String, JsonData> {
    let parsed: JsonData = serde_json::from_str(metadata).unwrap();
    let JsonData::Object(fields) = parsed else {
        panic!("the endpoint writes a metadata object");
    };
    fields
}

#[async_trait]
impl TeamLoggingStore for FakeStore {
    async fn find_team(
        &self,
        _team_id: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamLoggingStoreError> {
        if let Some(failure) = &self.find_failure {
            return Err(failure.error());
        }
        Ok(self.team.clone())
    }

    async fn update_metadata(
        &self,
        _team_id: &str,
        metadata: &str,
    ) -> Result<Option<LiteLLMTeamTable>, TeamLoggingStoreError> {
        self.written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(metadata.to_owned());
        if let Some(failure) = &self.update_failure {
            return Err(failure.error());
        }
        if self.update_missing {
            return Ok(None);
        }
        let Some(mut updated) = self.team.clone() else {
            return Ok(None);
        };
        updated.fields.base.metadata = Some(metadata_map(metadata));
        Ok(Some(updated))
    }
}

struct RecordingCache {
    events: Arc<Mutex<Vec<String>>>,
    fail: bool,
    teams: Mutex<Vec<LiteLLMTeamTableCachedObj>>,
}

impl RecordingCache {
    fn new(events: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            events,
            fail: false,
            teams: Mutex::new(Vec::new()),
        }
    }

    fn failing(events: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            events,
            fail: true,
            teams: Mutex::new(Vec::new()),
        }
    }

    fn teams(&self) -> Vec<LiteLLMTeamTableCachedObj> {
        self.teams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl TeamObjectCache for RecordingCache {
    async fn store_team(
        &self,
        team_id: &str,
        team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("refresh:{team_id}"));
        if self.fail {
            return Err(InvalidationError::SpendOutOfRange(Decimal::ZERO));
        }
        self.teams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(team.clone());
        Ok(())
    }
}

struct StaticOrgRoles(bool);

#[async_trait]
impl OrgRoles for StaticOrgRoles {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(self.0)
    }
}

fn team_access(org_admin: bool) -> TeamAccess {
    TeamAccess {
        org_roles: Arc::new(StaticOrgRoles(org_admin)),
    }
}

#[derive(Default)]
struct HeldTasks(Mutex<Vec<AuditCallbackFuture>>);

impl AuditTaskSpawner for HeldTasks {
    fn spawn(&self, task: AuditCallbackFuture) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(task);
    }
}

impl HeldTasks {
    fn take(&self) -> Vec<AuditCallbackFuture> {
        mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

struct FixedClock;

impl AuditClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(NOW).unwrap()
    }
}

#[derive(Default)]
struct RecordingWriter(Mutex<Vec<AuditLogRecord>>);

impl RecordingWriter {
    fn rows(&self) -> Vec<AuditLogRecord> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl TeamAuditWriter for RecordingWriter {
    async fn write(&self, record: AuditLogRecord) -> Result<(), AuditRepositoryError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record);
        Ok(())
    }
}

struct FailingWriter;

#[async_trait]
impl TeamAuditWriter for FailingWriter {
    async fn write(&self, _record: AuditLogRecord) -> Result<(), AuditRepositoryError> {
        Err(AuditRepositoryError::Unavailable)
    }
}

struct RecordingSettings {
    events: Arc<Mutex<Vec<String>>>,
}

impl AuditSettings for RecordingSettings {
    fn is_audit_logging_enabled(&self, _explicit: Option<bool>) -> bool {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(String::from("audit"));
        true
    }

    fn audit_log_callbacks(&self) -> &[AuditCallbackConfig] {
        &[]
    }

    fn s3_audit_callback_params(&self) -> Option<&JsonValue> {
        None
    }
}

fn enabled_settings() -> ConfiguredAuditSettings {
    ConfiguredAuditSettings {
        config: Settings {
            store_audit_logs: Some(true),
            store_audit_logs_env: None,
            audit_log_callbacks: Vec::new(),
            s3_audit_callback_params: None,
        },
        callbacks: Vec::new(),
    }
}

fn audit(
    settings: Arc<dyn AuditSettings>,
    writer: Arc<dyn TeamAuditWriter>,
) -> (TeamCallbackAudit, Arc<HeldTasks>) {
    let tasks = Arc::new(HeldTasks::default());
    let spawner: Arc<dyn AuditTaskSpawner> = Arc::<HeldTasks>::clone(&tasks);
    let audit = TeamCallbackAudit {
        settings,
        clock: Arc::new(FixedClock),
        new_id: Arc::new(|| AUDIT_ID.to_owned()),
        writer,
        spawner,
        litellm_proxy_admin_name: Some(String::from("default_user_id")),
    };
    (audit, tasks)
}

fn audit_with_writer(writer: Arc<dyn TeamAuditWriter>) -> (TeamCallbackAudit, Arc<HeldTasks>) {
    let settings: Arc<dyn AuditSettings> = Arc::new(enabled_settings());
    audit(settings, writer)
}

fn audit_recording(
    events: &Arc<Mutex<Vec<String>>>,
    writer: Arc<dyn TeamAuditWriter>,
) -> (TeamCallbackAudit, Arc<HeldTasks>) {
    let settings: Arc<dyn AuditSettings> = Arc::new(RecordingSettings {
        events: Arc::clone(events),
    });
    audit(settings, writer)
}

async fn run_disable(
    store: Option<&FakeStore>,
    access: &TeamAccess,
    cache: &RecordingCache,
    audit: &TeamCallbackAudit,
    caller: &LoggingCaller,
    header: Option<&str>,
    team_id: &str,
    cipher: &DbCipher,
) -> Result<DisableResponse, TeamLoggingError> {
    let store: Option<&dyn TeamLoggingStore> = match store {
        Some(store) => Some(store),
        None => None,
    };
    disable_team_logging(
        &DisableDeps {
            store,
            access,
            cache,
            audit,
        },
        &DisableCall {
            team_id,
            caller,
            litellm_changed_by: header,
        },
        cipher,
    )
    .await
}

async fn run_read(
    store: Option<&FakeStore>,
    access: &TeamAccess,
    caller: &LoggingCaller,
    team_id: &str,
    cipher: &DbCipher,
) -> Result<CallbackResponse, TeamLoggingError> {
    let store: Option<&dyn TeamLoggingStore> = match store {
        Some(store) => Some(store),
        None => None,
    };
    get_team_callbacks(
        &ReadDeps { store, access },
        &ReadCall { team_id, caller },
        cipher,
    )
    .await
}

fn no_db_failure() -> TeamLoggingFailure {
    TeamLoggingFailure::Detail(HttpFailure {
        status: StatusCode::INTERNAL_SERVER_ERROR,
        detail: ErrorDetail::Error {
            error: String::from("No db connected"),
        },
    })
}

fn error_failure(status: StatusCode, message: &str) -> TeamLoggingFailure {
    TeamLoggingFailure::Detail(HttpFailure {
        status,
        detail: ErrorDetail::Error {
            error: message.to_owned(),
        },
    })
}

fn denied_failure() -> TeamLoggingFailure {
    TeamLoggingFailure::Detail(HttpFailure {
        status: StatusCode::FORBIDDEN,
        detail: ErrorDetail::Text(String::from("You do not have access to this team")),
    })
}

fn proxy_failure(message: &str) -> TeamLoggingFailure {
    TeamLoggingFailure::Proxy(ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: String::from("internal_server_error"),
        param: Some(String::from("None")),
        code: ExceptionCode::Status(500),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    }))
}

const METADATA: &str = r#"{"owner": "ops", "logging": [{"callback_name": "langsmith", "callback_vars": {"langsmith_api_key": "ls-1"}}], "callback_settings": {"success_callback": ["langsmith"], "failure_callback": ["datadog"], "callbacks": [], "callback_vars": {"langfuse_secret_key": "sk-1"}}}"#;

mod audit;
mod authorization;
mod disable;
mod errors;
mod postwrite;
mod read;
