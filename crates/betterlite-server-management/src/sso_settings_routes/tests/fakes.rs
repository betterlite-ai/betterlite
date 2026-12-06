use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header;
use axum::http::{Method, Request, StatusCode};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_repository::config::ConfigError;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredValue};
use betterlite_server_base::audit_events::enums::{AuditAction, AuditTable};
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::auth_context::AuthContext;
use chrono::{DateTime, FixedOffset};
use secrecy::{ExposeSecret as _, SecretString};
use tower::ServiceExt as _;

use super::super::routes;
use super::super::state::{
    ConfigOverlayPort, ConfigOverlayPortError, EnvironmentInvalidationError,
    EnvironmentVariablesStore, SharedRuntimeEnvironment, SsoEnvironment, SsoSettingsDatabase,
    SsoSettingsState, SsoSettingsWriter, StoreModelInDb,
};
use super::super::{GET_SSO_SETTINGS_PATH, UPDATE_SSO_SETTINGS_PATH};
use crate::audit::service::AuditSubmission;
use crate::config_override_support::audit::ConfigOverrideAudit;

const SALT_KEY: &str = "b1661-test-key";

pub(crate) fn cipher() -> DbCipher {
    DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(SALT_KEY.to_owned())),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

pub(crate) fn sealed(cipher: &DbCipher, text: &str) -> String {
    let stored = cipher
        .encrypt_value(
            StoredValue::<()>::Text(SecretString::from(text.to_owned())),
            None,
        )
        .unwrap();
    let StoredValue::Text(sealed) = stored else {
        panic!("a text value seals as text");
    };
    sealed.expose_secret().to_owned()
}

#[derive(Clone, Copy)]
pub(crate) enum Failure {
    Unavailable,
    DatabaseRecord,
    Other,
}

fn table_error(failure: Failure) -> TableError {
    match failure {
        Failure::Unavailable => TableError::Database(DbError::NoDbConnected),
        Failure::DatabaseRecord => TableError::Database(DbError::CreateNull),
        Failure::Other => TableError::MissingRow,
    }
}

pub(crate) struct FakeSso {
    row: Mutex<Option<String>>,
    read_failure: Option<Failure>,
    write_failure: Option<Failure>,
    written: Mutex<Vec<String>>,
}

