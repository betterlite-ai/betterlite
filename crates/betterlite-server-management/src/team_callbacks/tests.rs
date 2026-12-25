#![cfg(test)]

use std::collections::BTreeMap;
use std::mem;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::audit_events::Settings as AuditSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_models::decisions::Json;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{
    Algorithm, CALLBACK_VAR_ENCRYPTED_PREFIX, CipherSettings, OsNonces, StoredCipher,
};
use betterlite_server_base::audit_events::callbacks::{AuditCallbackFuture, AuditTaskSpawner};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::record::AuditLogRecord;
use betterlite_server_base::audit_events::settings::ConfiguredAuditSettings;
use betterlite_server_base::audit_events::sink::{AuditClock, AuditRepositoryError};
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio::runtime::{Builder, Runtime};

use crate::member_request_contracts::callbacks::{
    AddTeamCallback, CallbackSecrets, CallbackType, TeamCallbackMetadata,
};
use crate::team_callback_policy::audit::{TeamAuditWriter, TeamCallbackAudit};
use crate::team_callback_policy::error::{ErrorDetail, HttpFailure, TeamCallbackError};
use crate::team_callbacks::TeamCallbackDeps;
use crate::team_callbacks::add::add_team_callback;
use crate::team_callbacks::cipher::{CallbackVarsCipher, CipherError};
use crate::team_callbacks::delete::delete_team_callback;
use crate::team_callbacks::error::CallbackFailure;
use crate::team_callbacks::store::{StoreError, TeamCallbackStore};
use crate::team_fields::rows::TeamObjectCache;

const TEAM_ID: &str = "team-1";
const SALT_KEY: &str = "team-callbacks-salt";
const FLAGS: FeatureFlags = FeatureFlags {
    otel_v2_enabled: false,
};

fn runtime() -> Runtime {
    Builder::new_current_thread().enable_all().build().unwrap()
}

fn json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn team_row(text: &str) -> LiteLLMTeamTable {
    let data: JsonData = serde_json::from_str(text).unwrap();
    LiteLLMTeamTable::try_from(data).unwrap()
}

fn team_with_metadata(metadata: &str) -> LiteLLMTeamTable {
    let text = format!(
        "{{\"team_id\":\"{TEAM_ID}\",\"organization_id\":\"org-1\",\"members_with_roles\":[{{\"user_id\":\"team-admin\",\"role\":\"admin\"}}],\"metadata\":{metadata},\"object_permission\":{{\"object_permission_id\":\"op-1\"}}}}"
    );
    team_row(&text)
}

fn team() -> LiteLLMTeamTable {
    team_with_metadata(r#"{"owner":"ops"}"#)
}

fn cipher() -> DbCipher {
    StoredCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(SALT_KEY)),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    }
}

// the stored form the row carries: the fixture encrypts metadata the way the endpoint does before a later add reads it
fn sealed_metadata(metadata: &str) -> String {
    let encrypted = cipher().encrypt(&json(metadata)).unwrap();
    serde_json::to_string(&encrypted).unwrap()
}

fn add(name: &str, callback_type: Option<CallbackType>, vars: &[(&str, &str)]) -> AddTeamCallback {
    let secrets: BTreeMap<String, String> = vars
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    AddTeamCallback {
        callback_name: name.to_owned(),
        callback_type,
        callback_vars: CallbackSecrets::from(secrets),
    }
}

fn caller(user_id: &str, role: Option<UserRole>) -> TeamCaller {
    TeamCaller {
        user_id: Some(user_id.to_owned()),
        user_role: role,
        team_id: None,
        team_service_account: false,
    }
}

fn identity(user_id: Option<&str>) -> CallerIdentity {
    CallerIdentity {
        user_id: user_id.map(str::to_owned),
        api_key: None,
        metadata: None,
        team_metadata: None,
    }
}

struct SpyCipher {
    inner: DbCipher,
    decrypts: Mutex<usize>,
}

impl SpyCipher {
    fn new() -> Self {
        Self {
            inner: cipher(),
            decrypts: Mutex::new(0),
        }
    }

