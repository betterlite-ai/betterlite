use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::{Future, ready};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderValue, Request, StatusCode};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::request_quota_view::RequestQuotaViewExt as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_config::sections::mcp_management_mode::ManagementMode;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::managed_resource_rows::mcp::McpServerTable;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_mcp::access::AccessError;
use betterlite_mcp::registry::resolution::ServerAccessCheck;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_mcp::registry_reload::error::MutationError;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tools::schemas::McpTool;
use betterlite_server_management::resource_delegation::team_read::TeamReadError;
use chrono::{NaiveDate, NaiveDateTime};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::sync::RwLock;
use tower::ServiceExt as _;

use crate::auth::auth_identity::AuthContext;
use crate::mcp::catalog_views::discovery::DiscoveryCatalog;
use crate::mcp::catalog_views::ports::{
    CatalogClock, CatalogConnections, CatalogDatabase, CatalogHealth, CatalogTeams, ToolLister,
};
use crate::mcp::catalog_views::{CatalogViews, routes};
use crate::mcp::management_server_access::AccessibleServerSources;

pub(crate) const ADMIN_KEY: &str = r#"{"user_id":"test-admin","user_role":"proxy_admin"}"#;
pub(crate) const USER_KEY: &str = r#"{"user_id":"test-user"}"#;
pub(crate) const NO_ROLE_KEY: &str = r#"{"user_role":"proxy_admin"}"#;
pub(crate) const RESTRICTED_KEY: &str =
    r#"{"user_id":"test-restricted","allowed_routes":["/v1/mcp/server"]}"#;
pub(crate) const RESTRICTED_ADMIN_KEY: &str =
    r#"{"user_id":"test-admin","user_role":"proxy_admin","allowed_routes":["/v1/mcp/server"]}"#;
pub(crate) const UI_KEY: &str =
    r#"{"user_id":"test-user","team_id":"litellm-dashboard","user_role":"proxy_admin"}"#;

pub(crate) const SERVER_ONE: &str = r#"{"server_id":"test-srv-1","name":"test_weather","server_name":"test_weather","alias":"test_weather","transport":"sse","url":"https://mcp.example.test/sse"}"#;

pub(crate) const CLOCK_TEXT: &str = "2026-01-02T03:04:05.123456";

pub(crate) fn row(json: &str) -> McpServerTable {
    serde_json::from_str(json).expect("the row fixture parses")
}

pub(crate) fn record(json: &str) -> MCPServer {
    serde_json::from_str(json).expect("the server fixture parses")
}

pub(crate) fn key(fields: &str) -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> =
        serde_json::from_str(fields).expect("the key fixture parses");
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("the key fixture builds")
}

pub(crate) fn context(fields: &str) -> AuthContext {
    let raw = r#"{"principal_type":"human","subject":"caller","roles":[],"auth_method":"api_key"}"#;
    let mut principal: Principal = serde_json::from_str(raw).expect("the principal fixture parses");
    principal.source_key = SourceKey(Some(key(fields)));
    AuthContext { principal }
}

pub(crate) fn admin() -> AuthContext {
    context(ADMIN_KEY)
}

pub(crate) fn user() -> AuthContext {
    context(USER_KEY)
}

pub(crate) fn team(team_id: &str, members: &[(&str, &str)]) -> LiteLLMTeamTableCachedObj {
    let mut fields = BTreeMap::new();
    fields.insert("team_id".to_owned(), JsonData::String(team_id.to_owned()));
    let listed: Vec<JsonData> = members
        .iter()
        .map(|(user_id, role)| {
            JsonData::Object(BTreeMap::from([
                (
                    String::from("user_id"),
                    JsonData::String((*user_id).to_owned()),
                ),
                (String::from("role"), JsonData::String((*role).to_owned())),
            ]))
        })
        .collect();
    fields.insert("members_with_roles".to_owned(), JsonData::Array(listed));
    LiteLLMTeamTableCachedObj::try_from(JsonData::Object(fields)).expect("the team fixture parses")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("source failure {number}")]
pub(crate) struct SourceFailure {
    pub(crate) number: u8,
}

#[derive(Debug, thiserror::Error)]
#[error("the MCP server access check failed")]
pub(crate) struct AccessFailure;

