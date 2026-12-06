#![cfg(test)]

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_guardrail_policy::GuardrailPolicySettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp_user_credentials::types::CredentialError;
use betterlite_mcp::client::tools::result::{
    CallToolResult, ContentBlock, TextContent, ToolCallResult,
};
use betterlite_mcp::credential_contracts::byok_cache::{
    BYOK_CREDENTIAL_CACHE_MAX_SIZE, BYOK_CREDENTIAL_CACHE_TTL_SECS, ByokCredentialCache,
    SystemClock,
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use betterlite_mcp::wire_compat::tool_outcome::{TextResult, ToolOutcome, WireCompat};
use betterlite_policy::registry::PolicyRegistry;
use betterlite_prompts::arguments::json::Object;
use chrono::Utc;
use secrecy::{ExposeSecret as _, SecretString};

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::mcp::catalog_guard::headers::HeaderSanitizeContext;
use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_auth::HeaderInput;
use crate::mcp::ops_auth::byok::{ByokChecks, CredentialRead};
use crate::mcp::ops_execution::calls::CallContext;
use crate::mcp::ops_execution::error::ExecutionError;
use crate::mcp::ops_execution::execute::Operations;
use crate::mcp::ops_execution::guardrails::PostCallGuardrails;
use crate::mcp::ops_execution::local::{LocalCall, LocalToolError, LocalTools};
use crate::mcp::ops_execution::logging::{CallRecord, LogError, ToolCallLog};
use crate::mcp::ops_execution::managed::{ManagedCall, ManagedError, ManagedTools};
use crate::mcp::ops_execution::route::Routing;
use crate::mcp::ops_execution::types::{
    Call, CallFailure, RequestData, StandardLoggingMcpToolCall,
};
use crate::mcp::ops_execution::virtual_dispatch::{
    VirtualCall, VirtualLogging, VirtualLoggingRequest, VirtualProxyCall, VirtualToolCall,
    VirtualTools,
};
use crate::mcp::ops_execution::warm_up::ToolWarmUp;
use crate::mcp::search_handlers::error::SearchHandlerError;
use crate::mcp::search_handlers::types::{
    AgentSearchRequest, McpToolSearchRequest, SkillSearchRequest,
};
use crate::mcp::tool_precheck::checks::KeyTeamToolAccess;
use crate::mcp::tool_precheck::hooks::{AuthGuardrailsInputs, McpGuardrailHooks};

pub type TestOperations<'deps> = Operations<
    'deps,
    FakeRouting,
    FakeManaged,
    FakeLocal,
    FakePost,
    FakeLog,
    FakeWarmUp,
    FakeStore,
    io::Error,
>;

pub type TestResult = Result<ToolCallResult, ExecutionError<io::Error>>;

static EMPTY_NAMES: [String; 0] = [];
static EMPTY_RAW: [(String, SecretString); 0] = [];
static HEADER_CONTEXT: HeaderSanitizeContext<'static> = HeaderSanitizeContext {
    upstream_credential_names: &EMPTY_NAMES,
    identity_header_names: &EMPTY_NAMES,
    custom_key_header_name: None,
    client_side_auth_header_name: "authorization",
};

pub fn server_fixture(fields: &str) -> MCPServer {
    serde_json::from_str(fields).expect("the server fixture builds")
}

pub fn arguments_fixture(fields: &str) -> ToolArguments {
    serde_json::from_str(fields).expect("the arguments fixture builds")
}

pub fn auth_fixture(fields: &str) -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> =
        serde_json::from_str(fields).expect("the auth fixture builds");
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("the auth record builds")
}

pub fn plain_result(value: &str) -> CallToolResult {
    CallToolResult {
        content: vec![ContentBlock::Text(TextContent {
            text: value.to_owned(),
            extra: Object::new(),
        })],
        is_error: false,
        structured_content: None,
        meta: None,
    }
}

pub fn error_result(value: &str) -> CallToolResult {
    CallToolResult {
        is_error: true,
        ..plain_result(value)
    }
}

pub fn complete_result(result: CallToolResult) -> ToolCallResult {
    ToolCallResult::Complete(result)
}

pub fn tool_call_request<'call>(
    name: &'call str,
    arguments: &'call ToolArguments,
    allowed: &'call [MCPServer],
    request_data: &'call RequestData,
) -> Call<'call> {
    Call {
        name,
        arguments,
        allowed_servers: allowed,
        requested_server_id: None,
        auth: None,
        mcp_auth_header: None,
        server_auth_headers: None,
        oauth2_headers: None,
        raw_headers: &EMPTY_RAW,
        client_ip: None,
        root_path: "/",
        scalar_root_path: "/",
        guardrail_context: None,
        request_data,
        wire_compat: WireCompat::Legacy,
        start_time: Utc::now().fixed_offset(),
    }
}