    fn decrypts(&self) -> usize {
        *self.decrypts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl CallbackVarsCipher for SpyCipher {
    fn encrypt(&self, metadata: &Json) -> Result<Json, CipherError> {
        self.inner.encrypt(metadata)
    }

    fn decrypt(&self, metadata: &Json) -> Result<Json, CipherError> {
        let mut count = self.decrypts.lock().unwrap_or_else(PoisonError::into_inner);
        *count = count.saturating_add(1);
        drop(count);
        self.inner.decrypt(metadata)
    }

    fn resolve(&self, metadata: &Json) -> Result<TeamCallbackMetadata, TeamCallbackError> {
        self.inner.resolve(metadata)
    }
}

struct FakeStore {
    team: Mutex<Option<LiteLLMTeamTable>>,
    missing: bool,
    query_error: bool,
    writes: Mutex<Vec<String>>,
    order: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl TeamCallbackStore for FakeStore {
    async fn find_team(&self, _team_id: &str) -> Result<Option<LiteLLMTeamTable>, StoreError> {
        self.order
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("find");
        if self.query_error {
            return Err(StoreError::Find {
                source: TeamQueryError::from(DbError::NoDbConnected),
            });
        }
        Ok(self
            .team
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }

    async fn write_metadata(
        &self,
        _team_id: &str,
        metadata_json: &str,
    ) -> Result<Option<LiteLLMTeamTable>, StoreError> {
        self.order
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("update");
        self.writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(metadata_json.to_owned());
        if self.missing {
            return Ok(None);
        }
        let metadata: BTreeMap<String, JsonData> = serde_json::from_str(metadata_json).unwrap();
        let mut row = self
            .team
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .unwrap();
        row.fields.base.metadata = Some(metadata);
        *self.team.lock().unwrap_or_else(PoisonError::into_inner) = Some(row.clone());
        Ok(Some(row))
    }
}

struct FakeCache {
    fail: bool,
    order: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait]
impl TeamObjectCache for FakeCache {
    async fn store_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), InvalidationError> {
        self.order
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("cache");
        if self.fail {
            return Err(InvalidationError::SpendOutOfRange(Decimal::ZERO));
        }
        Ok(())
    }
}

#[derive(Default)]
struct FakeOrgRoles {
    admins: Vec<(String, String)>,
}

#[async_trait]
impl OrgRoles for FakeOrgRoles {
    async fn is_org_admin(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(self
            .admins
            .iter()
            .any(|(admin, organization)| admin == user_id && organization == organization_id))
    }
}

fn access(admins: &[(&str, &str)]) -> TeamAccess {
    TeamAccess {
        org_roles: Arc::new(FakeOrgRoles {
            admins: admins
                .iter()
                .map(|(admin, organization)| ((*admin).to_owned(), (*organization).to_owned()))
                .collect(),
        }),
    }
}

#[derive(Default)]
struct HeldTasks {
    tasks: Mutex<Vec<AuditCallbackFuture>>,
    order: Arc<Mutex<Vec<&'static str>>>,
}

impl AuditTaskSpawner for HeldTasks {
    fn spawn(&self, task: AuditCallbackFuture) {
        self.order
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("audit");
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(task);
    }
}

impl HeldTasks {
    fn take(&self) -> Vec<AuditCallbackFuture> {
        mem::take(&mut *self.tasks.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

struct FixedClock;

impl AuditClock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339("2026-12-06T10:00:00+00:00").unwrap()
    }
}

#[derive(Default)]
struct RecordedRows {
    rows: Mutex<Vec<AuditLogRecord>>,
}

#[async_trait]
impl TeamAuditWriter for RecordedRows {
    async fn write(&self, record: AuditLogRecord) -> Result<(), AuditRepositoryError> {
        self.rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record);
        Ok(())
    }
}

impl RecordedRows {
    fn rows(&self) -> Vec<AuditLogRecord> {
        self.rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn audit(tasks: &Arc<HeldTasks>, rows: &Arc<RecordedRows>) -> TeamCallbackAudit {
    let settings = AuditSettings {
        store_audit_logs: Some(true),
        store_audit_logs_env: None,
        audit_log_callbacks: Vec::new(),
        s3_audit_callback_params: None,
    };
    let spawner: Arc<dyn AuditTaskSpawner> = Arc::<HeldTasks>::clone(tasks);
    let writer: Arc<dyn TeamAuditWriter> = Arc::<RecordedRows>::clone(rows);
    TeamCallbackAudit {
        settings: Arc::new(ConfiguredAuditSettings {
            config: settings,
            callbacks: Vec::new(),
        }),
        clock: Arc::new(FixedClock),
        new_id: Arc::new(|| "audit-1".to_owned()),
        writer,
        spawner,
        litellm_proxy_admin_name: Some("litellm-proxy-admin".to_owned()),
    }
}

struct Fixture {
    store: FakeStore,
    cache: FakeCache,
    cipher: SpyCipher,
    access: TeamAccess,
    audit: TeamCallbackAudit,
    tasks: Arc<HeldTasks>,
    rows: Arc<RecordedRows>,
    order: Arc<Mutex<Vec<&'static str>>>,
}

fn fixture(team: Option<LiteLLMTeamTable>) -> Fixture {
    let order = Arc::new(Mutex::new(Vec::new()));
    let tasks = Arc::new(HeldTasks {
        tasks: Mutex::new(Vec::new()),
        order: Arc::clone(&order),
    });
    let rows = Arc::new(RecordedRows::default());
    Fixture {
        store: FakeStore {
            team: Mutex::new(team),
            missing: false,
            query_error: false,
            writes: Mutex::new(Vec::new()),
            order: Arc::clone(&order),
        },
        cache: FakeCache {
            fail: false,
            order: Arc::clone(&order),
        },
        cipher: SpyCipher::new(),
        access: access(&[]),
        audit: audit(&tasks, &rows),
        tasks,
        rows,
        order,
    }
}

impl Fixture {
    fn only_write(&self) -> String {
        let writes = self
            .store
            .writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        assert_eq!(writes.len(), 1);
        writes[0].clone()
    }

    fn run_audit(&self, runtime: &Runtime) {
        for task in self.tasks.take() {
            runtime.block_on(task);
        }
    }

    fn order(&self) -> Vec<&'static str> {
        self.order
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn deps<'fixture>(
    fixture: &'fixture Fixture,
    caller: &'fixture TeamCaller,
    identity: &'fixture CallerIdentity,
    litellm_changed_by: Option<&'fixture str>,
) -> TeamCallbackDeps<'fixture> {
    let store: &dyn TeamCallbackStore = &fixture.store;
    let cipher: &dyn CallbackVarsCipher = &fixture.cipher;
    let cache: &dyn TeamObjectCache = &fixture.cache;
    TeamCallbackDeps {
        store: Some(store),
        access: &fixture.access,
        cipher,
        cache,
        audit: &fixture.audit,
        flags: FLAGS,
        caller,
        identity,
        litellm_changed_by,
    }
}

// a team admin's add against team-1, the setup most add tests share
fn add_as_team_admin(
    fixture: &Fixture,
    request: &AddTeamCallback,
) -> Result<LiteLLMTeamTable, CallbackFailure> {
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    runtime().block_on(add_team_callback(
        &deps(fixture, &team_admin, &who, None),
        TEAM_ID,
        request,
    ))
}

fn detail_message(failure: &CallbackFailure) -> String {
    match failure {
        CallbackFailure::Http(HttpFailure {
            detail: ErrorDetail::Error { error } | ErrorDetail::Text(error),
            ..
        })
        | CallbackFailure::Internal { message: error, .. }
        | CallbackFailure::Proxy { message: error } => error.clone(),
    }
}

fn http_status(failure: &CallbackFailure) -> Option<StatusCode> {
    match failure {
        CallbackFailure::Http(HttpFailure { status, .. }) => Some(*status),
        CallbackFailure::Proxy { .. } | CallbackFailure::Internal { .. } => None,
    }
}

#[test]
fn no_database_500_both_routes() {
    let fixture = fixture(None);
    let admin = caller("admin", Some(UserRole::ProxyAdmin));
    let who = identity(Some("admin"));
    let runtime = runtime();
    let request = add("langfuse", Some(CallbackType::Success), &[]);
    let without_store = TeamCallbackDeps {
        store: None,
        ..deps(&fixture, &admin, &who, None)
    };
    let added = runtime.block_on(add_team_callback(&without_store, TEAM_ID, &request));
    let deleted = runtime.block_on(delete_team_callback(&without_store, TEAM_ID, "langfuse"));
    let expected = CallbackFailure::database_not_connected();
    assert_eq!(added.unwrap_err(), expected);
    assert_eq!(deleted.unwrap_err(), expected);
    assert_eq!(
        detail_message(&expected),
        "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"
    );
}

#[test]
fn unknown_team_admin_add400_delete404() {
    let fixture = fixture(None);
    let admin = caller("admin", Some(UserRole::ProxyAdmin));
    let who = identity(Some("admin"));
    let runtime = runtime();
    let request = add("langfuse", Some(CallbackType::Success), &[]);
    let added = runtime
        .block_on(add_team_callback(
            &deps(&fixture, &admin, &who, None),
            "team-9",
            &request,
        ))
        .unwrap_err();
    let deleted = runtime
        .block_on(delete_team_callback(
            &deps(&fixture, &admin, &who, None),
            "team-9",
            "langfuse",
        ))
        .unwrap_err();
    assert_eq!(http_status(&added), Some(StatusCode::BAD_REQUEST));
    assert_eq!(http_status(&deleted), Some(StatusCode::NOT_FOUND));
    assert_eq!(detail_message(&added), "Team id = team-9 does not exist.");
    assert_eq!(detail_message(&deleted), "Team id = team-9 does not exist.");
    assert_eq!(fixture.store.writes.lock().unwrap().len(), 0);
}

#[test]
fn unknown_team_nonadmin_indistinguishable403() {
    let fixture = fixture(None);
    let user = caller("user-1", Some(UserRole::InternalUser));
    let who = identity(Some("user-1"));
    let runtime = runtime();
    let request = add("langfuse", Some(CallbackType::Success), &[]);
    let added = runtime
        .block_on(add_team_callback(
            &deps(&fixture, &user, &who, None),
            "team-9",
            &request,
        ))
        .unwrap_err();
    let deleted = runtime
        .block_on(delete_team_callback(
            &deps(&fixture, &user, &who, None),
            "team-9",
            "langfuse",
        ))
        .unwrap_err();
    assert_eq!(http_status(&added), Some(StatusCode::FORBIDDEN));
    assert_eq!(
        detail_message(&added),
        "You do not have access to this team"
    );
    assert_eq!(http_status(&deleted), Some(StatusCode::FORBIDDEN));
    assert_eq!(
        detail_message(&deleted),
        "You do not have access to this team"
    );
    assert_eq!(added, deleted);
}

#[test]
fn same_team_org_and_team_admin_allowed() {
    let runtime = runtime();
    let request = add(
        "langfuse",
        Some(CallbackType::Success),
        &[("langfuse_host", "https://lf.example")],
    );
    let org_fixture = fixture(Some(team()));
    let org_admin = caller("org-admin", Some(UserRole::OrgAdmin));
    let org_identity = identity(Some("org-admin"));
    let org_access = access(&[("org-admin", "org-1")]);
    let mut org_deps = deps(&org_fixture, &org_admin, &org_identity, None);
    org_deps.access = &org_access;
    let added = runtime
        .block_on(add_team_callback(&org_deps, TEAM_ID, &request))
        .unwrap();
    assert!(added.fields.base.metadata.is_some());

    let team_fixture = fixture(Some(team()));
    let stored = add_as_team_admin(&team_fixture, &request).unwrap();
    assert!(stored.fields.base.metadata.is_some());
}

#[test]
fn unrelated_caller_denied_before_decrypt() {
    let metadata = sealed_metadata(
        r#"{"owner":"ops","logging":[{"callback_name":"langsmith","callback_type":"success","callback_vars":{"langsmith_project":"proj"}}]}"#,
    );
    let fixture = fixture(Some(team_with_metadata(&metadata)));
    let user = caller("user-1", Some(UserRole::InternalUser));
    let who = identity(Some("user-1"));
    let runtime = runtime();
    // newrelic rejects this request before it could ever reach the metadata
    let request = add(
        "newrelic",
        Some(CallbackType::Success),
        &[("newrelic_api_key", "nr-key")],
    );
    let denied = runtime
        .block_on(add_team_callback(
            &deps(&fixture, &user, &who, None),
            TEAM_ID,
            &request,
        ))
        .unwrap_err();
    assert_eq!(http_status(&denied), Some(StatusCode::FORBIDDEN));
    assert_eq!(fixture.cipher.decrypts(), 0);
    assert_eq!(fixture.store.writes.lock().unwrap().len(), 0);

    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let team_identity = identity(Some("team-admin"));
    let rejected = runtime
        .block_on(add_team_callback(
            &deps(&fixture, &team_admin, &team_identity, None),
            TEAM_ID,
            &request,
        ))
        .unwrap_err();
    assert_eq!(http_status(&rejected), Some(StatusCode::BAD_REQUEST));
    assert!(detail_message(&rejected).contains("LITELLM_OTEL_V2"));
    assert_eq!(fixture.cipher.decrypts(), 0);
    assert_eq!(fixture.store.writes.lock().unwrap().len(), 0);
}

#[test]
fn validation_before_scope_before_family() {
    let metadata = sealed_metadata(
        r#"{"owner":"ops","logging":[{"callback_name":"langfuse_otel","callback_type":"success","callback_vars":{"langfuse_span_scope":"full"}},{"callback_name":"langsmith","callback_type":"success","callback_vars":{"langsmith_project":"proj"}}]}"#,
    );
    let fixture = fixture(Some(team_with_metadata(&metadata)));
    let invalid = add(
        "newrelic",
        Some(CallbackType::Success),
        &[
            ("newrelic_api_key", "nr-key"),
            ("langfuse_span_scope", "llm_only"),
            ("langsmith_project", "other"),
        ],
    );
    let rejected = add_as_team_admin(&fixture, &invalid).unwrap_err();
    assert_eq!(http_status(&rejected), Some(StatusCode::BAD_REQUEST));
    assert!(
        detail_message(&rejected)
            .contains("langfuse_span_scope applies to the langfuse_otel callback only")
    );

    let conflicting = add(
        "langfuse_otel",
        Some(CallbackType::Success),
        &[
            ("langfuse_span_scope", "llm_only"),
            ("langsmith_project", "other"),
        ],
    );
    let refused = add_as_team_admin(&fixture, &conflicting).unwrap_err();
    assert_eq!(http_status(&refused), Some(StatusCode::BAD_REQUEST));
    assert!(detail_message(&refused).contains("langfuse_span_scope is already set to 'full'"));
    assert_eq!(fixture.store.writes.lock().unwrap().len(), 0);
}

#[test]
fn proxy_admin_family_exemption_not_span_exemption() {
    let metadata = sealed_metadata(
        r#"{"owner":"ops","logging":[{"callback_name":"langfuse_otel","callback_type":"success","callback_vars":{"langfuse_span_scope":"full"}},{"callback_name":"langsmith","callback_type":"success","callback_vars":{"langsmith_project":"proj"}}]}"#,
    );
    let fixture = fixture(Some(team_with_metadata(&metadata)));
    let admin = caller("admin", Some(UserRole::ProxyAdmin));
    let who = identity(Some("admin"));
    let runtime = runtime();
    let family_change = add(
        "langsmith",
        Some(CallbackType::Failure),
        &[("langsmith_project", "other")],
    );
    let added = runtime
        .block_on(add_team_callback(
            &deps(&fixture, &admin, &who, None),
            TEAM_ID,
            &family_change,
        ))
        .unwrap();
    assert!(added.fields.base.metadata.is_some());

    let span_change = add(
        "langfuse_otel",
        Some(CallbackType::Failure),
        &[("langfuse_span_scope", "llm_only")],
    );
    let rejected = runtime
        .block_on(add_team_callback(
            &deps(&fixture, &admin, &who, None),
            TEAM_ID,
            &span_change,
        ))
        .unwrap_err();
    assert_eq!(http_status(&rejected), Some(StatusCode::BAD_REQUEST));
    assert!(detail_message(&rejected).contains("langfuse_span_scope is already set to 'full'"));
}

#[test]
fn exact_pair_duplicate_error_fields() {
    let metadata = sealed_metadata(
        r#"{"owner":"ops","logging":[{"callback_name":"langfuse","callback_type":"success","callback_vars":{"langfuse_host":"https://lf"}}]}"#,
    );
    let fixture = fixture(Some(team_with_metadata(&metadata)));
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    let runtime = runtime();
    let request = add(
        "langfuse",
        Some(CallbackType::Success),
        &[("langfuse_host", "https://lf")],
    );
    let failure = runtime
        .block_on(add_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            &request,
        ))
        .unwrap_err();
    assert_eq!(
        failure,
        CallbackFailure::Proxy {
            message: "callback_name = langfuse already exists in team_callback_settings, for team_id = team-1 and event = success".to_owned(),
        }
    );
    assert_eq!(
        failure.proxy_fields(),
        Some(("bad_request_error", "callback_name"))
    );
    assert_eq!(fixture.store.writes.lock().unwrap().len(), 0);
}

#[test]
fn different_event_same_callback_allowed() {
    let metadata = sealed_metadata(
        r#"{"owner":"ops","logging":[{"callback_name":"langfuse","callback_type":"success","callback_vars":{"langfuse_host":"https://lf"}}]}"#,
    );
    let fixture = fixture(Some(team_with_metadata(&metadata)));
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    let runtime = runtime();
    let request = add(
        "langfuse",
        Some(CallbackType::Failure),
        &[("langfuse_host", "https://lf")],
    );
    runtime
        .block_on(add_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            &request,
        ))
        .unwrap();
    let written = json(&fixture.only_write());
    let Json::Object(fields) = &written else {
        panic!("the written metadata is an object");
    };
    let Json::List(entries) = fields.get("logging").unwrap() else {
        panic!("logging stays a list");
    };
    assert_eq!(entries.len(), 2);
    assert_ne!(entries[0], entries[1]);
}

#[test]
fn add_encrypts_before_write_and_includes_permission() {
    let fixture = fixture(Some(team()));
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    let runtime = runtime();
    let request = add(
        "langfuse",
        Some(CallbackType::Success),
        &[("langfuse_secret_key", "sk-secret")],
    );
    let updated = runtime
        .block_on(add_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            &request,
        ))
        .unwrap();
    let written = fixture.only_write();
    assert!(written.contains(CALLBACK_VAR_ENCRYPTED_PREFIX));
    assert!(!written.contains("sk-secret"));
    assert!(updated.fields.object_permission.is_some());
}

#[test]
fn add_missing_update_row400() {
    let mut fixture = fixture(Some(team()));
    fixture.store.missing = true;
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    let runtime = runtime();
    let request = add("langfuse", Some(CallbackType::Success), &[]);
    let failure = runtime
        .block_on(add_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            &request,
        ))
        .unwrap_err();
    assert_eq!(http_status(&failure), Some(StatusCode::BAD_REQUEST));
    assert_eq!(
        detail_message(&failure),
        "Team id = team-1 does not exist. Please use a different team id."
    );
}

