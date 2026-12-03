#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::request::Parts;
use axum::http::{HeaderName, HeaderValue, Request, StatusCode};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::McpIdentifierConflict;
use betterlite_db::mcp::table_access::types::{
    IdentifierField, MCPSubmissionsSummary, McpTableError,
};
use betterlite_db::mcp_stored_contracts::PinnedMCPTool;
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::otel::service::management::ManagementPayload;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::server_payload::request::NewMCPServerRequest;
use betterlite_mcp::server_record::MCPServer;
use chrono::{DateTime, FixedOffset};
use deadpool_postgres::PoolError;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::RwLock;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;
use crate::failure_hook::ports::Clock;
use crate::management_effects::fixtures::harness::parent_span;
use crate::management_effects::fixtures::journal::Journal as FixtureJournal;
use crate::management_effects::fixtures::transports::{RecordingSpanTransport, SentManagementSpan};
use crate::management_payload::otel_span::ManagementSpanTransport;
use crate::mcp::server_writes::{CreatedServer, ServerWriteError};

use super::super::{
    CatalogFetchError, CatalogFetcher, DbReads, ManagementTracing, ManagementTracingError,
    RegistryReload, RegistryView, SubmissionReview, SubmitterCache, routes,
};

pub(crate) const BASE_ROW: &str = r#"{"server_id":"test-srv-1","server_name":"test-server","transport":"sse","url":"https://mcp.example.test/sse"}"#;
pub(crate) const PENDING_ROW: &str = r#"{"server_id":"test-srv-1","server_name":"test-server","transport":"sse","url":"https://mcp.example.test/sse","spec_path":"/spec.json","approval_status":"pending_review","submitted_by":"submitter-1","credentials":{"client_secret":"client-secret","upstream_resource":"resource","upstream_token_header":"x-upstream"}}"#;
pub(crate) const ACTIVE_ROW: &str = r#"{"server_id":"test-srv-1","server_name":"test-server","transport":"sse","url":"https://mcp.example.test/sse","approval_status":"active","submitted_by":"submitter-1"}"#;
pub(crate) const REJECTED_ROW: &str = r#"{"server_id":"test-srv-1","server_name":"test-server","transport":"sse","url":"https://mcp.example.test/sse","approval_status":"rejected"}"#;

pub(crate) const REGISTRY_SERVER: &str = r#"{"server_id":"test-srv-1","name":"test-server","server_name":"test-server","alias":"test-server","transport":"sse","url":"https://mcp.example.test/sse"}"#;

pub(crate) const ADMIN_KEY: &str = r#"{"user_id":"test-admin","user_role":"proxy_admin"}"#;
pub(crate) const VIEWER_KEY: &str = r#"{"user_id":"test-viewer","user_role":"proxy_admin_viewer"}"#;
pub(crate) const INTERNAL_KEY: &str = r#"{"user_id":"test-internal","user_role":"internal_user"}"#;
pub(crate) const NO_ROLE_KEY: &str = r#"{"user_id":"test-nobody"}"#;
pub(crate) const NO_USER_ADMIN_KEY: &str = r#"{"user_role":"proxy_admin"}"#;
pub(crate) const TEAM_KEY: &str = r#"{"user_id":"test-submitter","team_id":"test-team"}"#;
pub(crate) const NO_TEAM_KEY: &str = r#"{"user_id":"test-submitter"}"#;
pub(crate) const TEAM_NO_USER_KEY: &str = r#"{"user_id":"","team_id":"test-team"}"#;

pub(crate) const REGISTER_BODY: &str =
    r#"{"server_name":"submitted_server","url":"https://mcp.example.test/sse","transport":"sse"}"#;
pub(crate) const REGISTER_CREDENTIALS_BODY: &str = r#"{"server_name":"submitted_server","url":"https://mcp.example.test/sse","transport":"sse","credentials":{"client_secret":"client-secret","upstream_resource":"resource"}}"#;
pub(crate) const STDIO_BODY: &str =
    r#"{"server_name":"stdio_server","transport":"stdio","command":"node","args":["server.js"]}"#;

