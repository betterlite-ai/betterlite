#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::mcp_env_values::PayloadRules;
use betterlite_config::sso_identity_bridge::SsoIdentityBridgeSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::managed_resource_rows::mcp::{McpOAuth2Flow, McpServerTable};
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp::table_access::{IdentifierField, McpIdentifierConflict};
use betterlite_db::mcp_server_encoding::request::FieldsSet;
use betterlite_db::oauth_token_resolution::TokenResolutionError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::server_payload::request::{NewMCPServerRequest, UpdateMCPServerRequest};
use betterlite_mcp::server_record::{MCPServer, OAuth2Flow};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::RwLock;
use tower::ServiceExt as _;
use tracing::subscriber::{DefaultGuard, set_default};

use crate::auth::auth_identity::AuthContext;
use crate::mcp::server_admin::ports::{
    ConfigStore, McpRegistryAdmin, McpServerStore, McpTokenMaintenance, PublicServerSetting,
    StoredConfig,
};
use crate::mcp::server_admin::{ServerAdmin, routes};
use crate::mcp::server_writes::{CreatedServer, DeletedServer, ServerWriteError, UpdatedServer};
use crate::proxy_config_state::error::ConfigStateError;

pub(crate) const CREATE_PATH: &str = "/v1/mcp/server";
pub(crate) const IMPORT_PATH: &str = "/v1/mcp/server/import";
pub(crate) const UPDATE_PATH: &str = "/v1/mcp/server";
pub(crate) const SERVER_ONE_PATH: &str = "/v1/mcp/server/test-srv-1";
pub(crate) const SERVER_TWO_PATH: &str = "/v1/mcp/server/test-srv-2";
pub(crate) const MISSING_PATH: &str = "/v1/mcp/server/test-missing";
pub(crate) const MAKE_PUBLIC_PATH: &str = "/v1/mcp/make_public";

pub(crate) const BASE_ROW: &str = r#"{"server_id":"test-srv-1","transport":"sse"}"#;
pub(crate) const SERVER_ONE: &str = r#"{"server_id":"test-srv-1","server_name":"test-weather","alias":"test-weather","transport":"sse","url":"https://mcp.example.test/sse"}"#;
pub(crate) const SERVER_TWO: &str = r#"{"server_id":"test-srv-2","server_name":"test-other","alias":"test-other","transport":"http","url":"https://mcp.example.test/http"}"#;
pub(crate) const OAUTH2_ROW: &str = r#"{"server_id":"test-srv-1","server_name":"test-weather","transport":"sse","auth_type":"oauth2","oauth2_flow":"authorization_code"}"#;
pub(crate) const DELEGATE_ROW: &str = r#"{"server_id":"test-srv-1","transport":"sse","auth_type":"oauth_delegate","dcr_bridge":true}"#;

pub(crate) const ADMIN_KEY: &str = r#"{"user_id":"test-admin","user_role":"proxy_admin"}"#;
pub(crate) const VIEWER_KEY: &str = r#"{"user_id":"test-viewer","user_role":"proxy_admin_viewer"}"#;
pub(crate) const NO_ROLE_KEY: &str = r#"{"user_id":"test-nobody"}"#;
pub(crate) const NO_USER_KEY: &str = r#"{"user_role":"proxy_admin"}"#;

pub(crate) const CREATE_BODY: &str = r#"{"server_id":"test-srv-1","server_name":"test-weather","url":"https://mcp.example.test/sse","transport":"sse"}"#;
pub(crate) const UPDATE_BODY: &str =
    r#"{"server_id":"test-srv-1","description":"updated description"}"#;
pub(crate) const IMPORT_BODY: &str = r#"{"mcp_servers":{"Test Weather":{"url":"https://mcp.example.test/sse"},"Other Connector":{"url":"https://mcp.example.test/http"}}}"#;
pub(crate) const EMPTY_CONFIG: &str = "{}";

pub(crate) fn row(json: &str) -> McpServerTable {
    serde_json::from_str(json).unwrap()
}