#[test]
fn cache_then_audit_with_changed_by() {
    let fixture = fixture(Some(team()));
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    let runtime = runtime();
    let request = add("langfuse", Some(CallbackType::Success), &[]);
    runtime
        .block_on(add_team_callback(
            &deps(&fixture, &team_admin, &who, Some("ops-bot")),
            TEAM_ID,
            &request,
        ))
        .unwrap();
    assert_eq!(fixture.order(), vec!["find", "update", "cache", "audit"]);
    fixture.run_audit(&runtime);
    let rows = fixture.rows.rows();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].changed_by.as_deref(), Some("ops-bot"));
    assert_eq!(rows[0].object_id, TEAM_ID);
}

#[test]
fn postwrite_failure_keeps_row() {
    let mut fixture = fixture(Some(team()));
    fixture.cache.fail = true;
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    let runtime = runtime();
    let request = add("langfuse", Some(CallbackType::Success), &[]);
    let failure = runtime
        .block_on(add_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            &request,
        ))
        .unwrap_err();
    let CallbackFailure::Internal { message, param } = &failure else {
        panic!("a refresh failure is the catch-all 500");
    };
    assert!(message.starts_with("Internal Server Error, "));
    assert_eq!(param, "None");
    assert_eq!(fixture.store.writes.lock().unwrap().len(), 1);
    assert!(fixture.rows.rows().is_empty());
}