// every sample the fixture clock answers, so the wrapper's bracket and registration's stamp are one instant
pub(crate) const REGISTERED_AT: &str = "2024-05-01T12:00:00+00:00";

pub(crate) struct FixedClock {
    instant: DateTime<FixedOffset>,
}

impl Default for FixedClock {
    fn default() -> Self {
        Self {
            instant: DateTime::parse_from_rfc3339(REGISTERED_AT).unwrap(),
        }
    }
}

impl Clock for FixedClock {
    fn now(&self) -> DateTime<FixedOffset> {
        self.instant
    }
}

// the native pool failure B1217 classifies as an unavailable database
pub(crate) fn outage_error() -> McpTableError {
    McpTableError::Database(DbError::Pool {
        source: PoolFailure {
            driver: PoolError::Closed,
        },
    })
}

#[derive(Debug, thiserror::Error)]
#[error("the fake catalog fetch failed")]
pub(crate) struct FakeCatalogError;

pub(crate) fn row(json: &str) -> McpServerTable {
    serde_json::from_str(json).unwrap()
}

pub(crate) fn pinned_tools(json: &str) -> BTreeMap<String, PinnedMCPTool> {
    serde_json::from_str(json).unwrap()
}

pub(crate) fn summary(
    total: usize,
    pending_review: usize,
    active: usize,
    rejected: usize,
    items: Vec<McpServerTable>,
) -> MCPSubmissionsSummary {
    MCPSubmissionsSummary {
        total,
        pending_review,
        active,
        rejected,
        items,
    }
}

fn key(fields: &str) -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).unwrap()
}

pub(crate) fn context(fields: &str) -> AuthContext {
    let raw = r#"{"principal_type":"human","subject":"caller","roles":[],"auth_method":"api_key"}"#;
    let mut principal: Principal = serde_json::from_str(raw).unwrap();
    principal.source_key = SourceKey(Some(key(fields)));
    AuthContext { principal }
}

pub(crate) fn admin() -> AuthContext {
    context(ADMIN_KEY)
}