impl FakeSso {
    pub(crate) fn empty() -> Self {
        Self {
            row: Mutex::new(None),
            read_failure: None,
            write_failure: None,
            written: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn failing_read(failure: Failure) -> Self {
        Self {
            read_failure: Some(failure),
            ..Self::empty()
        }
    }

    pub(crate) fn failing_write(failure: Failure) -> Self {
        Self {
            write_failure: Some(failure),
            ..Self::empty()
        }
    }
}

#[async_trait]
impl SsoSettingsRows for FakeSso {
    async fn stored_sso_settings(&self) -> Result<Option<String>, TableError> {
        if let Some(failure) = self.read_failure {
            return Err(table_error(failure));
        }
        Ok(self
            .row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }
}

#[async_trait]
impl SsoSettingsWriter for FakeSso {
    async fn upsert_sso_settings(&self, sso_settings: &str) -> Result<(), TableError> {
        if let Some(failure) = self.write_failure {
            return Err(table_error(failure));
        }
        self.written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(sso_settings.to_owned());
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = Some(sso_settings.to_owned());
        Ok(())
    }
}

pub(crate) struct FakeEnvironmentVariables {
    row: Mutex<Option<JsonData>>,
    update_failure: Option<Failure>,
    invalidation_failure: Option<String>,
    updated: Mutex<Vec<BTreeMap<String, JsonData>>>,
    invalidations: Mutex<Vec<String>>,
}

impl FakeEnvironmentVariables {
    pub(crate) fn empty() -> Self {
        Self {
            row: Mutex::new(None),
            update_failure: None,
            invalidation_failure: None,
            updated: Mutex::new(Vec::new()),
            invalidations: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn failing_update(failure: Failure) -> Self {
        Self {
            update_failure: Some(failure),
            ..Self::empty()
        }
    }

    pub(crate) fn failing_invalidation(message: &str) -> Self {
        Self {
            invalidation_failure: Some(message.to_owned()),
            ..Self::empty()
        }
    }
}

#[async_trait]
impl EnvironmentVariablesStore for FakeEnvironmentVariables {
    async fn environment_variables(&self) -> Result<Option<JsonData>, ConfigError> {
        Ok(self
            .row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    async fn update_environment_variables(
        &self,
        entries: &BTreeMap<String, JsonData>,
    ) -> Result<(), ConfigError> {
        if let Some(failure) = self.update_failure {
            return Err(ConfigError::Table(table_error(failure)));
        }
        self.updated
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entries.clone());
        Ok(())
    }

    async fn invalidate_environment_variables(&self) -> Result<(), EnvironmentInvalidationError> {
        if let Some(message) = &self.invalidation_failure {
            return Err(EnvironmentInvalidationError {
                message: message.clone(),
            });
        }
        self.invalidations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(String::from("environment_variables"));
        Ok(())
    }
}

pub(crate) struct FakeOverlay {
    result: Result<(), ConfigOverlayPortError>,
    calls: AtomicUsize,
}

impl FakeOverlay {
    pub(crate) fn new(result: Result<(), ConfigOverlayPortError>) -> Self {
        Self {
            result,
            calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ConfigOverlayPort for FakeOverlay {
    async fn reload_config(&self) -> Result<(), ConfigOverlayPortError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.result
    }
}

pub(crate) struct StoreEnabled;

impl StoreModelInDb for StoreEnabled {
    fn enabled(&self) -> bool {
        true
    }
}

pub(crate) struct StoreDisabled;

impl StoreModelInDb for StoreDisabled {
    fn enabled(&self) -> bool {
        false
    }
}

#[derive(Clone, Debug)]
pub(crate) struct CapturedAudit {
    pub(crate) changed_by: Option<String>,
    pub(crate) changed_by_api_key: Option<SecretString>,
    pub(crate) action: AuditAction,
    pub(crate) table: AuditTable,
    pub(crate) object_id: String,
    pub(crate) before: Option<JsonValue>,
    pub(crate) after: Option<JsonValue>,
}

#[derive(Default)]
pub(crate) struct FakeAudit {
    records: Mutex<Vec<CapturedAudit>>,
}

impl ConfigOverrideAudit for FakeAudit {
    fn new_record_id(&self) -> String {
        String::from("audit-record")
    }

    fn record_time(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap()
    }

    fn submit(&self, record: AuditLogRecord) -> AuditSubmission {
        self.records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(CapturedAudit {
                changed_by: record.changed_by,
                changed_by_api_key: record.changed_by_api_key,
                action: record.action,
                table: record.table_name,
                object_id: record.object_id,
                before: record.before_value,
                after: record.updated_values,
            });
        AuditSubmission::Accepted
    }
}

pub(crate) struct Harness {
    pub(crate) sso: Arc<FakeSso>,
    pub(crate) environment_variables: Arc<FakeEnvironmentVariables>,
    pub(crate) audit: Arc<FakeAudit>,
    pub(crate) overlay: Arc<FakeOverlay>,
    pub(crate) state: SsoSettingsState,
    environment: Arc<SharedRuntimeEnvironment>,
}

impl Harness {
    pub(crate) fn new() -> Self {
        Self::build(FakeSso::empty(), FakeEnvironmentVariables::empty())
    }

    pub(crate) fn with_sso(sso: FakeSso) -> Self {
        Self::build(sso, FakeEnvironmentVariables::empty())
    }

    pub(crate) fn with_environment_variables(
        environment_variables: FakeEnvironmentVariables,
    ) -> Self {
        Self::build(FakeSso::empty(), environment_variables)
    }

    fn build(sso: FakeSso, environment_variables: FakeEnvironmentVariables) -> Self {
        let sso = Arc::new(sso);
        let environment_variables = Arc::new(environment_variables);
        let environment = Arc::new(SharedRuntimeEnvironment::default());
        let audit = Arc::new(FakeAudit::default());
        let rows: Arc<dyn SsoSettingsRows> = Arc::clone(&sso);
        let writer: Arc<dyn SsoSettingsWriter> = Arc::clone(&sso);
        let variables: Arc<dyn EnvironmentVariablesStore> = Arc::clone(&environment_variables);
        let shared: Arc<dyn SsoEnvironment> = Arc::clone(&environment);
        let audit_port: Arc<dyn ConfigOverrideAudit> = Arc::clone(&audit);
        let state = SsoSettingsState {
            database: Some(SsoSettingsDatabase {
                rows,
                writer,
                environment_variables: variables,
            }),
            cipher: Arc::new(cipher()),
            environment: shared,
            audit: audit_port,
            store_model_in_db: Arc::new(StoreEnabled),
        };
        Self {
            sso,
            environment_variables,
            audit,
            overlay: Arc::new(FakeOverlay::new(Ok(()))),
            state,
            environment,
        }
    }

    pub(crate) fn set_sso_row(&self, row: &JsonValue) {
        *self.sso.row.lock().unwrap_or_else(PoisonError::into_inner) = Some(row.to_string());
    }

    pub(crate) fn set_environment_variables(&self, row: JsonValue) {
        let data = serde_json::from_value::<JsonData>(row).unwrap();
        *self
            .environment_variables
            .row
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(data);
    }

    pub(crate) fn boot(&self, name: &str, value: &str) {
        let mut runtime = self
            .environment
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        runtime.boot.insert(name.to_owned(), value.to_owned());
    }

    pub(crate) fn environment_values(&self) -> BTreeMap<String, String> {
        self.environment
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .snapshot()
            .values
    }

    pub(crate) fn overlay_calls(&self) -> usize {
        self.overlay.calls.load(Ordering::SeqCst)
    }

    pub(crate) fn written(&self) -> Vec<String> {
        self.sso
            .written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn audit_records(&self) -> Vec<CapturedAudit> {
        self.audit
            .records
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn updated_rows(&self) -> Vec<BTreeMap<String, JsonData>> {
        self.environment_variables
            .updated
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn invalidations(&self) -> Vec<String> {
        self.environment_variables
            .invalidations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn router(&self) -> Router {
        routes(self.state.clone(), Arc::clone(&self.overlay))
    }
}

pub(crate) fn principal(user_id: &str, role: Role) -> Principal {
    Principal {
        principal_type: PrincipalType::Human,
        subject: user_id.to_owned(),
        issuer: None,
        audience: Vec::new(),
        user: Some(UserIdentity {
            id: user_id.to_owned(),
            external_id: None,
            user_name: None,
            email: None,
            display_name: None,
        }),
        organization: None,
        teams: Vec::new(),
        project: None,
        end_user: None,
        roles: vec![role],
        scopes: Vec::new(),
        auth_method: AuthMethod::ApiKey,
        credential_ref: CredentialRef::default(),
        network: NetworkContext::default(),
        source_key: SourceKey(None),
    }
}

pub(crate) fn keyed_principal(user_id: &str, role: Role) -> Principal {
    let mut fields = BTreeMap::new();
    fields.insert(
        "api_key".to_owned(),
        JsonData::String(String::from("sk-b1661")),
    );
    let source_key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let mut resolved = principal(user_id, role);
    resolved.source_key = SourceKey(Some(source_key));
    resolved
}

pub(crate) async fn send(
    router: Router,
    method: Method,
    path: &str,
    body: Option<JsonValue>,
    caller: Option<AuthContext>,
) -> (StatusCode, JsonValue) {
    let mut builder = Request::builder().method(method).uri(path);
    let payload = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let mut request = builder.body(payload).unwrap();
    if let Some(caller) = caller {
        request.extensions_mut().insert(caller);
    }
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value = if bytes.is_empty() {
        JsonValue::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

pub(crate) async fn get(harness: &Harness) -> (StatusCode, JsonValue) {
    send(
        harness.router(),
        Method::GET,
        GET_SSO_SETTINGS_PATH,
        None,
        None,
    )
    .await
}

pub(crate) async fn update(harness: &Harness, body: JsonValue) -> (StatusCode, JsonValue) {
    send(
        harness.router(),
        Method::PATCH,
        UPDATE_SSO_SETTINGS_PATH,
        Some(body),
        None,
    )
    .await
}

pub(crate) fn at(value: &JsonValue, pointer: &str) -> JsonValue {
    value.pointer(pointer).cloned().unwrap_or(JsonValue::Null)
}

pub(crate) fn written_settings(harness: &Harness) -> JsonMap {
    let written = harness.written();
    let last = written.last().unwrap();
    match serde_json::from_str::<JsonValue>(last).unwrap() {
        JsonValue::Object(entries) => entries,
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::String(_)
        | JsonValue::Array(_) => panic!("the stored SSO row is a JSON object"),
    }
}

pub(crate) fn json_text(value: &JsonValue) -> JsonValue {
    match value {
        JsonValue::String(text) => serde_json::from_str(text).unwrap(),
        JsonValue::Null
        | JsonValue::Bool(_)
        | JsonValue::Number(_)
        | JsonValue::Array(_)
        | JsonValue::Object(_) => panic!("the audit value is stored as JSON text"),
    }
}