pub fn request_data_fixture(fields: &str) -> RequestData {
    serde_json::from_str(fields).expect("the request data fixture builds")
}

pub fn json_fixture(fields: &str) -> JsonValue {
    serde_json::from_str(fields).expect("the json fixture builds")
}

pub fn upstream_auth_fixture(status: u16) -> UpstreamAuthError {
    UpstreamAuthError {
        status_code: status,
        www_authenticate: Some("Bearer resource_metadata=\"https://idp/.well-known\"".to_owned()),
        server_name: "srv".to_owned(),
    }
}

pub fn hook_error_fixture(status: u16, detail: &str) -> ProxyHookError {
    ProxyHookError::Http {
        status,
        detail: detail.to_owned(),
    }
}

#[derive(Clone, Default)]
pub struct Events(Arc<Mutex<Vec<String>>>);

impl Events {
    pub fn push(&self, label: &str) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(label.to_owned());
    }

    pub fn labels(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[derive(Clone)]
pub struct FakeRouting {
    pub servers: Vec<MCPServer>,
    pub policy: PrefixPolicy,
    pub exposes: bool,
}

impl Default for FakeRouting {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            policy: PrefixPolicy::default(),
            exposes: true,
        }
    }
}

impl Routing for FakeRouting {
    fn policy(&self) -> &PrefixPolicy {
        &self.policy
    }

    fn registry_servers(&self) -> Vec<&MCPServer> {
        self.servers.iter().collect()
    }

    fn prefixes_of(&self, server: &MCPServer) -> Vec<String> {
        vec![server.fields.name.clone()]
    }

    fn server_for_tool_name(&self, name: &str) -> Option<MCPServer> {
        self.servers
            .iter()
            .find(|server| name.starts_with(&format!("{}-", server.fields.name)))
            .cloned()
    }

    fn server_owning_prefix(&self, name: &str) -> Option<MCPServer> {
        self.server_for_tool_name(name)
    }

    fn exposes_tool(&self, _server: &MCPServer, _tool_name: &str) -> bool {
        self.exposes
    }
}

#[derive(Clone, Default)]
pub struct FakeManaged {
    pub state: Arc<Mutex<ManagedState>>,
    pub events: Events,
}

#[derive(Default)]
pub struct ManagedState {
    pub calls: Vec<ManagedRecord>,
    pub reply: Option<Result<ToolCallResult, ManagedError>>,
}

pub struct ManagedRecord {
    pub server_name: String,
    pub name: String,
    pub arguments: ToolArguments,
    pub header: Option<String>,
}

#[async_trait]
impl ManagedTools for FakeManaged {
    async fn call(&self, request: ManagedCall<'_>) -> Result<ToolCallResult, ManagedError> {
        self.events.push("managed");
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.calls.push(ManagedRecord {
            server_name: request.server_name.to_owned(),
            name: request.name.to_owned(),
            arguments: request.arguments.clone(),
            header: recorded_header(&request.context),
        });
        state
            .reply
            .take()
            .unwrap_or(Ok(complete_result(plain_result("managed"))))
    }
}

#[derive(Clone, Default)]
pub struct FakeLocal {
    pub state: Arc<Mutex<LocalState>>,
    pub events: Events,
}

#[derive(Default)]
pub struct LocalState {
    pub exposes: Vec<String>,
    pub calls: Vec<LocalRecord>,
    pub reply: Option<Result<ToolOutcome, LocalToolError>>,
}

pub struct LocalRecord {
    pub name: String,
    pub server: Option<String>,
    pub arguments: ToolArguments,
    pub header: Option<String>,
}

#[async_trait]
impl LocalTools for FakeLocal {
    fn exposes(&self, name: &str) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .exposes
            .iter()
            .any(|entry| entry == name)
    }

    async fn call(&self, request: LocalCall<'_>) -> Result<ToolOutcome, LocalToolError> {
        self.events.push("local");
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let reply = state.reply.take();
        state.calls.push(LocalRecord {
            name: request.name.to_owned(),
            server: request.server.map(|server| server.fields.name.clone()),
            arguments: request.arguments.clone(),
            header: recorded_header(&request.context),
        });
        drop(state);
        reply.unwrap_or(Ok(ToolOutcome::Text(TextResult {
            text: "local".to_owned(),
        })))
    }
}

