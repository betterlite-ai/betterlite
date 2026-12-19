#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::future::pending;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Request, StatusCode};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_key_lookup::{key_identity, key_roles};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::mcp_toolset_storage::table::Patch;
use betterlite_config::sections::mcp_toolset_storage::{
    MCPToolset, MCPToolsetStorageError, MCPToolsetTool, NewMCPToolsetRequest, ToolsetLookup,
    UpdateMCPToolsetRequest,
};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::diagnostics::{DriverError, PoolFailure};
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::otel::legacy_policy::span_time::SpanTime;
use betterlite_logging::otel::service::management::ManagementPayload;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use chrono::{DateTime, FixedOffset};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_postgres::error::SqlState;
use tower::ServiceExt as _;

use crate::mcp_toolsets_and_sessions::models::{
    MCPGatewaySession, MCPGatewaySessionGroupCount, MCPGatewaySessionsResponse,
    SessionsTerminateResponse,
};
use crate::mcp_toolsets_and_sessions::ports::{
    GrantedToolsetIds, ManagementSpanHooks, McpToolsetStore, SessionReport, SessionTermination,
    SpanHookKind, ToolsetCacheInvalidator,
};
use crate::mcp_toolsets_and_sessions::{
    RequestParentSpan, SessionState, SpanEffects, ToolsetState, session_routes, toolset_routes,
};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_guardrails::failure_hook::ports::Clock;

pub(crate) const ADMIN_KEY: &str = r#"{"user_id":"test-admin","user_role":"proxy_admin"}"#;
pub(crate) const VIEWER_KEY: &str = r#"{"user_id":"test-viewer","user_role":"proxy_admin_viewer"}"#;
pub(crate) const USER_KEY: &str = r#"{"user_id":"test-user","user_role":"internal_user"}"#;
pub(crate) const NO_ROLE_KEY: &str = r#"{"user_id":"test-nobody"}"#;
pub(crate) const NO_USER_KEY: &str = r#"{"user_role":"proxy_admin"}"#;
pub(crate) const HEADER_ADMIN_KEY: &str = r#"{"user_id":"test-admin","user_role":"proxy_admin","metadata":{"allow_litellm_changed_by_header":true}}"#;
pub(crate) const TEAM_HEADER_ADMIN_KEY: &str = r#"{"user_id":"test-admin","user_role":"proxy_admin","team_metadata":{"allow_litellm_changed_by_header":true}}"#;
pub(crate) const VIEWER_PERMISSION_KEY: &str = r#"{"user_id":"test-viewer","user_role":"proxy_admin_viewer","object_permission":{"object_permission_id":"perm-1","mcp_toolsets":["toolset-b","toolset-a"]}}"#;
pub(crate) const VIEWER_EMPTY_PERMISSION_KEY: &str = r#"{"user_id":"test-viewer","user_role":"proxy_admin_viewer","object_permission":{"object_permission_id":"perm-1","mcp_toolsets":[]}}"#;
pub(crate) const VIEWER_NULL_PERMISSION_KEY: &str = r#"{"user_id":"test-viewer","user_role":"proxy_admin_viewer","object_permission":{"object_permission_id":"perm-1","mcp_toolsets":null}}"#;
pub(crate) const VIEWER_NO_TOOLSETS_PERMISSION_KEY: &str = r#"{"user_id":"test-viewer","user_role":"proxy_admin_viewer","object_permission":{"object_permission_id":"perm-1"}}"#;

fn key(fields: &str) -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).unwrap()
}

// A caller whose principal roles are the ones the auth pipeline derives from the key's role
pub(crate) fn context(fields: &str) -> AuthContext {
    let auth = key(fields);
    let roles = serde_json::to_string(&key_roles(key_identity(&auth).user_role)).unwrap();
    let raw = format!(
        r#"{{"principal_type":"human","subject":"caller","roles":{roles},"auth_method":"api_key"}}"#
    );
    let mut principal: Principal = serde_json::from_str(&raw).unwrap();
    principal.source_key = SourceKey(Some(auth));
    AuthContext { principal }
}

pub(crate) fn admin() -> AuthContext {
    context(ADMIN_KEY)
}

pub(crate) fn viewer() -> AuthContext {
    context(VIEWER_KEY)
}