const TWO_EVENTS: &str = r#"{"owner":"ops","logging":[{"callback_name":"langfuse","callback_type":"success","callback_vars":{"langfuse_host":"https://lf"}},{"callback_name":"langfuse","callback_type":"failure","callback_vars":{"langfuse_host":"https://lf"}},{"callback_name":"langsmith","callback_type":"success","callback_vars":{"langsmith_project":"proj","langsmith_api_key":"sk-ls"}},"malformed"]}"#;

#[test]
fn delete_all_matching_events_preserves_other_entries() {
    let fixture = fixture(Some(team_with_metadata(&sealed_metadata(TWO_EVENTS))));
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    let runtime = runtime();
    runtime
        .block_on(delete_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            "langfuse",
        ))
        .unwrap();
    let written = json(&fixture.only_write());
    let Json::Object(fields) = &written else {
        panic!("the written metadata is an object");
    };
    assert_eq!(fields.get("owner"), Some(&Json::Text("ops".to_owned())));
    let Json::List(entries) = fields.get("logging").unwrap() else {
        panic!("logging stays a list");
    };
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].clone(), Json::Text("malformed".to_owned()));
    let Json::Object(langsmith) = &entries[0] else {
        panic!("the surviving callback is an object");
    };
    assert_eq!(
        langsmith.get("callback_name"),
        Some(&Json::Text("langsmith".to_owned()))
    );
}