fn recorded_header(context: &CallContext<'_>) -> Option<String> {
    context
        .mcp_auth_header
        .as_ref()
        .map(|value| value.expose_secret().to_owned())
}

#[derive(Clone, Default)]
pub struct FakePost {
    pub state: Arc<Mutex<PostState>>,
    pub events: Events,
}

#[derive(Default)]
pub struct PostState {
    pub calls: Vec<PostRecord>,
    pub reply: Option<Result<CallToolResult, ProxyHookError>>,
}

pub struct PostRecord {
    pub request_data: RequestData,
    pub has_auth: bool,
}

#[async_trait]
impl PostCallGuardrails for FakePost {
    async fn post_mcp_call(
        &self,
        result: CallToolResult,
        request_data: &RequestData,
        auth: Option<&UserAPIKeyAuth>,
    ) -> Result<CallToolResult, ProxyHookError> {
        self.events.push("post");
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.calls.push(PostRecord {
            request_data: request_data.clone(),
            has_auth: auth.is_some(),
        });
        match state.reply.take() {
            Some(reply) => reply,
            None => Ok(result),
        }
    }
}

#[derive(Clone, Default)]
pub struct FakeLog {
    pub state: Arc<Mutex<LogState>>,
    pub details: Option<RequestData>,
}

#[derive(Default)]
pub struct LogState {
    pub records: Vec<Recorded>,
    pub suppresses: usize,
    pub metadata: Vec<(StandardLoggingMcpToolCall, String)>,
    pub rewrite: Option<Result<CallToolResult, LogError>>,
    pub record_failure: Option<LogError>,
    pub post_failures: Vec<PostFailure>,
}

pub enum Recorded {
    Success(CallToolResult),
    Failure(CallFailure),
}

#[derive(Clone)]
pub struct PostFailure {
    pub error_type: String,
    pub route: String,
    pub request_data: RequestData,
}

impl FakeLog {
    pub fn set_rewrite(&self, reply: Result<CallToolResult, LogError>) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rewrite = Some(reply);
    }

    pub fn fail_records(&self, error: LogError) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record_failure = Some(error);
    }

    pub fn success_records(&self) -> Vec<CallToolResult> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .records
            .iter()
            .filter_map(|record| match record {
                Recorded::Success(result) => Some(result.clone()),
                Recorded::Failure(_) => None,
            })
            .collect()
    }

    pub fn failure_records(&self) -> Vec<CallFailure> {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut failures = Vec::new();
        for record in &state.records {
            if let Recorded::Failure(failure) = record {
                failures.push(failure.clone());
            }
        }
        failures
    }

    pub fn record_count(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .records
            .len()
    }

    pub fn suppresses(&self) -> usize {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .suppresses
    }

    pub fn post_failures(&self) -> Vec<PostFailure> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .post_failures
            .clone()
    }

    fn take_rewrite(&self) -> Option<Result<CallToolResult, LogError>> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .rewrite
            .take()
    }
}

#[async_trait]
impl ToolCallLog for FakeLog {
    fn suppress_completed_success(&self) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .suppresses += 1_usize;
    }

    fn set_tool_metadata(&self, metadata: &StandardLoggingMcpToolCall, model: &str) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .metadata
            .push((metadata.clone(), model.to_owned()));
    }

    fn call_details(&self) -> Option<&RequestData> {
        self.details.as_ref()
    }

    async fn post_mcp_tool_call_hook(
        &self,
        result: CallToolResult,
        _start_time: chrono::DateTime<chrono::FixedOffset>,
        _end_time: chrono::DateTime<chrono::FixedOffset>,
    ) -> Result<CallToolResult, LogError> {
        match self.take_rewrite() {
            Some(reply) => reply,
            None => Ok(result),
        }
    }

    async fn record(
        &self,
        record: CallRecord<'_>,
        _start_time: chrono::DateTime<chrono::FixedOffset>,
        _end_time: chrono::DateTime<chrono::FixedOffset>,
    ) -> Result<(), LogError> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        match record {
            CallRecord::Success(result) => state.records.push(Recorded::Success(result.clone())),
            CallRecord::Failure(failure) => {
                state.records.push(Recorded::Failure(failure.clone()));
            }
        }
        match state.record_failure.clone() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn post_call_failure(
        &self,
        failure: &CallFailure,
        request_data: &RequestData,
        _auth: &UserAPIKeyAuth,
        route: &str,
    ) -> Result<(), LogError> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .post_failures
            .push(PostFailure {
                error_type: failure.error_type.clone(),
                route: route.to_owned(),
                request_data: request_data.clone(),
            });
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct FakeWarmUp {
    pub state: Arc<Mutex<Vec<(String, String)>>>,
    pub events: Events,
}