pub(crate) fn user() -> AuthContext {
    context(USER_KEY)
}

pub(crate) fn no_role() -> AuthContext {
    context(NO_ROLE_KEY)
}

pub(crate) fn stored_toolset(toolset_id: &str, toolset_name: &str) -> MCPToolset {
    MCPToolset {
        toolset_id: toolset_id.to_owned(),
        toolset_name: toolset_name.to_owned(),
        description: Some(String::from("a toolset")),
        tools: vec![MCPToolsetTool {
            server_id: String::from("test-srv-1"),
            tool_name: String::from("search"),
        }],
        created_at: None,
        created_by: Some(String::from("test-admin")),
        updated_at: None,
        updated_by: Some(String::from("test-admin")),
    }
}

fn driver_error() -> DriverError {
    let driver = "x=y".parse::<tokio_postgres::Config>().unwrap_err();
    DriverError { driver }
}

// The UniqueViolation toolset_db.py turns into the 409, built without a database connection
pub(crate) fn duplicate_name_error() -> MCPToolsetStorageError {
    MCPToolsetStorageError::Table(TableError::Database(DbError::UniqueViolation {
        constraint: Some(String::from("LiteLLM_MCPToolsetTable_toolset_name_key")),
        source: driver_error(),
    }))
}

// A pool that hands out no connection: LiteLLM's service-unavailable class
pub(crate) fn pool_unavailable_error() -> MCPToolsetStorageError {
    MCPToolsetStorageError::Table(TableError::Database(DbError::Pool {
        source: PoolFailure {
            driver: deadpool_postgres::PoolError::Closed,
        },
    }))
}

// A driver transport failure: the database connection went away mid-query
pub(crate) fn transport_unavailable_error() -> MCPToolsetStorageError {
    MCPToolsetStorageError::Table(TableError::Database(DbError::Backend {
        source: driver_error(),
    }))
}

// A SQLSTATE error whose driver error carries no server message, so no outage keyword can match
pub(crate) fn sql_state_error(code: SqlState) -> MCPToolsetStorageError {
    MCPToolsetStorageError::Table(TableError::Database(DbError::SqlState {
        code,
        constraint: None,
        source: driver_error(),
    }))
}

// A listener that answers the startup with an ErrorResponse yields the real driver error LiteLLM sees
async fn server_error(code: &str, message: &str) -> MCPToolsetStorageError {
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("fake postgres listener");
    let address = listener.local_addr().expect("fake postgres address");
    let payload = error_response(code, message);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let (socket, _) = listener.accept().await.expect("fake postgres accept");
        reply_with_error(socket, payload).await;
    });
    let dsn = format!("host=127.0.0.1 port={} user=toolset", address.port());
    let Err(driver) = tokio_postgres::connect(&dsn, tokio_postgres::NoTls).await else {
        panic!("the fake postgres server never completes a startup");
    };
    if let Some(result) = tasks.join_next().await {
        result.expect("the fake postgres task");
    }
    MCPToolsetStorageError::Table(TableError::Database(backend::<Infallible>(driver)))
}

async fn reply_with_error(mut socket: TcpStream, payload: Vec<u8>) {
    let mut length = [0_u8; 4];
    socket
        .read_exact(&mut length)
        .await
        .expect("startup message length");
    let size = u32::from_be_bytes(length);
    let body_size = usize::try_from(size.saturating_sub(4)).expect("startup message size");
    let mut startup = vec![0_u8; body_size];
    socket
        .read_exact(&mut startup)
        .await
        .expect("startup message body");
    socket.write_all(&payload).await.expect("error response");
}