pub(crate) fn base_row(server_id: &str) -> McpServerTable {
    let mut table = row(BASE_ROW);
    table.server_id = server_id.to_owned();
    table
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

pub(crate) fn without_key() -> AuthContext {
    let raw = r#"{"principal_type":"human","subject":"caller","roles":[],"auth_method":"api_key"}"#;
    let principal: Principal = serde_json::from_str(raw).unwrap();
    AuthContext { principal }
}

pub(crate) fn conflict(field: IdentifierField, value: &str) -> McpIdentifierConflict {
    McpIdentifierConflict {
        field,
        value: value.to_owned(),
        server_id: String::from("test-existing"),
    }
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

#[derive(Clone, Copy)]
pub(crate) enum CreateBehavior {
    Auto,
    Conflict,
    Fails,
}

#[derive(Clone, Copy)]
pub(crate) enum UpdateBehavior {
    Auto,
    Missing,
    Conflict,
    Fails,
}

#[derive(Clone, Copy)]
pub(crate) enum DeleteBehavior {
    Auto,
    Missing,
    Fails,
}

pub(crate) struct CreateCall {
    pub(crate) payload: NewMCPServerRequest,
    pub(crate) touched_by: String,
}

pub(crate) struct UpdateCall {
    pub(crate) payload: UpdateMCPServerRequest,
    pub(crate) touched_by: String,
    pub(crate) fields_set: FieldsSet,
}

pub(crate) struct FakeStore {
    journal: Journal,
    rows: Mutex<BTreeMap<String, McpServerTable>>,
    create_behavior: Mutex<CreateBehavior>,
    update_behavior: Mutex<UpdateBehavior>,
    delete_behavior: Mutex<DeleteBehavior>,
    fail_get: AtomicBool,
    fail_all: AtomicBool,
    created: Mutex<Vec<CreateCall>>,
    updated: Mutex<Vec<UpdateCall>>,
}

impl FakeStore {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            rows: Mutex::new(BTreeMap::new()),
            create_behavior: Mutex::new(CreateBehavior::Auto),
            update_behavior: Mutex::new(UpdateBehavior::Auto),
            delete_behavior: Mutex::new(DeleteBehavior::Auto),
            fail_get: AtomicBool::new(false),
            fail_all: AtomicBool::new(false),
            created: Mutex::new(Vec::new()),
            updated: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn seed(&self, json: &str) {
        let table = row(json);
        self.rows
            .lock()
            .unwrap()
            .insert(table.server_id.clone(), table);
    }

    pub(crate) fn fail_reads(&self) {
        self.fail_get.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_listing(&self) {
        self.fail_all.store(true, Ordering::SeqCst);
    }

    pub(crate) fn create_with(&self, behavior: CreateBehavior) {
        *self.create_behavior.lock().unwrap() = behavior;
    }

    pub(crate) fn update_with(&self, behavior: UpdateBehavior) {
        *self.update_behavior.lock().unwrap() = behavior;
    }

    pub(crate) fn delete_with(&self, behavior: DeleteBehavior) {
        *self.delete_behavior.lock().unwrap() = behavior;
    }

    pub(crate) fn created(&self) -> Vec<CreateCall> {
        let calls = self.created.lock().unwrap();
        calls
            .iter()
            .map(|call| CreateCall {
                payload: call.payload.clone(),
                touched_by: call.touched_by.clone(),
            })
            .collect()
    }

    pub(crate) fn updated(&self) -> Vec<UpdateCall> {
        let calls = self.updated.lock().unwrap();
        calls
            .iter()
            .map(|call| UpdateCall {
                payload: call.payload.clone(),
                touched_by: call.touched_by.clone(),
                fields_set: call.fields_set.clone(),
            })
            .collect()
    }

    fn guard_read(&self, fail: &AtomicBool) -> Result<(), McpTableError> {
        if fail.load(Ordering::SeqCst) {
            return Err(McpTableError::MissingServerId);
        }
        Ok(())
    }
}

fn row_for_create(payload: &NewMCPServerRequest) -> McpServerTable {
    let mut table = row(BASE_ROW);
    if let Some(server_id) = &payload.server_id {
        table.server_id = server_id.clone();
    }
    table.server_name = payload.server_name.clone();
    table.alias = payload.alias.clone();
    table.url = payload.url.clone();
    table.approval_status = payload.approval_status.clone();
    table.submitted_by = payload.submitted_by.clone();
    table.auth_type = payload.auth_type;
    table.oauth2_flow = payload.oauth2_flow.map(record_flow);
    table
}

fn row_for_update(payload: &UpdateMCPServerRequest) -> McpServerTable {
    let mut table = row(BASE_ROW);
    table.server_id = payload.server_id.clone();
    table.description = payload.description.clone();
    table.alias = payload.alias.clone();
    table.auth_type = payload.auth_type;
    table
}

const fn record_flow(flow: OAuth2Flow) -> McpOAuth2Flow {
    match flow {
        OAuth2Flow::ClientCredentials => McpOAuth2Flow::ClientCredentials,
        OAuth2Flow::AuthorizationCode => McpOAuth2Flow::AuthorizationCode,
    }
}

#[async_trait]
impl McpServerStore for FakeStore {
    async fn get_server(&self, server_id: &str) -> Result<Option<McpServerTable>, McpTableError> {
        self.journal.record(format!("store.get_server:{server_id}"));
        self.guard_read(&self.fail_get)?;
        Ok(self.rows.lock().unwrap().get(server_id).cloned())
    }

    async fn get_all_servers(&self) -> Result<Vec<McpServerTable>, McpTableError> {
        self.journal.record("store.get_all_servers".to_owned());
        self.guard_read(&self.fail_all)?;
        Ok(self.rows.lock().unwrap().values().cloned().collect())
    }

    async fn create(
        &self,
        payload: &NewMCPServerRequest,
        touched_by: &str,
    ) -> Result<CreatedServer, ServerWriteError> {
        let server_id = payload.server_id.clone().unwrap_or_default();
        self.journal.record(format!("store.create:{server_id}"));
        self.created.lock().unwrap().push(CreateCall {
            payload: payload.clone(),
            touched_by: touched_by.to_owned(),
        });
        let behavior = *self.create_behavior.lock().unwrap();
        match behavior {
            CreateBehavior::Auto => Ok(CreatedServer::Created(Box::new(row_for_create(payload)))),
            CreateBehavior::Conflict => Ok(CreatedServer::Conflict(Box::new(conflict(
                IdentifierField::Alias,
                payload.alias.as_deref().unwrap_or_default(),
            )))),
            CreateBehavior::Fails => Err(ServerWriteError::MissingServerId),
        }
    }

    async fn update(
        &self,
        payload: &UpdateMCPServerRequest,
        touched_by: &str,
        fields_set: &FieldsSet,
    ) -> Result<UpdatedServer, ServerWriteError> {
        self.journal
            .record(format!("store.update:{}", payload.server_id));
        self.updated.lock().unwrap().push(UpdateCall {
            payload: payload.clone(),
            touched_by: touched_by.to_owned(),
            fields_set: fields_set.clone(),
        });
        let behavior = *self.update_behavior.lock().unwrap();
        match behavior {
            UpdateBehavior::Auto => Ok(UpdatedServer::Updated(Some(Box::new(row_for_update(
                payload,
            ))))),
            UpdateBehavior::Missing => Ok(UpdatedServer::Updated(None)),
            UpdateBehavior::Conflict => Ok(UpdatedServer::Conflict(Box::new(conflict(
                IdentifierField::ServerName,
                "test-weather",
            )))),
            UpdateBehavior::Fails => Err(ServerWriteError::MissingServerId),
        }
    }

    async fn delete(&self, server_id: &str) -> Result<Option<DeletedServer>, ServerWriteError> {
        self.journal.record(format!("store.delete:{server_id}"));
        let behavior = *self.delete_behavior.lock().unwrap();
        match behavior {
            DeleteBehavior::Auto => Ok(Some(DeletedServer {
                server_id: server_id.to_owned(),
                server_name: Some(String::from("test-weather")),
            })),
            DeleteBehavior::Missing => Ok(None),
            DeleteBehavior::Fails => Err(ServerWriteError::MissingServerId),
        }
    }
}

pub(crate) struct FakeMutator {
    journal: Journal,
    fail_add: AtomicBool,
    fail_update: AtomicBool,
    fail_remove: AtomicBool,
    fail_reload: AtomicBool,
}

impl FakeMutator {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            fail_add: AtomicBool::new(false),
            fail_update: AtomicBool::new(false),
            fail_remove: AtomicBool::new(false),
            fail_reload: AtomicBool::new(false),
        }
    }

    pub(crate) fn fail_add(&self) {
        self.fail_add.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_update(&self) {
        self.fail_update.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_remove(&self) {
        self.fail_remove.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_reload(&self) {
        self.fail_reload.store(true, Ordering::SeqCst);
    }

    fn refusal(fail: &AtomicBool) -> Result<(), MutationError> {
        if fail.load(Ordering::SeqCst) {
            return Err(MutationError::Rows(Box::new(
                McpTableError::MissingServerId,
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl McpRegistryAdmin for FakeMutator {
    async fn add(&self, server: &McpServerTable) -> Result<(), MutationError> {
        self.journal
            .record(format!("registry.add:{}", server.server_id));
        Self::refusal(&self.fail_add)
    }

    async fn update(&self, server: &McpServerTable) -> Result<(), MutationError> {
        self.journal
            .record(format!("registry.update:{}", server.server_id));
        Self::refusal(&self.fail_update)
    }

    async fn remove(&self, server: &DeletedServer) -> Result<(), MutationError> {
        self.journal
            .record(format!("registry.remove:{}", server.server_id));
        Self::refusal(&self.fail_remove)
    }

    async fn reload(&self) -> Result<(), MutationError> {
        self.journal.record("registry.reload".to_owned());
        Self::refusal(&self.fail_reload)
    }
}

pub(crate) struct FakeTokens {
    journal: Journal,
    changed: AtomicBool,
    purge_count: AtomicUsize,
    fail_purge: AtomicBool,
}

impl FakeTokens {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            changed: AtomicBool::new(false),
            purge_count: AtomicUsize::new(0),
            fail_purge: AtomicBool::new(false),
        }
    }

    pub(crate) fn mark_identity_changed(&self, changed: bool) {
        self.changed.store(changed, Ordering::SeqCst);
    }

    pub(crate) fn purge_removes(&self, count: usize) {
        self.purge_count.store(count, Ordering::SeqCst);
    }

    pub(crate) fn fail_purge(&self) {
        self.fail_purge.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl McpTokenMaintenance for FakeTokens {
    fn identity_changed(&self, _before: &McpServerTable, _after: &McpServerTable) -> bool {
        self.journal.record("tokens.identity_changed".to_owned());
        self.changed.load(Ordering::SeqCst)
    }

    async fn purge(&self, server_id: &str) -> Result<usize, TokenResolutionError> {
        self.journal.record(format!("tokens.purge:{server_id}"));
        if self.fail_purge.load(Ordering::SeqCst) {
            return Err(TokenResolutionError::Table(McpTableError::MissingServerId));
        }
        Ok(self.purge_count.load(Ordering::SeqCst))
    }
}

pub(crate) struct FakeConfig {
    journal: Journal,
    config: Mutex<StoredConfig>,
    fail_get: AtomicBool,
    fail_save: AtomicBool,
}

impl FakeConfig {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            config: Mutex::new(StoredConfig::new()),
            fail_get: AtomicBool::new(false),
            fail_save: AtomicBool::new(false),
        }
    }

    pub(crate) fn seed(&self, json: &str) {
        let config: StoredConfig = serde_json::from_str(json).unwrap();
        *self.config.lock().unwrap() = config;
    }

    pub(crate) fn fail_reads(&self) {
        self.fail_get.store(true, Ordering::SeqCst);
    }

    pub(crate) fn fail_writes(&self) {
        self.fail_save.store(true, Ordering::SeqCst);
    }

    pub(crate) fn saved(&self) -> StoredConfig {
        self.config.lock().unwrap().clone()
    }

    pub(crate) fn saved_as<T: DeserializeOwned>(&self) -> T {
        let text = serde_json::to_string(&*self.config.lock().unwrap()).unwrap();
        serde_json::from_str(&text).unwrap()
    }
}

#[async_trait]
impl ConfigStore for FakeConfig {
    async fn get_config(&self) -> Result<StoredConfig, ConfigStateError> {
        self.journal.record("config.get_config".to_owned());
        if self.fail_get.load(Ordering::SeqCst) {
            return Err(ConfigStateError::InvalidStoredSection { section: "global" });
        }
        Ok(self.config.lock().unwrap().clone())
    }

    async fn save_config(&self, config: StoredConfig) -> Result<(), ConfigStateError> {
        self.journal.record("config.save_config".to_owned());
        if self.fail_save.load(Ordering::SeqCst) {
            return Err(ConfigStateError::InvalidStoredSection { section: "global" });
        }
        *self.config.lock().unwrap() = config;
        Ok(())
    }
}

pub(crate) struct FakePublic {
    journal: Journal,
    ids: Mutex<Vec<String>>,
}

impl FakePublic {
    fn new(journal: Journal) -> Self {
        Self {
            journal,
            ids: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn ids(&self) -> Vec<String> {
        self.ids.lock().unwrap().clone()
    }
}

#[async_trait]
impl PublicServerSetting for FakePublic {
    async fn get(&self) -> Vec<String> {
        self.journal.record("public.get".to_owned());
        self.ids.lock().unwrap().clone()
    }

    async fn set(&self, ids: Vec<String>) {
        self.journal.record("public.set".to_owned());
        *self.ids.lock().unwrap() = ids;
    }
}

pub(crate) struct Fixture {
    journal: Journal,
    store: Arc<FakeStore>,
    mutator: Arc<FakeMutator>,
    tokens: Arc<FakeTokens>,
    config: Arc<FakeConfig>,
    public: Arc<FakePublic>,
    registry_servers: Vec<&'static str>,
    config_servers: Vec<&'static str>,
    database: bool,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let journal = Journal::default();
        let store = Arc::new(FakeStore::new(journal.clone()));
        let mutator = Arc::new(FakeMutator::new(journal.clone()));
        let tokens = Arc::new(FakeTokens::new(journal.clone()));
        let config = Arc::new(FakeConfig::new(journal.clone()));
        let public = Arc::new(FakePublic::new(journal.clone()));
        Self {
            journal,
            store,
            mutator,
            tokens,
            config,
            public,
            registry_servers: Vec::new(),
            config_servers: Vec::new(),
            database: true,
        }
    }

    pub(crate) fn without_database(mut self) -> Self {
        self.database = false;
        self
    }

    pub(crate) fn with_registry_server(mut self, json: &'static str) -> Self {
        self.registry_servers.push(json);
        self
    }

    pub(crate) fn with_config_server(mut self, json: &'static str) -> Self {
        self.config_servers.push(json);
        self
    }

    pub(crate) fn store(&self) -> &FakeStore {
        &self.store
    }

    pub(crate) fn mutator(&self) -> &FakeMutator {
        &self.mutator
    }

    pub(crate) fn tokens(&self) -> &FakeTokens {
        &self.tokens
    }

    pub(crate) fn config(&self) -> &FakeConfig {
        &self.config
    }

    pub(crate) fn public(&self) -> &FakePublic {
        &self.public
    }

    pub(crate) fn journal(&self) -> Vec<String> {
        self.journal.entries()
    }

    fn registry(&self) -> SharedRegistry {
        let settings = RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: true,
            internal_ip_ranges: None,
        };
        let config_servers: Vec<MCPServer> = self
            .config_servers
            .iter()
            .map(|json| serde_json::from_str(json).unwrap())
            .collect();
        let db_servers: Vec<MCPServer> = self
            .registry_servers
            .iter()
            .map(|json| serde_json::from_str(json).unwrap())
            .collect();
        let registry = ServerRegistry::new(settings, config_servers, db_servers);
        Arc::new(RwLock::new(registry))
    }

    pub(crate) fn state(&self) -> ServerAdmin {
        let store: Arc<dyn McpServerStore> = self.store.clone();
        let mutator: Arc<dyn McpRegistryAdmin> = self.mutator.clone();
        let tokens: Arc<dyn McpTokenMaintenance> = self.tokens.clone();
        let config: Arc<dyn ConfigStore> = self.config.clone();
        let public_servers: Arc<dyn PublicServerSetting> = self.public.clone();
        ServerAdmin {
            database: self
                .database
                .then(|| Arc::new(PostgresStore { pool: None })),
            store,
            registry: self.registry(),
            mutator,
            rules: PayloadRules::default(),
            sso: SsoIdentityBridgeSettings::default(),
            tokens,
            config,
            public_servers,
        }
    }

    pub(crate) fn router(&self) -> Router {
        routes(self.state())
    }
}

pub(crate) fn post(uri: &str, caller: Option<&AuthContext>, body: &str) -> Request<Body> {
    request(
        "POST",
        uri,
        caller,
        Some(("application/json", body.as_bytes())),
    )
}

pub(crate) fn put(uri: &str, caller: Option<&AuthContext>, body: &str) -> Request<Body> {
    request(
        "PUT",
        uri,
        caller,
        Some(("application/json", body.as_bytes())),
    )
}

pub(crate) fn delete(uri: &str, caller: Option<&AuthContext>) -> Request<Body> {
    request("DELETE", uri, caller, None)
}

pub(crate) fn get(uri: &str, caller: Option<&AuthContext>) -> Request<Body> {
    request("GET", uri, caller, None)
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
    posted: Option<(&str, &[u8])>,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some((content_type, _)) = posted {
        builder = builder.header("content-type", content_type);
    }
    let mut built = builder
        .body(posted.map_or_else(Body::empty, |(_, bytes)| Body::from(bytes.to_vec())))
        .unwrap();
    if let Some(context) = caller {
        built.extensions_mut().insert(context.clone());
    }
    built
}

pub(crate) async fn call(app: Router, request: Request<Body>) -> Reply {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get("content-type")
        .map(|value| value.to_str().unwrap().to_owned());
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        content_type,
        body: body.to_vec(),
    }
}

pub(crate) struct Reply {
    status: StatusCode,
    content_type: Option<String>,
    body: Vec<u8>,
}

impl Reply {
    pub(crate) const fn status(&self) -> StatusCode {
        self.status
    }

    pub(crate) fn content_type(&self) -> Option<String> {
        self.content_type.clone()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.body.is_empty()
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.body.clone()).unwrap()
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

    pub(crate) fn text_detail(&self) -> String {
        self.json::<TextDetail>().detail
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
struct TextDetail {
    detail: String,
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
}

#[derive(Debug, Deserialize)]
pub(crate) struct ConnectorReply {
    pub(crate) imported: Vec<ConnectorResult>,
    pub(crate) skipped: Vec<ConnectorSkipped>,
    pub(crate) errors: Vec<ConnectorFailure>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ConnectorResult {
    pub(crate) name: String,
    pub(crate) server_id: String,
    pub(crate) alias: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ConnectorSkipped {
    pub(crate) name: String,
    pub(crate) reason: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ConnectorFailure {
    pub(crate) name: String,
    pub(crate) error: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct MakePublicReply {
    pub(crate) message: String,
    pub(crate) public_mcp_servers: Vec<String>,
    pub(crate) updated_by: Option<String>,
}

#[derive(Clone, Default)]
pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn capture() -> (Captured, DefaultGuard) {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .finish();
    (captured, set_default(subscriber))
}