pub(crate) fn viewer() -> AuthContext {
    context(VIEWER_KEY)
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

#[derive(Clone)]
pub(crate) struct PinnedCall {
    pub(crate) server_id: String,
    pub(crate) tools: Option<BTreeMap<String, PinnedMCPTool>>,
    pub(crate) touched_by: String,
}

#[derive(Clone)]
pub(crate) struct RejectCall {
    pub(crate) server_id: String,
    pub(crate) touched_by: String,
    pub(crate) review_notes: Option<String>,
}

#[derive(Clone)]
pub(crate) struct CreateCall {
    pub(crate) payload: NewMCPServerRequest,
    pub(crate) touched_by: String,
}

#[derive(Clone, Copy)]
pub(crate) enum CreateBehavior {
    Auto,
    Conflict,
    Fails,
    Outage,
}

pub(crate) struct FakeStore {
    journal: Journal,
    rows: Mutex<BTreeMap<String, McpServerTable>>,
    summary: Mutex<MCPSubmissionsSummary>,
    fail_reads: AtomicBool,
    fail_summary: AtomicBool,
    fail_approve: AtomicBool,
    fail_reject: AtomicBool,
    fail_pinned: AtomicBool,
    pinned_missing: AtomicBool,
    outage: AtomicBool,
    native_fault: AtomicBool,
    create_behavior: Mutex<CreateBehavior>,
    pinned_calls: Mutex<Vec<PinnedCall>>,
    reject_calls: Mutex<Vec<RejectCall>>,
    create_calls: Mutex<Vec<CreateCall>>,
}

impl FakeStore {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            rows: Mutex::new(BTreeMap::new()),
            summary: Mutex::new(summary(0, 0, 0, 0, Vec::new())),
            fail_reads: AtomicBool::new(false),
            fail_summary: AtomicBool::new(false),
            fail_approve: AtomicBool::new(false),
            fail_reject: AtomicBool::new(false),
            fail_pinned: AtomicBool::new(false),
            pinned_missing: AtomicBool::new(false),
            outage: AtomicBool::new(false),
            native_fault: AtomicBool::new(false),
            create_behavior: Mutex::new(CreateBehavior::Auto),
            pinned_calls: Mutex::new(Vec::new()),
            reject_calls: Mutex::new(Vec::new()),
            create_calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn seed(&self, json: &str) {
        let table = row(json);
        self.rows
            .lock()
            .unwrap()
            .insert(table.server_id.clone(), table);
    }

    pub(crate) fn set_summary(&self, value: MCPSubmissionsSummary) {
        *self.summary.lock().unwrap() = value;
    }

    pub(crate) fn fail_reads(&self) {
        self.fail_reads.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_summary(&self) {
        self.fail_summary.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_approve(&self) {
        self.fail_approve.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_reject(&self) {
        self.fail_reject.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_pinned(&self) {
        self.fail_pinned.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_reads_with_outage(&self) {
        self.outage.store(true, Ordering::SeqCst);
        self.fail_reads.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_summary_with_outage(&self) {
        self.outage.store(true, Ordering::SeqCst);
        self.fail_summary.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_summary_with_native_fault(&self) {
        self.native_fault.store(true, Ordering::SeqCst);
        self.fail_summary.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_approve_with_outage(&self) {
        self.outage.store(true, Ordering::SeqCst);
        self.fail_approve.store(true, Ordering::SeqCst);
    }

    pub(crate) fn pinned_missing(&self) {
        self.pinned_missing.store(true, Ordering::SeqCst);
    }

    pub(crate) fn create_with(&self, behavior: CreateBehavior) {
        *self.create_behavior.lock().unwrap() = behavior;
    }

    pub(crate) fn pinned_calls(&self) -> Vec<PinnedCall> {
        self.pinned_calls.lock().unwrap().clone()
    }

    pub(crate) fn reject_calls(&self) -> Vec<RejectCall> {
        self.reject_calls.lock().unwrap().clone()
    }

    pub(crate) fn create_calls(&self) -> Vec<CreateCall> {
        self.create_calls.lock().unwrap().clone()
    }

    fn stored_row(&self, server_id: &str) -> McpServerTable {
        let rows = self.rows.lock().unwrap();
        rows.get(server_id)
            .cloned()
            .unwrap_or_else(|| row(BASE_ROW))
    }

    fn failed(&self, flag: &AtomicBool) -> Result<(), McpTableError> {
        if !flag.load(Ordering::SeqCst) {
            return Ok(());
        }
        if self.outage.load(Ordering::SeqCst) {
            return Err(outage_error());
        }
        if self.native_fault.load(Ordering::SeqCst) {
            return Err(McpTableError::Database(DbError::CreateNull));
        }
        Err(McpTableError::MissingServerId)
    }

    fn record_and_check(&self, entry: String, flag: &AtomicBool) -> Result<(), McpTableError> {
        self.journal.record(entry);
        self.failed(flag)
    }

    fn decided_row(&self, server_id: &str, status: &str) -> McpServerTable {
        let mut table = self.stored_row(server_id);
        table.approval_status = Some(String::from(status));
        table
    }
}

#[async_trait]
impl DbReads for FakeStore {
    async fn get_mcp_server(
        &self,
        server_id: &str,
    ) -> Result<Option<McpServerTable>, McpTableError> {
        self.journal
            .record(format!("store.get_mcp_server:{server_id}"));
        self.failed(&self.fail_reads)?;
        Ok(self.rows.lock().unwrap().get(server_id).cloned())
    }

    async fn get_mcp_submissions(&self) -> Result<MCPSubmissionsSummary, McpTableError> {
        self.journal.record("store.get_mcp_submissions".to_owned());
        self.failed(&self.fail_summary)?;
        Ok(self.summary.lock().unwrap().clone())
    }

    async fn approve_mcp_server(
        &self,
        server_id: &str,
        touched_by: &str,
    ) -> Result<McpServerTable, McpTableError> {
        self.record_and_check(
            format!("store.approve_mcp_server:{server_id}:{touched_by}"),
            &self.fail_approve,
        )?;
        Ok(self.decided_row(server_id, "active"))
    }

    async fn reject_mcp_server(
        &self,
        server_id: &str,
        touched_by: &str,
        review_notes: Option<&str>,
    ) -> Result<McpServerTable, McpTableError> {
        self.record_and_check(
            format!("store.reject_mcp_server:{server_id}:{touched_by}"),
            &self.fail_reject,
        )?;
        self.reject_calls.lock().unwrap().push(RejectCall {
            server_id: server_id.to_owned(),
            touched_by: touched_by.to_owned(),
            review_notes: review_notes.map(str::to_owned),
        });
        let mut table = self.decided_row(server_id, "rejected");
        if let Some(notes) = review_notes {
            table.review_notes = Some(notes.to_owned());
        }
        Ok(table)
    }

    async fn set_mcp_server_pinned_tools(
        &self,
        server_id: &str,
        pinned_tools: Option<&BTreeMap<String, PinnedMCPTool>>,
        touched_by: &str,
    ) -> Result<Option<McpServerTable>, McpTableError> {
        self.journal
            .record(format!("store.set_mcp_server_pinned_tools:{server_id}"));
        self.pinned_calls.lock().unwrap().push(PinnedCall {
            server_id: server_id.to_owned(),
            tools: pinned_tools.cloned(),
            touched_by: touched_by.to_owned(),
        });
        self.failed(&self.fail_pinned)?;
        if self.pinned_missing.load(Ordering::SeqCst) {
            return Ok(None);
        }
        let mut table = self.stored_row(server_id);
        table.pinned_tools = pinned_tools.cloned();
        Ok(Some(table))
    }

    async fn create_if_identifier_free(
        &self,
        payload: &NewMCPServerRequest,
        touched_by: &str,
    ) -> Result<CreatedServer, ServerWriteError> {
        let server_id = payload.server_id.clone().unwrap_or_default();
        self.journal.record(format!("store.create:{server_id}"));
        self.create_calls.lock().unwrap().push(CreateCall {
            payload: payload.clone(),
            touched_by: touched_by.to_owned(),
        });
        let behavior = *self.create_behavior.lock().unwrap();
        match behavior {
            CreateBehavior::Auto => {
                let mut table = row(BASE_ROW);
                table.server_id = payload
                    .server_id
                    .clone()
                    .unwrap_or_else(|| String::from("test-generated"));
                table.server_name = payload.server_name.clone();
                table.alias = payload.alias.clone();
                table.url = payload.url.clone();
                table.transport = payload.transport;
                table.credentials = payload.credentials.clone();
                table.approval_status = payload.approval_status.clone();
                table.submitted_by = payload.submitted_by.clone();
                Ok(CreatedServer::Created(Box::new(table)))
            }
            CreateBehavior::Conflict => {
                Ok(CreatedServer::Conflict(Box::new(McpIdentifierConflict {
                    field: IdentifierField::ServerName,
                    value: String::from("test-server"),
                    server_id: String::from("test-existing"),
                })))
            }
            CreateBehavior::Fails => Err(ServerWriteError::MissingServerId),
            CreateBehavior::Outage => Err(ServerWriteError::Table(outage_error())),
        }
    }
}

pub(crate) struct FakeView {
    journal: Journal,
    servers: Mutex<BTreeMap<String, MCPServer>>,
}

impl FakeView {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            servers: Mutex::new(BTreeMap::new()),
        }
    }

    pub(crate) fn seed(&self, json: &'static str) {
        let server: MCPServer = serde_json::from_str(json).unwrap();
        self.servers
            .lock()
            .unwrap()
            .insert(server.fields.server_id.clone(), server);
    }
}

#[async_trait]
impl RegistryView for FakeView {
    async fn server_by_id(&self, server_id: &str) -> Option<MCPServer> {
        self.journal
            .record(format!("registry.server_by_id:{server_id}"));
        self.servers.lock().unwrap().get(server_id).cloned()
    }
}

pub(crate) struct FakeMutator {
    journal: Journal,
    fail_update: AtomicBool,
    fail_reload: AtomicBool,
    outage: AtomicBool,
}

impl FakeMutator {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            fail_update: AtomicBool::new(false),
            fail_reload: AtomicBool::new(false),
            outage: AtomicBool::new(false),
        }
    }

    pub(crate) fn fail_update(&self) {
        self.fail_update.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_reload(&self) {
        self.fail_reload.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_reload_with_outage(&self) {
        self.outage.store(true, Ordering::SeqCst);
        self.fail_reload.store(true, Ordering::SeqCst);
    }

    fn refusal(&self, flag: &AtomicBool) -> Result<(), MutationError> {
        if !flag.load(Ordering::SeqCst) {
            return Ok(());
        }
        if self.outage.load(Ordering::SeqCst) {
            return Err(MutationError::Rows(Box::new(outage_error())));
        }
        Err(MutationError::Rows(Box::new(
            McpTableError::MissingServerId,
        )))
    }
}

#[async_trait]
impl RegistryReload for FakeMutator {
    async fn update(&self, record: &McpServerTable) -> Result<(), MutationError> {
        self.journal
            .record(format!("registry.update:{}", record.server_id));
        self.refusal(&self.fail_update)
    }

    async fn reload(&self) -> Result<(), MutationError> {
        self.journal.record("registry.reload".to_owned());
        self.refusal(&self.fail_reload)
    }
}

pub(crate) struct FakeCache {
    journal: Journal,
}

impl FakeCache {
    fn new(journal: Journal) -> Self {
        Self { journal }
    }
}

#[async_trait]
impl SubmitterCache for FakeCache {
    async fn invalidate_submitted(&self, user_id: Option<&str>) {
        self.journal.record(format!(
            "cache.invalidate_submitted:{}",
            user_id.unwrap_or("none")
        ));
    }
}

#[derive(Clone)]
pub(crate) struct FetchCall {
    pub(crate) server_id: String,
    pub(crate) user_id: Option<String>,
    pub(crate) forwarded_header: Option<String>,
}

enum CatalogBehavior {
    Ok(BTreeMap<String, PinnedMCPTool>),
    Exception { status: StatusCode, message: String },
    Failed,
}

pub(crate) struct FakeCatalog {
    journal: Journal,
    behavior: Mutex<CatalogBehavior>,
    calls: Mutex<Vec<FetchCall>>,
}

impl FakeCatalog {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            behavior: Mutex::new(CatalogBehavior::Ok(BTreeMap::new())),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn returns(&self, tools: BTreeMap<String, PinnedMCPTool>) {
        *self.behavior.lock().unwrap() = CatalogBehavior::Ok(tools);
    }

    pub(crate) fn fails_with_exception(&self, status: StatusCode, message: &str) {
        *self.behavior.lock().unwrap() = CatalogBehavior::Exception {
            status,
            message: message.to_owned(),
        };
    }

    pub(crate) fn fails(&self) {
        *self.behavior.lock().unwrap() = CatalogBehavior::Failed;
    }

    pub(crate) fn calls(&self) -> Vec<FetchCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl CatalogFetcher for FakeCatalog {
    async fn fetch_pinnable(
        &self,
        server: &MCPServer,
        request: &Parts,
        auth: &UserAPIKeyAuth,
    ) -> Result<BTreeMap<String, PinnedMCPTool>, CatalogFetchError> {
        let forwarded_header = request
            .headers
            .get("x-test-header")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        self.journal.record(format!(
            "catalog.fetch_pinnable:{}",
            server.fields.server_id
        ));
        self.calls.lock().unwrap().push(FetchCall {
            server_id: server.fields.server_id.clone(),
            user_id: key_identity(auth).user_id,
            forwarded_header,
        });
        let behavior = self.behavior.lock().unwrap();
        match &*behavior {
            CatalogBehavior::Ok(tools) => Ok(tools.clone()),
            CatalogBehavior::Exception { status, message } => Err(CatalogFetchError::Exception {
                status: *status,
                message: message.clone(),
                source: Box::new(FakeCatalogError),
            }),
            CatalogBehavior::Failed => Err(CatalogFetchError::Failed {
                source: Box::new(FakeCatalogError),
            }),
        }
    }
}

// B8625's management hooks and the caller's span, recorded by the shared span transport
pub(crate) struct FixtureTracing {
    spans: RecordingSpanTransport,
    parent: LiveSpan,
    parent_enabled: AtomicBool,
}

impl FixtureTracing {
    fn new() -> Self {
        Self {
            spans: RecordingSpanTransport {
                events: FixtureJournal::default(),
                sent: FixtureJournal::default(),
                fails: false,
            },
            parent: parent_span(),
            parent_enabled: AtomicBool::new(true),
        }
    }

    pub(crate) fn sent(&self) -> Vec<SentManagementSpan> {
        self.spans.sent.entries()
    }

    pub(crate) fn parent(&self) -> &LiveSpan {
        &self.parent
    }
}

#[async_trait]
impl ManagementTracing for FixtureTracing {
    fn parent_span(&self, _auth: &UserAPIKeyAuth) -> Option<LiveSpan> {
        self.parent_enabled
            .load(Ordering::SeqCst)
            .then(|| self.parent.clone())
    }

    async fn emit_success(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), ManagementTracingError> {
        ManagementSpanTransport::success_hook(&self.spans, payload, parent_otel_span)
            .await
            .map_err(|error| ManagementTracingError::Hook(Box::new(error)))
    }

    async fn emit_failure(
        &self,
        payload: &ManagementPayload,
        parent_otel_span: Option<&LiveSpan>,
    ) -> Result<(), ManagementTracingError> {
        ManagementSpanTransport::failure_hook(&self.spans, payload, parent_otel_span)
            .await
            .map_err(|error| ManagementTracingError::Hook(Box::new(error)))
    }
}

pub(crate) struct Fixture {
    journal: Journal,
    store: Arc<FakeStore>,
    view: Arc<FakeView>,
    mutator: Arc<FakeMutator>,
    cache: Arc<FakeCache>,
    catalog: Arc<FakeCatalog>,
    tracing: Arc<FixtureTracing>,
    clock: Arc<FixedClock>,
    database: bool,
    otel_v2_enabled: bool,
    rules: PayloadRules,
    required_fields: Vec<String>,
    public_servers: Vec<String>,
    registry_servers: Vec<&'static str>,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let journal = Journal::default();
        let store = Arc::new(FakeStore::new(journal.clone()));
        let view = Arc::new(FakeView::new(journal.clone()));
        let mutator = Arc::new(FakeMutator::new(journal.clone()));
        let cache = Arc::new(FakeCache::new(journal.clone()));
        let catalog = Arc::new(FakeCatalog::new(journal.clone()));
        Self {
            journal,
            store,
            view,
            mutator,
            cache,
            catalog,
            tracing: Arc::new(FixtureTracing::new()),
            clock: Arc::new(FixedClock::default()),
            database: true,
            otel_v2_enabled: false,
            rules: PayloadRules::default(),
            required_fields: Vec::new(),
            public_servers: Vec::new(),
            registry_servers: Vec::new(),
        }
    }

    pub(crate) fn without_database(mut self) -> Self {
        self.database = false;
        self
    }

    pub(crate) fn with_stdio(mut self) -> Self {
        self.rules.stdio.enabled = true;
        self
    }

    pub(crate) fn required_fields(mut self, fields: &[&str]) -> Self {
        self.required_fields = fields.iter().map(|field| (*field).to_owned()).collect();
        self
    }

    pub(crate) fn with_registry_server(mut self, json: &'static str) -> Self {
        self.registry_servers.push(json);
        self
    }

    pub(crate) fn with_otel_v2(mut self) -> Self {
        self.otel_v2_enabled = true;
        self
    }

    pub(crate) fn without_caller_span(mut self) -> Self {
        self.tracing.parent_enabled.store(false, Ordering::SeqCst);
        self
    }

    pub(crate) fn store(&self) -> &FakeStore {
        &self.store
    }

    pub(crate) fn view(&self) -> &FakeView {
        &self.view
    }

    pub(crate) fn mutator(&self) -> &FakeMutator {
        &self.mutator
    }

    pub(crate) fn catalog(&self) -> &FakeCatalog {
        &self.catalog
    }

    pub(crate) fn tracing(&self) -> &FixtureTracing {
        &self.tracing
    }

    pub(crate) fn journal(&self) -> Vec<String> {
        self.journal.entries()
    }

    fn registry(&self) -> SharedRegistry {
        let settings = RegistrySettings {
            public_mcp_servers: self.public_servers.clone(),
            public_hub_strict: true,
            internal_ip_ranges: None,
        };
        let db_servers: Vec<MCPServer> = self
            .registry_servers
            .iter()
            .map(|json| serde_json::from_str(json).unwrap())
            .collect();
        let registry = ServerRegistry::new(settings, Vec::new(), db_servers);
        Arc::new(RwLock::new(registry))
    }

    pub(crate) fn state(&self) -> SubmissionReview {
        let tracing: Arc<dyn ManagementTracing> = Arc::clone(&self.tracing);
        let clock: Arc<dyn Clock> = Arc::clone(&self.clock);
        SubmissionReview {
            database: self
                .database
                .then(|| Arc::new(PostgresStore { pool: None })),
            store: Arc::clone(&self.store),
            registry: self.registry(),
            view: Arc::clone(&self.view),
            mutator: Arc::clone(&self.mutator),
            submitter_cache: Arc::clone(&self.cache),
            catalog: Arc::clone(&self.catalog),
            tracing,
            otel_v2_enabled: self.otel_v2_enabled,
            body_settings: RequestBodySettings::default(),
            limits: ApiLimits::default(),
            clock,
            rules: self.rules.clone(),
            required_fields: self.required_fields.clone(),
        }
    }

    pub(crate) fn router(&self) -> Router {
        routes(self.state())
    }
}

pub(crate) fn get(uri: &str, caller: Option<&AuthContext>) -> Request<Body> {
    request("GET", uri, caller, None)
}

pub(crate) fn post(uri: &str, caller: Option<&AuthContext>, body: &str) -> Request<Body> {
    request("POST", uri, caller, Some(body))
}

pub(crate) fn put(uri: &str, caller: Option<&AuthContext>, body: &str) -> Request<Body> {
    request("PUT", uri, caller, Some(body))
}

pub(crate) fn delete(uri: &str, caller: Option<&AuthContext>) -> Request<Body> {
    request("DELETE", uri, caller, None)
}

pub(crate) fn post_with_header(
    uri: &str,
    caller: Option<&AuthContext>,
    body: &str,
    name: &'static str,
    value: &'static str,
) -> Request<Body> {
    let mut built = post(uri, caller, body);
    built.headers_mut().insert(
        HeaderName::from_static(name),
        HeaderValue::from_static(value),
    );
    built
}

pub(crate) fn send(
    method: &str,
    uri: &str,
    caller: Option<&AuthContext>,
    body: &str,
) -> Request<Body> {
    match method {
        "GET" => get(uri, caller),
        "POST" => post(uri, caller, body),
        "PUT" => put(uri, caller, body),
        "DELETE" => delete(uri, caller),
        other => panic!("unsupported method {other}"),
    }
}

// every route pattern carries {server_id}; a request sends the test server's id in its place
fn request(
    method: &str,
    uri: &str,
    caller: Option<&AuthContext>,
    body: Option<&str>,
) -> Request<Body> {
    let path = uri.replace("{server_id}", "test-srv-1");
    let mut builder = Request::builder().method(method).uri(path);
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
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
    #[serde(default)]
    pub(crate) param: Option<String>,
    #[serde(default)]
    pub(crate) code: Option<String>,
}

pub(crate) fn error_text(reply: &Reply) -> String {
    let mut detail = reply.detail();
    detail.remove("error").unwrap()
}