#[async_trait]
impl ToolWarmUp for FakeWarmUp {
    async fn list_before_call(
        &self,
        server: &MCPServer,
        tool_name: &str,
        _allowed: &[MCPServer],
        _headers: &HeaderInput<'_>,
    ) {
        self.events.push("warm_up");
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((server.fields.name.clone(), tool_name.to_owned()));
    }
}

#[derive(Clone, Default)]
pub struct FakeStore {
    pub credential: Option<SecretString>,
}

impl CredentialRead for FakeStore {
    async fn credential(
        &self,
        _user: &str,
        _server: &str,
    ) -> Result<Option<SecretString>, CredentialError> {
        Ok(self.credential.clone())
    }
}

pub struct FakeAccess;

#[async_trait]
impl KeyTeamToolAccess for FakeAccess {
    type Error = io::Error;

    async fn is_tool_allowed_for_server(
        &self,
        _tool_name: &str,
        _server_id: &str,
        _auth: &UserAPIKeyAuth,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

#[derive(Default)]
pub struct FakeHooks {
    pub modified: Option<ToolArguments>,
    pub failure: Option<ProxyHookError>,
    pub events: Events,
}

#[async_trait]
impl McpGuardrailHooks for FakeHooks {
    fn auth_guardrails(&self) -> AuthGuardrailsInputs {
        AuthGuardrailsInputs {
            policies: PolicyRegistry::default(),
            settings: GuardrailPolicySettings {
                premium_user: false,
                limits: ApiLimits::default(),
            },
        }
    }

    async fn pre_call(
        &self,
        _key: Option<&UserAPIKeyAuth>,
        data: &mut betterlite_openai::openai_base_config::Object,
    ) -> Result<(), ProxyHookError> {
        self.events.push("hook");
        if let Some(arguments) = &self.modified {
            data.insert(
                "modified_arguments".to_owned(),
                serde_json::to_value(arguments).expect("the modified arguments serialize"),
            );
        }
        if let Some(failure) = &self.failure {
            return Err(failure.clone());
        }
        Ok(())
    }

    async fn during_call(
        &self,
        _key: Option<&UserAPIKeyAuth>,
        _data: &mut betterlite_openai::openai_base_config::Object,
    ) -> Result<(), ProxyHookError> {
        Ok(())
    }
}

pub struct Harness {
    pub routing: FakeRouting,
    pub managed: FakeManaged,
    pub local: FakeLocal,
    pub post: FakePost,
    pub log: FakeLog,
    pub warm: FakeWarmUp,
    pub store: Option<FakeStore>,
    pub byok_cache: ByokCredentialCache,
    pub hooks: FakeHooks,
    pub access: FakeAccess,
    pub events: Events,
    pub with_hooks: bool,
}

impl Harness {
    pub fn new(servers: Vec<MCPServer>) -> Self {
        let events = Events::default();
        Self {
            routing: FakeRouting {
                servers,
                policy: PrefixPolicy::default(),
                exposes: true,
            },
            managed: FakeManaged {
                state: Arc::new(Mutex::new(ManagedState::default())),
                events: events.clone(),
            },
            local: FakeLocal {
                state: Arc::new(Mutex::new(LocalState::default())),
                events: events.clone(),
            },
            post: FakePost {
                state: Arc::new(Mutex::new(PostState::default())),
                events: events.clone(),
            },
            log: FakeLog::default(),
            warm: FakeWarmUp {
                state: Arc::new(Mutex::new(Vec::new())),
                events: events.clone(),
            },
            store: None,
            byok_cache: ByokCredentialCache {
                max_size: BYOK_CREDENTIAL_CACHE_MAX_SIZE,
                ttl: Duration::from_secs(BYOK_CREDENTIAL_CACHE_TTL_SECS),
                clock: Box::new(SystemClock),
                entries: Mutex::new(HashMap::new()),
            },
            hooks: FakeHooks {
                modified: None,
                failure: None,
                events: events.clone(),
            },
            access: FakeAccess,
            events,
            with_hooks: false,
        }
    }

    pub fn operations(&self) -> TestOperations<'_> {
        let hooks: Option<&dyn McpGuardrailHooks> = self.with_hooks.then_some(&self.hooks);
        Operations {
            routing: self.routing.clone(),
            managed: self.managed.clone(),
            local: self.local.clone(),
            post: self.post.clone(),
            log: self.log.clone(),
            warm_up: self.warm.clone(),
            byok: ByokChecks {
                database: self.store.as_ref(),
                cache: &self.byok_cache,
                proxy_base_url: "https://proxy.test",
                root_path: "/",
            },
            access: &self.access,
            hooks,
            request_logger: None,
            header_context: &HEADER_CONTEXT,
        }
    }
}

pub struct VirtualRecord {
    pub kind: &'static str,
    pub name: String,
    pub query: String,
    pub top_k: i64,
    pub has_logging: bool,
}

#[derive(Clone, Default)]
pub struct FakeVirtualTools {
    pub calls: Arc<Mutex<Vec<VirtualRecord>>>,
    pub reply: Arc<Mutex<VirtualReply>>,
}

#[derive(Default)]
pub struct VirtualReply {
    pub proxy: Option<Result<CallToolResult, SearchHandlerError>>,
    pub result: Option<CallToolResult>,
}

impl FakeVirtualTools {
    fn record(&self, record: VirtualRecord) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record);
    }

    fn done(&self, fallback: &str) -> Result<CallToolResult, SearchHandlerError> {
        let mut reply = self.reply.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(reply
            .result
            .take()
            .unwrap_or_else(|| plain_result(fallback)))
    }

    fn search_record(&self, kind: &'static str, query: &str, top_k: i64) {
        self.record(VirtualRecord {
            kind,
            name: String::new(),
            query: query.to_owned(),
            top_k,
            has_logging: false,
        });
    }

    fn call_record(&self, kind: &'static str, name: &str, has_logging: bool) {
        self.record(VirtualRecord {
            kind,
            name: name.to_owned(),
            query: String::new(),
            top_k: 0_i64,
            has_logging,
        });
    }

    async fn search(
        &self,
        kind: &'static str,
        query: &str,
        top_k: i64,
        fallback: &str,
    ) -> Result<CallToolResult, SearchHandlerError> {
        self.search_record(kind, query, top_k);
        self.done(fallback)
    }

    fn proxy_reply(&self) -> Result<CallToolResult, SearchHandlerError> {
        let taken = self
            .reply
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .proxy
            .take();
        taken.unwrap_or_else(|| Ok(plain_result("proxied")))
    }
}