#[derive(Default)]
pub(crate) struct FakeAccess {
    allows: bool,
    fails: bool,
    asked: Mutex<Vec<String>>,
}

impl FakeAccess {
    pub(crate) const fn allowing(allows: bool) -> Self {
        Self {
            allows,
            fails: false,
            asked: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn asked(&self) -> Vec<String> {
        self.asked.lock().expect("the access log lock").clone()
    }
}

impl ServerAccessCheck for FakeAccess {
    type Error = AccessFailure;

    fn can_access(
        &self,
        _auth: &UserAPIKeyAuth,
        server_id: &str,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        self.asked
            .lock()
            .expect("the access log lock")
            .push(server_id.to_owned());
        if self.fails {
            return ready(Err(AccessFailure));
        }
        ready(Ok(self.allows))
    }
}

fn record_call<T>(calls: &Mutex<Vec<T>>, value: T, label: &str) {
    calls.lock().expect(label).push(value);
}

fn take<T>(answer: &Mutex<Option<T>>, label: &str) -> Option<T> {
    answer.lock().expect(label).take()
}

fn database_port(database: &Arc<FakeDatabase>) -> Arc<dyn CatalogDatabase> {
    Arc::clone(database)
}

pub(crate) struct FakeSources {
    contexts: Mutex<Result<Vec<UserAPIKeyAuth>, SourceFailure>>,
    tables: Mutex<VecDeque<Result<Vec<McpServerTable>, SourceFailure>>>,
    context_calls: AtomicUsize,
}

impl FakeSources {
    pub(crate) fn answering(
        contexts: Vec<UserAPIKeyAuth>,
        tables: Vec<Vec<McpServerTable>>,
    ) -> Self {
        Self {
            contexts: Mutex::new(Ok(contexts)),
            tables: Mutex::new(tables.into_iter().map(Ok).collect()),
            context_calls: AtomicUsize::new(0),
        }
    }

    pub(crate) fn failing_contexts() -> Self {
        Self {
            contexts: Mutex::new(Err(SourceFailure { number: 1_u8 })),
            tables: Mutex::new(VecDeque::new()),
            context_calls: AtomicUsize::new(0),
        }
    }

    pub(crate) fn failing_tables(contexts: Vec<UserAPIKeyAuth>) -> Self {
        let sources = Self::answering(contexts, Vec::new());
        *sources.tables.lock().expect("the tables lock") =
            VecDeque::from([Err(SourceFailure { number: 2_u8 })]);
        sources
    }

    pub(crate) fn contexts_asked(&self) -> usize {
        self.context_calls.load(Ordering::SeqCst)
    }
}

impl Default for FakeSources {
    fn default() -> Self {
        Self::answering(Vec::new(), Vec::new())
    }
}

impl AccessibleServerSources for FakeSources {
    type Error = SourceFailure;

    fn effective_auth_contexts(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, Self::Error>> + Send {
        self.context_calls.fetch_add(1, Ordering::SeqCst);
        ready(self.contexts.lock().expect("the contexts lock").clone())
    }

    fn allowed_server_tables(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<McpServerTable>, Self::Error>> + Send {
        let answer = self
            .tables
            .lock()
            .expect("the tables lock")
            .pop_front()
            .unwrap_or_else(|| Ok(Vec::new()));
        ready(answer)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ContextCall {
    pub(crate) user_id: Option<String>,
    pub(crate) server_ids: Option<Vec<String>>,
    pub(crate) checked: Vec<String>,
}

// The typed failure the fake tool lister and health port answer with; the catalogs render it as a 500
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(crate) struct FakePortFailure {
    pub(crate) message: String,
}

#[derive(Default)]
pub(crate) struct FakeHealth {
    unfiltered: Mutex<Vec<McpServerTable>>,
    contexts: Mutex<VecDeque<Vec<McpServerTable>>>,
    check_answer: Mutex<Option<Result<McpServerTable, String>>>,
    added: Mutex<Vec<McpServerTable>>,
    unfiltered_calls: Mutex<Vec<Option<Vec<String>>>>,
    context_calls: Mutex<Vec<ContextCall>>,
    checked: Mutex<Vec<String>>,
}

impl FakeHealth {
    pub(crate) fn with_unfiltered(&self, rows: Vec<McpServerTable>) {
        *self.unfiltered.lock().expect("the health rows lock") = rows;
    }

    pub(crate) fn push_context(&self, rows: Vec<McpServerTable>) {
        self.contexts
            .lock()
            .expect("the health contexts lock")
            .push_back(rows);
    }

    pub(crate) fn answer_check(&self, checked: McpServerTable) {
        *self.check_answer.lock().expect("the check answer lock") = Some(Ok(checked));
    }

    pub(crate) fn fail_check(&self, message: &str) {
        *self.check_answer.lock().expect("the check answer lock") = Some(Err(message.to_owned()));
    }

    pub(crate) fn added(&self) -> Vec<McpServerTable> {
        self.added.lock().expect("the added rows lock").clone()
    }

    pub(crate) fn checked(&self) -> Vec<String> {
        self.checked.lock().expect("the checked ids lock").clone()
    }

    pub(crate) fn unfiltered_calls(&self) -> Vec<Option<Vec<String>>> {
        self.unfiltered_calls
            .lock()
            .expect("the unfiltered calls lock")
            .clone()
    }

    pub(crate) fn context_calls(&self) -> Vec<ContextCall> {
        self.context_calls
            .lock()
            .expect("the context calls lock")
            .clone()
    }
}

#[async_trait]
impl CatalogHealth for FakeHealth {
    type Error = FakePortFailure;

    async fn with_health_and_teams(
        &self,
        auth: Option<&UserAPIKeyAuth>,
        server_ids: Option<&[String]>,
        checked: &BTreeSet<String>,
    ) -> Vec<McpServerTable> {
        self.context_calls
            .lock()
            .expect("the context calls lock")
            .push(ContextCall {
                user_id: auth
                    .and_then(|caller| caller.request_quota_view().user_id.map(str::to_owned)),
                server_ids: server_ids.map(<[String]>::to_vec),
                checked: checked.iter().cloned().collect(),
            });
        self.contexts
            .lock()
            .expect("the health contexts lock")
            .pop_front()
            .unwrap_or_default()
    }

    async fn with_health_unfiltered(&self, server_ids: Option<&[String]>) -> Vec<McpServerTable> {
        self.unfiltered_calls
            .lock()
            .expect("the unfiltered calls lock")
            .push(server_ids.map(<[String]>::to_vec));
        server_ids.map_or_else(
            || {
                self.unfiltered
                    .lock()
                    .expect("the health rows lock")
                    .clone()
            },
            |ids| {
                self.unfiltered
                    .lock()
                    .expect("the health rows lock")
                    .iter()
                    .filter(|row| ids.contains(&row.server_id))
                    .cloned()
                    .collect()
            },
        )
    }

    async fn check_server(&self, server_id: &str) -> Result<McpServerTable, FakePortFailure> {
        record_call(&self.checked, server_id.to_owned(), "the checked ids lock");
        match take(&self.check_answer, "the check answer lock") {
            Some(Ok(row)) => Ok(row),
            Some(Err(message)) => Err(FakePortFailure { message }),
            None => Ok(row(&format!(
                r#"{{"server_id":"{server_id}","transport":"http"}}"#
            ))),
        }
    }

    async fn add_server(&self, server: &McpServerTable) -> Result<(), MutationError> {
        self.added
            .lock()
            .expect("the added rows lock")
            .push(server.clone());
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct FakeDatabase {
    tables: Mutex<Option<Result<Vec<McpServerTable>, McpTableError>>>,
    server: Mutex<Option<Result<Option<McpServerTable>, McpTableError>>>,
    credentials: Mutex<Option<Result<BTreeSet<String>, McpTableError>>>,
    credential_calls: Mutex<Vec<(String, Vec<String>)>>,
}

impl FakeDatabase {
    pub(crate) fn answering_tables(&self, rows: Vec<McpServerTable>) {
        *self.tables.lock().expect("the tables lock") = Some(Ok(rows));
    }

    pub(crate) fn failing_tables(&self) {
        *self.tables.lock().expect("the tables lock") = Some(Err(McpTableError::MissingServerId));
    }

    pub(crate) fn answering_server(&self, found: Option<McpServerTable>) {
        *self.server.lock().expect("the server lock") = Some(Ok(found));
    }

    pub(crate) fn failing_server(&self) {
        *self.server.lock().expect("the server lock") = Some(Err(McpTableError::MissingServerId));
    }

    pub(crate) fn answering_credentials(&self, ids: &[&str]) {
        let set: BTreeSet<String> = ids.iter().map(|id| (*id).to_owned()).collect();
        *self.credentials.lock().expect("the credentials lock") = Some(Ok(set));
    }

    pub(crate) fn credential_calls(&self) -> Vec<(String, Vec<String>)> {
        self.credential_calls
            .lock()
            .expect("the credential calls lock")
            .clone()
    }
}

#[async_trait]
impl CatalogDatabase for FakeDatabase {
    async fn server_tables(&self) -> Result<Vec<McpServerTable>, McpTableError> {
        self.tables
            .lock()
            .expect("the tables lock")
            .take()
            .unwrap_or_else(|| Ok(Vec::new()))
    }

    async fn server(&self, _server_id: &str) -> Result<Option<McpServerTable>, McpTableError> {
        take(&self.server, "the server lock").unwrap_or_else(|| Ok(None))
    }

    async fn credential_server_ids(
        &self,
        user_id: &str,
        server_ids: &[String],
    ) -> Result<BTreeSet<String>, McpTableError> {
        self.credential_calls
            .lock()
            .expect("the credential calls lock")
            .push((user_id.to_owned(), server_ids.to_vec()));
        self.credentials
            .lock()
            .expect("the credentials lock")
            .take()
            .unwrap_or_else(|| Ok(BTreeSet::new()))
    }
}

#[derive(Default)]
pub(crate) struct FakeTeams {
    team: Mutex<Option<LiteLLMTeamTableCachedObj>>,
    allowed: Mutex<Option<Result<BTreeSet<String>, TeamReadError<McpTableError>>>>,
    team_calls: Mutex<Vec<String>>,
    allowed_calls: AtomicUsize,
}

impl FakeTeams {
    pub(crate) fn with_team(&self, loaded: LiteLLMTeamTableCachedObj) {
        *self.team.lock().expect("the team lock") = Some(loaded);
    }

    pub(crate) fn with_allowed(&self, ids: &[&str]) {
        let set: BTreeSet<String> = ids.iter().map(|id| (*id).to_owned()).collect();
        *self.allowed.lock().expect("the allowed lock") = Some(Ok(set));
    }

    pub(crate) fn team_calls(&self) -> Vec<String> {
        self.team_calls.lock().expect("the team calls lock").clone()
    }

    pub(crate) fn allowed_calls(&self) -> usize {
        self.allowed_calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl CatalogTeams for FakeTeams {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        self.team_calls
            .lock()
            .expect("the team calls lock")
            .push(team_id.to_owned());
        self.team
            .lock()
            .expect("the team lock")
            .as_ref()
            .map_or_else(
                || {
                    Err(TeamLookupError::TeamNotFound {
                        team_id: team_id.to_owned(),
                    })
                },
                |loaded| Ok(loaded.clone()),
            )
    }

    async fn allowed_server_ids(
        &self,
        _team: &LiteLLMTeamTableCachedObj,
    ) -> Result<BTreeSet<String>, TeamReadError<McpTableError>> {
        self.allowed_calls.fetch_add(1, Ordering::SeqCst);
        self.allowed
            .lock()
            .expect("the allowed lock")
            .take()
            .unwrap_or_else(|| Ok(BTreeSet::new()))
    }
}

#[derive(Default)]
pub(crate) struct FakeConnections {
    reachable: Mutex<BTreeSet<String>>,
    calls: Mutex<Vec<String>>,
}

impl FakeConnections {
    pub(crate) fn with_reachable(&self, ids: &[&str]) {
        *self.reachable.lock().expect("the reachable lock") =
            ids.iter().map(|id| (*id).to_owned()).collect();
    }

    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("the calls lock").clone()
    }
}

#[async_trait]
impl CatalogConnections for FakeConnections {
    async fn reachable_server_ids(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> Result<BTreeSet<String>, AccessError> {
        self.calls.lock().expect("the calls lock").push(
            auth.request_quota_view()
                .user_id
                .map(str::to_owned)
                .unwrap_or_default(),
        );
        Ok(self.reachable.lock().expect("the reachable lock").clone())
    }
}

#[derive(Default)]
pub(crate) struct FakeTools {
    answer: Mutex<Option<Result<Vec<McpTool>, String>>>,
    calls: Mutex<Vec<Option<String>>>,
}

impl FakeTools {
    pub(crate) fn answering(&self, tools: Vec<McpTool>) {
        *self.answer.lock().expect("the tools answer lock") = Some(Ok(tools));
    }

    pub(crate) fn failing(&self, message: &str) {
        *self.answer.lock().expect("the tools answer lock") = Some(Err(message.to_owned()));
    }

    pub(crate) fn calls(&self) -> Vec<Option<String>> {
        self.calls.lock().expect("the tools calls lock").clone()
    }
}

#[async_trait]
impl ToolLister for FakeTools {
    type Error = FakePortFailure;

    async fn list_tools(&self, auth: &UserAPIKeyAuth) -> Result<Vec<McpTool>, FakePortFailure> {
        self.calls
            .lock()
            .expect("the tools calls lock")
            .push(auth.request_quota_view().user_id.map(str::to_owned));
        match self.answer.lock().expect("the tools answer lock").take() {
            Some(Ok(tools)) => Ok(tools),
            Some(Err(message)) => Err(FakePortFailure { message }),
            None => Ok(Vec::new()),
        }
    }
}

pub(crate) struct FixedClock {
    pub(crate) now: NaiveDateTime,
}

impl CatalogClock for FixedClock {
    fn now_local(&self) -> NaiveDateTime {
        self.now
    }
}

pub(crate) struct Fixture {
    pub(crate) config_servers: Vec<&'static str>,
    pub(crate) public_ids: Vec<String>,
    pub(crate) health: Arc<FakeHealth>,
    pub(crate) database: Option<Arc<FakeDatabase>>,
    pub(crate) teams: Arc<FakeTeams>,
    pub(crate) access: Arc<FakeAccess>,
    pub(crate) sources: Arc<FakeSources>,
    pub(crate) connections: Arc<FakeConnections>,
    pub(crate) tools: Arc<FakeTools>,
    pub(crate) mode: ManagementMode,
    pub(crate) enable_mcp_registry: bool,
    pub(crate) prefix_policy: PrefixPolicy,
    pub(crate) clock: Arc<FixedClock>,
    pub(crate) network: TrustedNetworkSettings,
    pub(crate) gateway_name: String,
    pub(crate) gateway_description: String,
    pub(crate) discovery: DiscoveryCatalog,
}

impl Fixture {
    pub(crate) fn new() -> Self {
        let clock = FixedClock {
            now: NaiveDate::from_ymd_opt(2026, 1, 2)
                .and_then(|date| date.and_hms_micro_opt(3, 4, 5, 123_456))
                .expect("the clock fixture builds"),
        };
        Self {
            config_servers: Vec::new(),
            public_ids: Vec::new(),
            health: Arc::new(FakeHealth::default()),
            database: Some(Arc::new(FakeDatabase::default())),
            teams: Arc::new(FakeTeams::default()),
            access: Arc::new(FakeAccess::allowing(false)),
            sources: Arc::new(FakeSources::default()),
            connections: Arc::new(FakeConnections::default()),
            tools: Arc::new(FakeTools::default()),
            mode: ManagementMode::Restricted,
            enable_mcp_registry: true,
            prefix_policy: PrefixPolicy::default(),
            clock: Arc::new(clock),
            network: TrustedNetworkSettings {
                proxy_base_url: String::from("https://gateway.example.test"),
                use_x_forwarded_for: false,
                trusted_proxy_ranges: None,
                mcp_trusted_proxy_ranges: None,
                mcp_xff_num_trusted_hops: None,
            },
            gateway_name: String::from("litellm-mcp-server"),
            gateway_description: String::from("MCP Server for LiteLLM"),
            discovery: DiscoveryCatalog::default(),
        }
    }

    pub(crate) fn without_database(mut self) -> Self {
        self.database = None;
        self
    }

    pub(crate) fn with_config_server(mut self, json: &'static str) -> Self {
        self.config_servers.push(json);
        self
    }

    pub(crate) fn publishing(mut self, ids: &[&str]) -> Self {
        self.public_ids = ids.iter().map(|id| (*id).to_owned()).collect();
        self
    }

    pub(crate) fn view_all(mut self) -> Self {
        self.mode = ManagementMode::ViewAll;
        self
    }

    pub(crate) fn registry_disabled(mut self) -> Self {
        self.enable_mcp_registry = false;
        self
    }

    pub(crate) fn with_short_prefixes(mut self) -> Self {
        self.prefix_policy = PrefixPolicy {
            separator: String::from("-"),
            short_prefix_enabled: true,
        };
        self
    }

    pub(crate) fn with_discovery(mut self, catalog: DiscoveryCatalog) -> Self {
        self.discovery = catalog;
        self
    }

    pub(crate) fn registry(&self) -> SharedRegistry {
        let config_servers: Vec<MCPServer> =
            self.config_servers.iter().copied().map(record).collect();
        let settings = RegistrySettings {
            public_mcp_servers: self.public_ids.clone(),
            public_hub_strict: true,
            internal_ip_ranges: None,
        };
        Arc::new(RwLock::new(ServerRegistry::new(
            settings,
            config_servers,
            Vec::new(),
        )))
    }

    pub(crate) fn views(
        &self,
    ) -> CatalogViews<FakeAccess, FakeSources, FakePortFailure, FakePortFailure> {
        let health = Arc::clone(&self.health);
        let teams = Arc::clone(&self.teams);
        let connections = Arc::clone(&self.connections);
        let tools = Arc::clone(&self.tools);
        let clock = Arc::clone(&self.clock);
        let database: Option<Arc<dyn CatalogDatabase>> = self.database.as_ref().map(database_port);
        CatalogViews {
            registry: self.registry(),
            health,
            database,
            teams,
            access: Arc::clone(&self.access),
            sources: Arc::clone(&self.sources),
            connections,
            tools,
            mode: self.mode,
            enable_mcp_registry: self.enable_mcp_registry,
            prefix_policy: self.prefix_policy.clone(),
            clock,
            network: self.network.clone(),
            gateway_name: self.gateway_name.clone(),
            gateway_description: self.gateway_description.clone(),
            discovery: self.discovery.clone(),
        }
    }

    pub(crate) fn router(&self) -> Router {
        routes(self.views())
    }
}

pub(crate) fn get_for(uri: &str, caller: &AuthContext) -> Request<Body> {
    let mut request = Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("the request builds");
    request.extensions_mut().insert(caller.clone());
    request
}

pub(crate) fn get_anonymous(uri: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .expect("the request builds")
}

pub(crate) fn with_header(
    mut request: Request<Body>,
    name: &'static str,
    value: &str,
) -> Request<Body> {
    request.headers_mut().insert(
        name,
        HeaderValue::from_str(value).expect("the header value builds"),
    );
    request
}

pub(crate) fn with_peer(mut request: Request<Body>, address: SocketAddr) -> Request<Body> {
    request.extensions_mut().insert(ConnectInfo(address));
    request
}

pub(crate) async fn call(app: Router, request: Request<Body>) -> Reply {
    let response = app.oneshot(request).await.expect("the route answers");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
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

    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.body.clone()).expect("the body is UTF-8")
    }

    pub(crate) fn json<T>(&self) -> T
    where
        T: DeserializeOwned,
    {
        serde_json::from_slice(&self.body).expect("the body is the expected JSON")
    }

    pub(crate) fn text_detail(&self) -> String {
        self.json::<TextDetail>().detail
    }

    pub(crate) fn object_error(&self) -> String {
        self.json::<ObjectDetail>().detail.error
    }

    pub(crate) fn error_envelope(&self) -> ErrorPayload {
        self.json::<ErrorEnvelope>().error
    }

    pub(crate) fn issues(&self) -> Vec<TestIssue> {
        self.json::<IssuesDetail>().detail
    }
}

#[derive(Deserialize)]
struct TextDetail {
    detail: String,
}

#[derive(Deserialize)]
struct ObjectDetail {
    detail: ObjectError,
}

#[derive(Deserialize)]
struct ObjectError {
    error: String,
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ErrorPayload,
}

#[derive(Deserialize)]
struct IssuesDetail {
    detail: Vec<TestIssue>,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct ErrorPayload {
    pub(crate) message: String,
    #[serde(rename = "type")]
    pub(crate) kind: String,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
pub(crate) struct TestIssue {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) loc: Vec<String>,
    pub(crate) msg: String,
}