#[test]
fn legacy_shape_missing_callback404() {
    let metadata = r#"{"callback_settings":{"success_callback":["langfuse"],"failure_callback":[],"callbacks":[],"callback_vars":{}}}"#;
    let fixture = fixture(Some(team_with_metadata(metadata)));
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    let runtime = runtime();
    let failure = runtime
        .block_on(delete_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            "langfuse",
        ))
        .unwrap_err();
    assert_eq!(http_status(&failure), Some(StatusCode::NOT_FOUND));
    assert_eq!(
        detail_message(&failure),
        "callback_name = langfuse is not registered for team_id = team-1."
    );
    assert_eq!(fixture.store.writes.lock().unwrap().len(), 0);
}

#[test]
fn delete_encrypts_remaining_values() {
    // the row is read back as plaintext, so the surviving credential must be sealed by this delete
    let fixture = fixture(Some(team_with_metadata(TWO_EVENTS)));
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    let runtime = runtime();
    runtime
        .block_on(delete_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            "langfuse",
        ))
        .unwrap();
    let written = fixture.only_write();
    assert!(written.contains(CALLBACK_VAR_ENCRYPTED_PREFIX));
    assert!(!written.contains("sk-ls"));
    assert!(written.contains("proj"));
}

#[test]
fn delete_missing_update_row404() {
    let mut fixture = fixture(Some(team_with_metadata(&sealed_metadata(TWO_EVENTS))));
    fixture.store.missing = true;
    let team_admin = caller("team-admin", Some(UserRole::InternalUser));
    let who = identity(Some("team-admin"));
    let runtime = runtime();
    let failure = runtime
        .block_on(delete_team_callback(
            &deps(&fixture, &team_admin, &who, None),
            TEAM_ID,
            "langfuse",
        ))
        .unwrap_err();
    assert_eq!(http_status(&failure), Some(StatusCode::NOT_FOUND));
    assert_eq!(
        detail_message(&failure),
        "Team id = team-1 does not exist. Error removing team callback"
    );
}

#[test]
fn facts_name_each_exception_and_its_status() {
    let http = CallbackFailure::Http(HttpFailure {
        status: StatusCode::BAD_REQUEST,
        detail: ErrorDetail::Error {
            error: "bad input".to_owned(),
        },
    });
    let facts = http.facts();
    assert_eq!(facts.class_name, "HTTPException");
    assert_eq!(facts.message.as_deref(), Some("bad input"));
    assert_eq!(facts.status_code, Some(400));
    assert_eq!(facts.response_status_code, Some(400));
    let proxy = CallbackFailure::Proxy {
        message: "duplicate".to_owned(),
    };
    assert_eq!(proxy.facts().class_name, "ProxyException");
    assert_eq!(proxy.facts().status_code, Some(400));
    let internal = CallbackFailure::Internal {
        message: "boom".to_owned(),
        param: "None".to_owned(),
    };
    assert_eq!(internal.facts().class_name, "Exception");
    assert_eq!(internal.facts().status_code, None);
}

mod cases;