#[async_trait]
impl VirtualTools for FakeVirtualTools {
    async fn proxy(
        &self,
        request: VirtualProxyCall<'_>,
    ) -> Result<CallToolResult, SearchHandlerError> {
        self.call_record("proxy", request.name, request.logging.is_some());
        self.proxy_reply()
    }

    async fn tool_search(
        &self,
        request: McpToolSearchRequest<'_>,
    ) -> Result<CallToolResult, SearchHandlerError> {
        self.search("tool_search", request.query, request.top_k, "searched")
            .await
    }

    async fn agent_search(
        &self,
        request: AgentSearchRequest<'_>,
    ) -> Result<CallToolResult, SearchHandlerError> {
        self.search("agent_search", request.query, request.top_k, "agents")
            .await
    }

    async fn skill_search(
        &self,
        request: SkillSearchRequest<'_>,
    ) -> Result<CallToolResult, SearchHandlerError> {
        self.search("skill_search", request.query, request.top_k, "skills")
            .await
    }

    async fn tool_call(
        &self,
        request: VirtualToolCall<'_>,
    ) -> Result<CallToolResult, SearchHandlerError> {
        self.call_record("tool_call", request.tool_name, request.logging.is_some());
        self.done("called")
    }
}

#[derive(Clone, Default)]
pub struct FakeVirtualLogging {
    pub log: FakeLog,
    pub names: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl VirtualLogging for FakeVirtualLogging {
    type Error = io::Error;

    async fn build(
        &self,
        request: VirtualLoggingRequest<'_>,
    ) -> Result<Box<dyn ToolCallLog>, io::Error> {
        self.names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.name.to_owned());
        Ok(Box::new(self.log.clone()))
    }
}

pub fn virtual_call<'call>(
    name: &'call str,
    arguments: Option<&'call ToolArguments>,
    auth: Option<&'call UserAPIKeyAuth>,
    proxy_mode: bool,
) -> VirtualCall<'call> {
    VirtualCall {
        name,
        arguments,
        auth,
        raw_headers: &EMPTY_RAW,
        client_ip: None,
        mcp_proxy_mode: proxy_mode,
        start_time: Utc::now().fixed_offset(),
    }
}