fn error_response(code: &str, message: &str) -> Vec<u8> {
    let mut body = Vec::new();
    for (kind, value) in [
        (b'S', "FATAL"),
        (b'V', "FATAL"),
        (b'C', code),
        (b'M', message),
    ] {
        body.push(kind);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut payload = vec![b'E'];
    let size = u32::try_from(body.len().saturating_add(4)).expect("error response length");
    payload.extend_from_slice(&size.to_be_bytes());
    payload.extend_from_slice(&body);
    payload
}

#[derive(Clone, Default)]
pub(crate) struct Journal(Arc<Mutex<Vec<String>>>);

impl Journal {
    pub(crate) fn record(&self, event: String) {
        self.0.lock().unwrap().push(event);
    }

    pub(crate) fn entries(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

// The configured management span logger as the routes see it: the route, the exception, whether a parent arrived and the payload's times
pub(crate) struct RecordingSpanHooks {
    journal: Journal,
    times: Mutex<Vec<(SpanTime, SpanTime)>>,
}

impl RecordingSpanHooks {
    pub(crate) fn new(journal: Journal) -> Arc<Self> {
        Arc::new(Self {
            journal,
            times: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn times(&self) -> Vec<(SpanTime, SpanTime)> {
        self.times.lock().unwrap().clone()
    }

    fn note(&self, kind: &str, payload: &ManagementPayload, parent: Option<&LiveSpan>) {
        self.journal.record(format!(
            "{kind}:{}:exception={}:parent={}",
            payload.route,
            payload.exception.is_some(),
            parent.is_some()
        ));
        self.times
            .lock()
            .unwrap()
            .push((payload.start_time, payload.end_time));
    }
}

#[async_trait]
impl ManagementSpanHooks for RecordingSpanHooks {
    async fn record(
        &self,
        kind: SpanHookKind,
        payload: &ManagementPayload,
        parent: Option<&LiveSpan>,
    ) {
        let label = match kind {
            SpanHookKind::Success => "span.success",
            SpanHookKind::Failure => "span.failure",
        };
        self.note(label, payload, parent);
    }
}

// A clock the wrapper reads, so the span's timestamps are the test's and not the wall clock's
pub(crate) struct FakeClock(pub(crate) DateTime<FixedOffset>);

impl Clock for FakeClock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.0
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CreateBehavior {
    Auto,
    Duplicate,
    Fails,
    ToolsFails,
    Unavailable,
    ServerError {
        code: &'static str,
        message: &'static str,
    },
    SqlState,
    Pending,
}

#[derive(Clone, Copy)]
pub(crate) enum UpdateBehavior {
    Auto,
    Missing,
    Duplicate,
    Fails,
    Unavailable,
}

#[derive(Clone, Copy)]
pub(crate) enum GetBehavior {
    Auto,
    Fails,
    Unavailable,
}

#[derive(Clone, Copy)]
pub(crate) enum DeleteBehavior {
    Auto,
    Missing,
    Fails,
    Unavailable,
}

#[derive(Clone)]
pub(crate) struct CreateCall {
    pub(crate) data: NewMCPToolsetRequest,
    pub(crate) touched_by: String,
}

#[derive(Clone)]
pub(crate) struct UpdateCall {
    pub(crate) data: UpdateMCPToolsetRequest,
    pub(crate) touched_by: String,
}

pub(crate) struct FakeToolsetStore {
    journal: Journal,
    rows: Mutex<BTreeMap<String, MCPToolset>>,
    listed_rows: Mutex<Vec<MCPToolset>>,
    create_behavior: Mutex<CreateBehavior>,
    update_behavior: Mutex<UpdateBehavior>,
    get_behavior: Mutex<GetBehavior>,
    delete_behavior: Mutex<DeleteBehavior>,
    created: Mutex<Vec<CreateCall>>,
    updated: Mutex<Vec<UpdateCall>>,
    listed: Mutex<Vec<Option<Vec<String>>>>,
}

impl FakeToolsetStore {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            rows: Mutex::new(BTreeMap::new()),
            listed_rows: Mutex::new(Vec::new()),
            create_behavior: Mutex::new(CreateBehavior::Auto),
            update_behavior: Mutex::new(UpdateBehavior::Auto),
            get_behavior: Mutex::new(GetBehavior::Auto),
            delete_behavior: Mutex::new(DeleteBehavior::Auto),
            created: Mutex::new(Vec::new()),
            updated: Mutex::new(Vec::new()),
            listed: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn seed(&self, toolset: MCPToolset) {
        self.rows
            .lock()
            .unwrap()
            .insert(toolset.toolset_id.clone(), toolset.clone());
        self.listed_rows.lock().unwrap().push(toolset);
    }

    pub(crate) fn create_with(&self, behavior: CreateBehavior) {
        *self.create_behavior.lock().unwrap() = behavior;
    }

    pub(crate) fn update_with(&self, behavior: UpdateBehavior) {
        *self.update_behavior.lock().unwrap() = behavior;
    }

    pub(crate) fn get_with(&self, behavior: GetBehavior) {
        *self.get_behavior.lock().unwrap() = behavior;
    }

    pub(crate) fn delete_with(&self, behavior: DeleteBehavior) {
        *self.delete_behavior.lock().unwrap() = behavior;
    }

    pub(crate) fn created(&self) -> Vec<CreateCall> {
        self.created.lock().unwrap().clone()
    }

    pub(crate) fn updated(&self) -> Vec<UpdateCall> {
        self.updated.lock().unwrap().clone()
    }

    pub(crate) fn listed(&self) -> Vec<Option<Vec<String>>> {
        self.listed.lock().unwrap().clone()
    }
}

fn created_row(data: &NewMCPToolsetRequest) -> MCPToolset {
    MCPToolset {
        description: data.description.clone(),
        tools: data.tools.clone(),
        ..stored_toolset("test-toolset-1", &data.toolset_name)
    }
}

fn updated_toolset(data: &UpdateMCPToolsetRequest) -> MCPToolset {
    let stored = stored_toolset(&data.toolset_id, "test-tools");
    match &data.toolset_name {
        Patch::Set(name) => MCPToolset {
            toolset_name: name.clone(),
            ..stored
        },
        Patch::Keep | Patch::Clear => stored,
    }
}

fn store_failure() -> MCPToolsetStorageError {
    MCPToolsetStorageError::Table(TableError::MissingRow)
}

#[async_trait]
impl McpToolsetStore for FakeToolsetStore {
    async fn create(
        &self,
        data: &NewMCPToolsetRequest,
        touched_by: &str,
    ) -> Result<MCPToolset, MCPToolsetStorageError> {
        self.journal.record(String::from("store.create"));
        self.created.lock().unwrap().push(CreateCall {
            data: data.clone(),
            touched_by: touched_by.to_owned(),
        });
        let behavior = *self.create_behavior.lock().unwrap();
        match behavior {
            CreateBehavior::Auto => Ok(created_row(data)),
            CreateBehavior::Duplicate => Err(duplicate_name_error()),
            CreateBehavior::Fails => Err(store_failure()),
            CreateBehavior::ToolsFails => Err(MCPToolsetStorageError::Tools(
                serde_json::from_str::<MCPToolsetTool>("{").unwrap_err(),
            )),
            CreateBehavior::Unavailable => Err(pool_unavailable_error()),
            CreateBehavior::ServerError { code, message } => Err(server_error(code, message).await),
            CreateBehavior::SqlState => Err(sql_state_error(SqlState::UNDEFINED_TABLE)),
            CreateBehavior::Pending => pending().await,
        }
    }

    async fn list(&self, toolset_ids: Option<&[String]>) -> Vec<MCPToolset> {
        let ids = toolset_ids.map(<[String]>::to_vec);
        let label = ids
            .as_ref()
            .map_or_else(|| String::from("*"), |selected| selected.join(","));
        self.journal.record(format!("store.list:{label}"));
        self.listed.lock().unwrap().push(ids.clone());
        self.listed_rows
            .lock()
            .unwrap()
            .clone()
            .into_iter()
            .filter(|row| {
                ids.as_ref()
                    .is_none_or(|wanted| wanted.contains(&row.toolset_id))
            })
            .collect()
    }

    async fn get(&self, toolset_id: &str) -> ToolsetLookup {
        self.journal.record(format!("store.get:{toolset_id}"));
        let behavior = *self.get_behavior.lock().unwrap();
        match behavior {
            GetBehavior::Auto => Ok(self.rows.lock().unwrap().get(toolset_id).cloned()),
            GetBehavior::Fails => Err(store_failure()),
            GetBehavior::Unavailable => Err(transport_unavailable_error()),
        }
    }

    async fn update(
        &self,
        data: &UpdateMCPToolsetRequest,
        touched_by: &str,
    ) -> Result<Option<MCPToolset>, MCPToolsetStorageError> {
        self.journal
            .record(format!("store.update:{}", data.toolset_id));
        self.updated.lock().unwrap().push(UpdateCall {
            data: data.clone(),
            touched_by: touched_by.to_owned(),
        });
        let behavior = *self.update_behavior.lock().unwrap();
        match behavior {
            UpdateBehavior::Auto => Ok(Some(updated_toolset(data))),
            UpdateBehavior::Missing => Ok(None),
            UpdateBehavior::Duplicate => Err(duplicate_name_error()),
            UpdateBehavior::Fails => Err(store_failure()),
            UpdateBehavior::Unavailable => Err(pool_unavailable_error()),
        }
    }

    async fn delete(&self, toolset_id: &str) -> ToolsetLookup {
        self.journal.record(format!("store.delete:{toolset_id}"));
        let behavior = *self.delete_behavior.lock().unwrap();
        delete_result(behavior, self.rows.lock().unwrap().remove(toolset_id))
    }
}

fn delete_result(behavior: DeleteBehavior, removed: Option<MCPToolset>) -> ToolsetLookup {
    match behavior {
        DeleteBehavior::Auto => Ok(removed),
        DeleteBehavior::Missing => Ok(None),
        DeleteBehavior::Fails => Err(store_failure()),
        DeleteBehavior::Unavailable => Err(transport_unavailable_error()),
    }
}

pub(crate) struct FakeCache {
    journal: Journal,
}

impl ToolsetCacheInvalidator for FakeCache {
    fn invalidate(&self, toolset_id: Option<&str>) {
        let label = toolset_id.map_or_else(|| String::from("*"), str::to_owned);
        self.journal.record(format!("cache.invalidate:{label}"));
    }
}

pub(crate) struct FakeGrants {
    journal: Journal,
    granted: Mutex<BTreeSet<String>>,
}

impl FakeGrants {
    pub(crate) fn grant(&self, toolset_ids: &[&str]) {
        *self.granted.lock().unwrap() = toolset_ids
            .iter()
            .map(|toolset_id| (*toolset_id).to_owned())
            .collect();
    }
}

#[async_trait]
impl GrantedToolsetIds for FakeGrants {
    async fn granted_toolset_ids(&self, _auth: &UserAPIKeyAuth) -> BTreeSet<String> {
        self.journal.record(String::from("grants"));
        self.granted.lock().unwrap().clone()
    }
}

pub(crate) struct ToolsetFixture {
    journal: Journal,
    store: Arc<FakeToolsetStore>,
    cache: Arc<FakeCache>,
    grants: Arc<FakeGrants>,
    database: bool,
    span: SpanEffects,
}

impl ToolsetFixture {
    pub(crate) fn new() -> Self {
        let journal = Journal::default();
        let store = Arc::new(FakeToolsetStore::new(journal.clone()));
        let cache = Arc::new(FakeCache {
            journal: journal.clone(),
        });
        let grants = Arc::new(FakeGrants {
            journal: journal.clone(),
            granted: Mutex::new(BTreeSet::new()),
        });
        Self {
            journal,
            store,
            cache,
            grants,
            database: true,
            span: SpanEffects::default(),
        }
    }

    pub(crate) fn without_database(mut self) -> Self {
        self.database = false;
        self
    }

    pub(crate) fn with_span_hooks(mut self, hooks: Arc<dyn ManagementSpanHooks>) -> Self {
        self.span.hooks = Some(hooks);
        self
    }

    pub(crate) fn with_otel_v2(mut self, enabled: bool) -> Self {
        self.span.otel_v2_enabled = enabled;
        self
    }

    pub(crate) fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.span.clock = clock;
        self
    }

    pub(crate) fn store(&self) -> &FakeToolsetStore {
        &self.store
    }

    pub(crate) fn grants(&self) -> &FakeGrants {
        &self.grants
    }

    pub(crate) fn journal(&self) -> Vec<String> {
        self.journal.entries()
    }

    pub(crate) fn journal_handle(&self) -> Journal {
        self.journal.clone()
    }

    fn state(&self) -> ToolsetState {
        let store = Arc::clone(&self.store);
        let store_port: Arc<dyn McpToolsetStore> = store;
        let cache = Arc::clone(&self.cache);
        let cache_port: Arc<dyn ToolsetCacheInvalidator> = cache;
        let grants = Arc::clone(&self.grants);
        let grants_port: Arc<dyn GrantedToolsetIds> = grants;
        ToolsetState {
            database: self
                .database
                .then(|| Arc::new(PostgresStore { pool: None })),
            store: store_port,
            cache: cache_port,
            grants: grants_port,
            span: self.span.clone(),
        }
    }

    pub(crate) fn router(&self) -> Router {
        toolset_routes(self.state())
    }
}

pub(crate) fn sample_session() -> MCPGatewaySession {
    MCPGatewaySession {
        session_id_prefix: String::from("12345678"),
        client_name: Some(String::from("test-client")),
        client_version: Some(String::from("1.0")),
        user_id: Some(String::from("test-user")),
        user_email: Some(String::from("test@example.test")),
        key_alias: Some(String::from("test-key")),
        team_id: Some(String::from("test-team")),
        team_alias: Some(String::from("test team")),
        client_ip: Some(String::from("192.0.2.1")),
        idle_seconds: 1.5,
        in_flight_requests: 2,
    }
}

pub(crate) fn session_report() -> MCPGatewaySessionsResponse {
    let session = sample_session();
    MCPGatewaySessionsResponse {
        worker_pid: 4242,
        total_sessions: 1,
        by_client: vec![group_count(session.client_name.clone())],
        by_user: vec![group_count(session.user_id.clone())],
        sessions: vec![session],
    }
}

fn group_count(label: Option<String>) -> MCPGatewaySessionGroupCount {
    MCPGatewaySessionGroupCount { label, count: 1 }
}

pub(crate) fn terminate_response() -> SessionsTerminateResponse {
    SessionsTerminateResponse {
        worker_pid: 4242,
        terminated_sessions: 1,
        sessions: vec![sample_session()],
    }
}

pub(crate) struct FakeReport {
    journal: Journal,
    response: Mutex<MCPGatewaySessionsResponse>,
}

impl FakeReport {
    fn new(journal: &Journal, response: MCPGatewaySessionsResponse) -> Arc<Self> {
        Arc::new(Self {
            journal: journal.clone(),
            response: Mutex::new(response),
        })
    }
}

impl SessionReport for FakeReport {
    fn report(&self) -> MCPGatewaySessionsResponse {
        self.journal.record(String::from("sessions.report"));
        self.response.lock().unwrap().clone()
    }
}

pub(crate) type TerminateCall = (Option<String>, Option<String>);

pub(crate) struct FakeTerminate {
    journal: Journal,
    response: Mutex<SessionsTerminateResponse>,
    state: Mutex<TerminateState>,
}

#[derive(Default)]
struct TerminateState {
    calls: Vec<TerminateCall>,
    pending: bool,
}

impl FakeTerminate {
    fn new(journal: &Journal, response: SessionsTerminateResponse) -> Arc<Self> {
        Arc::new(Self {
            journal: journal.clone(),
            response: Mutex::new(response),
            state: Mutex::default(),
        })
    }
}

#[async_trait]
impl SessionTermination for FakeTerminate {
    async fn terminate(
        &self,
        session_id_prefix: Option<&str>,
        user_id: Option<&str>,
    ) -> SessionsTerminateResponse {
        self.journal.record(String::from("sessions.terminate"));
        let stalled = {
            let mut state = self.state.lock().unwrap();
            state.calls.push((
                session_id_prefix.map(str::to_owned),
                user_id.map(str::to_owned),
            ));
            state.pending
        };
        if stalled {
            return pending().await;
        }
        self.response.lock().unwrap().clone()
    }
}

pub(crate) struct SessionFixture {
    journal: Journal,
    report: Arc<FakeReport>,
    terminate: Arc<FakeTerminate>,
    span: SpanEffects,
}

impl SessionFixture {
    pub(crate) fn new() -> Self {
        let journal = Journal::default();
        let report = FakeReport::new(&journal, session_report());
        let terminate = FakeTerminate::new(&journal, terminate_response());
        Self::from_parts(journal, report, terminate)
    }

    fn from_parts(
        journal: Journal,
        report: Arc<FakeReport>,
        terminate: Arc<FakeTerminate>,
    ) -> Self {
        Self {
            journal,
            report,
            terminate,
            span: SpanEffects::default(),
        }
    }

    pub(crate) fn with_span_hooks(mut self, hooks: Arc<dyn ManagementSpanHooks>) -> Self {
        self.span.hooks = Some(hooks);
        self
    }

    pub(crate) fn pending_terminate(&self) {
        self.terminate.state.lock().unwrap().pending = true;
    }

    pub(crate) fn calls(&self) -> Vec<TerminateCall> {
        self.terminate.state.lock().unwrap().calls.clone()
    }

    pub(crate) fn journal(&self) -> Vec<String> {
        self.journal.entries()
    }

    pub(crate) fn journal_handle(&self) -> Journal {
        self.journal.clone()
    }

    fn state(&self) -> SessionState {
        let report = Arc::clone(&self.report);
        let report_port: Arc<dyn SessionReport> = report;
        let terminate = Arc::clone(&self.terminate);
        let terminate_port: Arc<dyn SessionTermination> = terminate;
        SessionState {
            report: report_port,
            terminate: terminate_port,
            span: self.span.clone(),
        }
    }

    pub(crate) fn router(&self) -> Router {
        session_routes(self.state())
    }
}

pub(crate) fn get(uri: &str, caller: Option<&AuthContext>) -> Request<Body> {
    request("GET", uri, caller, None, &[])
}

pub(crate) fn post(uri: &str, caller: Option<&AuthContext>, body: &str) -> Request<Body> {
    request("POST", uri, caller, Some(body), &[])
}

pub(crate) fn with_changed_by(mut request: Request<Body>, header: &str) -> Request<Body> {
    let value = header.parse::<HeaderValue>().unwrap();
    request.headers_mut().insert("litellm-changed-by", value);
    request
}

// The mount's tracing layer puts the request's live server span here
pub(crate) fn with_parent_span(mut request: Request<Body>, span: LiveSpan) -> Request<Body> {
    request.extensions_mut().insert(RequestParentSpan(span));
    request
}

pub(crate) fn put(uri: &str, caller: Option<&AuthContext>, body: &str) -> Request<Body> {
    request("PUT", uri, caller, Some(body), &[])
}

pub(crate) fn delete(uri: &str, caller: Option<&AuthContext>) -> Request<Body> {
    request("DELETE", uri, caller, None, &[])
}

pub(crate) fn send(
    method: &str,
    uri: &str,
    caller: Option<&AuthContext>,
    body: &str,
) -> Request<Body> {
    match method {
        "POST" => post(uri, caller, body),
        "PUT" => put(uri, caller, body),
        "DELETE" => delete(uri, caller),
        "GET" => get(uri, caller),
        other => panic!("unsupported method {other}"),
    }
}

fn request(
    method: &str,
    uri: &str,
    caller: Option<&AuthContext>,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut built = builder
        .body(body.map_or_else(Body::empty, |text| Body::from(text.to_owned())))
        .unwrap();
    if let Some(context) = caller {
        built.extensions_mut().insert(context.clone());
    }
    built
}

pub(crate) async fn call(app: Router, request: Request<Body>) -> Reply {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        body: body.to_vec(),
    }
}

pub(crate) struct Reply {
    status: StatusCode,
    body: Vec<u8>,
}

impl Reply {
    pub(crate) const fn status(&self) -> StatusCode {
        self.status
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.body.is_empty()
    }

    pub(crate) fn json<T>(&self) -> T
    where
        T: DeserializeOwned,
    {
        serde_json::from_slice(&self.body).unwrap()
    }

    pub(crate) fn detail(&self) -> BTreeMap<String, String> {
        self.json::<TextMapDetail>().detail
    }

    pub(crate) fn issues(&self) -> Vec<TestIssue> {
        self.json::<IssuesDetail>().detail
    }

    pub(crate) fn error(&self) -> ErrorPayload {
        self.json::<ErrorEnvelope>().error
    }
}

#[derive(Deserialize)]
struct TextMapDetail {
    detail: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct IssuesDetail {
    detail: Vec<TestIssue>,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct TestIssue {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) loc: Vec<String>,
    pub(crate) msg: String,
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ErrorPayload,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ErrorPayload {
    pub(crate) message: String,
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) param: Option<String>,
    pub(crate) code: Option<String>,
}
