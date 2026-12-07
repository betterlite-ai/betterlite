use std::collections::BTreeMap;
use std::future::Future;
use std::future::ready;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::Request;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::mcp_user_credentials::types::OAuthCredentialPayload;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_mcp::auth::object_permission_hydration::record::McpAuth;
use betterlite_mcp::client::tools::result::{
    CallToolResult, ContentBlock, InputRequiredResult, TextContent, ToolCallResult,
};
use betterlite_mcp::client_auth_headers::lookup::ServerAuthHeaders;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::request_headers::raw_headers::RawHeaders;
use betterlite_mcp::rest_access::acting::{ActingPorts, ToolsetRef};
use betterlite_mcp::rest_access::allowed::AccessContexts;
use betterlite_mcp::rest_access::error::{RestAccessError, RestDetail};
use betterlite_mcp::rest_access::user_tokens::UserTokenReads;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::wire_compat::errors::UpstreamAuthError;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::RwLock;

use crate::api::mcp_rest_tools::reply::ToolListReply;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::mcp::hook_payloads::{GuardrailContext, ToolArguments};
use crate::mcp::ops_execution::logging::{CallRecord, LogError, LogWindow, ToolCallLog};
use crate::mcp::ops_execution::types::RequestData;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput};

use super::super::ToolCallState;
use super::super::failure::ToolCallFailure;
use super::super::flow::CallToolRequest;
use super::super::ports::{
    CallLog, ExecuteToolCall, ToolCallLogs, ToolCallMetadata, ToolCallPorts, VirtualSearchCall,
    VirtualToolCallRequest,
};

pub(crate) const ALPHA: &str = r#"{"server_id":"s1","name":"alpha","alias":"al","server_name":"alpha","transport":"http","mcp_info":{"server_name":"alpha"}}"#;
pub(crate) const BETA: &str =
    r#"{"server_id":"s2","name":"beta","server_name":"beta","transport":"http"}"#;
pub(crate) const RESTRICTED: &str = r#"{"server_id":"s3","name":"gamma","server_name":"gamma","transport":"http","available_on_public_internet":false}"#;
pub(crate) const OAUTH_V1: &str = r#"{"server_id":"s4","name":"delta","server_name":"delta","transport":"http","auth_type":"oauth2","is_byok":true}"#;
pub(crate) const PASSTHROUGH: &str = r#"{"server_id":"s5","name":"epsilon","server_name":"epsilon","transport":"http","auth_type":"true_passthrough"}"#;

pub(crate) fn server(source: &str) -> MCPServer {
    serde_json::from_str(source).expect("server record")
}

pub(crate) fn text_result(text: &str) -> CallToolResult {
    CallToolResult {
        content: vec![ContentBlock::Text(TextContent {
            text: text.to_owned(),
            extra: IndexMap::new(),
        })],
        is_error: false,
        structured_content: None,
        meta: None,
    }
}

pub(crate) fn error_result(text: &str) -> CallToolResult {
    let mut result = text_result(text);
    result.is_error = true;
    result
}

pub(crate) fn input_required() -> InputRequiredResult {
    InputRequiredResult {
        input_requests: None,
        request_state: Some("state-1".to_owned()),
        result_type: "input_required".to_owned(),
        meta: None,
    }
}

#[derive(Clone)]
pub(crate) enum ToolReply {
    Complete(CallToolResult),
    InputRequired(InputRequiredResult),
    Fail(ToolCallFailure),
}

impl Default for ToolReply {
    fn default() -> Self {
        Self::Complete(text_result("ok"))
    }
}

#[derive(Clone)]
pub(crate) enum ResultReply {
    Complete(CallToolResult),
    Fail(ToolCallFailure),
}

impl Default for ResultReply {
    fn default() -> Self {
        Self::Complete(text_result("ok"))
    }
}

fn result_reply(reply: &ResultReply) -> Result<CallToolResult, ToolCallFailure> {
    match reply {
        ResultReply::Complete(result) => Ok(result.clone()),
        ResultReply::Fail(failure) => Err(failure.clone()),
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum HookReply {
    #[default]
    Pass,
    Rewrite,
    Guardrail,
    Cancelled,
    Failed,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum RecordReply {
    #[default]
    Ok,
    Failed,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum FailureHookReply {
    #[default]
    Ok,
    Failed,
}

pub(crate) struct RecordedHeaders {
    pub(crate) mcp_auth_header: Option<String>,
    pub(crate) oauth2_headers: Option<BTreeMap<String, String>>,
    pub(crate) raw_headers: BTreeMap<String, String>,
}

impl RecordedHeaders {
    fn read<'pair, I>(
        mcp_auth_header: Option<&SecretString>,
        oauth2_headers: Option<&BTreeMap<String, SecretString>>,
        raw_headers: I,
    ) -> Self
    where
        I: Iterator<Item = (&'pair String, &'pair SecretString)>,
    {
        let header = mcp_auth_header.map(|value| value.expose_secret().to_owned());
        let oauth2 = oauth2_headers.map(|headers| secret_map(headers.iter()));
        Self {
            mcp_auth_header: header,
            oauth2_headers: oauth2,
            raw_headers: secret_map(raw_headers),
        }
    }
}

pub(crate) fn assert_caller_headers(headers: &RecordedHeaders) {
    assert_eq!(headers.mcp_auth_header.as_deref(), Some("token"));
    assert_eq!(
        headers.oauth2_headers,
        Some(BTreeMap::from([(
            "Authorization".to_owned(),
            "Bearer caller".to_owned()
        )]))
    );
    assert_eq!(
        headers.raw_headers.get("authorization").map(String::as_str),
        Some("Bearer caller")
    );
}

fn secret_map<'pair, I>(pairs: I) -> BTreeMap<String, String>
where
    I: Iterator<Item = (&'pair String, &'pair SecretString)>,
{
    pairs
        .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
        .collect()
}

pub(crate) struct RecordedExecute {
    pub(crate) name: String,
    pub(crate) arguments: ToolArguments,
    pub(crate) allowed_ids: Vec<String>,
    pub(crate) requested_server_id: String,
    pub(crate) auth_user: Option<String>,
    pub(crate) server_auth_headers: ServerAuthHeaders,
    pub(crate) headers: RecordedHeaders,
    pub(crate) client_ip: Option<String>,
    pub(crate) guardrail_context: GuardrailContext,
    pub(crate) request_data: RequestData,
    pub(crate) start_time: DateTime<FixedOffset>,
}

pub(crate) struct RecordedSearch {
    pub(crate) tool_name: String,
    pub(crate) query: String,
    pub(crate) top_k: Option<Json>,
    pub(crate) client_ip: Option<String>,
    pub(crate) headers: RecordedHeaders,
}

pub(crate) struct RecordedVirtualCall {
    pub(crate) tool_name: String,
    pub(crate) arguments: ToolArguments,
    pub(crate) client_ip: Option<String>,
    pub(crate) headers: RecordedHeaders,
    pub(crate) guardrail_context: GuardrailContext,
    pub(crate) request_data: RequestData,
    pub(crate) logging: bool,
}

#[derive(Default)]
pub(crate) struct FakeDeps {
    pub(crate) reject: Option<RestAccessError>,
    pub(crate) reject_headers: Mutex<Vec<(String, String)>>,
    pub(crate) acting_error: Option<RestAccessError>,
    pub(crate) acting_calls: AtomicUsize,
    pub(crate) contexts_error: Option<RestAccessError>,
    pub(crate) allowed_error: Option<RestAccessError>,
    pub(crate) allowed: Vec<String>,
    pub(crate) credential: Option<OAuthCredentialPayload>,
    pub(crate) credential_error: Option<RestAccessError>,
    pub(crate) guardrail_context: GuardrailContext,
    pub(crate) execute: ToolReply,
    pub(crate) search: ResultReply,
    pub(crate) virtual_call: ResultReply,
    pub(crate) executed: Mutex<Vec<RecordedExecute>>,
    pub(crate) searched: Mutex<Vec<RecordedSearch>>,
    pub(crate) virtual_calls: Mutex<Vec<RecordedVirtualCall>>,
    pub(crate) context_calls: AtomicUsize,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn access_or<T>(error: &Option<RestAccessError>, value: T) -> Result<T, RestAccessError> {
    match error {
        Some(failure) => Err(failure.clone()),
        None => Ok(value),
    }
}

#[async_trait]
impl ToolCallPorts for FakeDeps {
    fn reject_client(
        &self,
        headers: &RawHeaders,
        _auth: &UserAPIKeyAuth,
    ) -> Result<(), RestAccessError> {
        lock(&self.reject_headers).extend(
            headers
                .items()
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value.to_owned())),
        );
        match &self.reject {
            Some(error) => Err(error.clone()),
            None => Ok(()),
        }
    }

    fn resolve_guardrail_context(&self, _data: &JsonMap) -> GuardrailContext {
        self.context_calls.fetch_add(1, Ordering::SeqCst);
        self.guardrail_context.clone()
    }

    async fn execute_mcp_tool(
        &self,
        call: ExecuteToolCall<'_>,
    ) -> Result<ToolCallResult, ToolCallFailure> {
        lock(&self.executed).push(record_execute(call));
        match &self.execute {
            ToolReply::Complete(result) => Ok(ToolCallResult::Complete(result.clone())),
            ToolReply::InputRequired(result) => Ok(ToolCallResult::InputRequired(result.clone())),
            ToolReply::Fail(failure) => Err(failure.clone()),
        }
    }

    async fn virtual_search(
        &self,
        call: VirtualSearchCall<'_>,
    ) -> Result<CallToolResult, ToolCallFailure> {
        lock(&self.searched).push(record_search(call));
        result_reply(&self.search)
    }

    async fn virtual_tool_call(
        &self,
        call: VirtualToolCallRequest<'_>,
    ) -> Result<CallToolResult, ToolCallFailure> {
        lock(&self.virtual_calls).push(record_virtual_call(call));
        result_reply(&self.virtual_call)
    }
}

fn record_virtual_call(call: VirtualToolCallRequest<'_>) -> RecordedVirtualCall {
    RecordedVirtualCall {
        tool_name: call.tool_name.to_owned(),
        arguments: call.arguments.clone(),
        client_ip: call.client_ip.map(str::to_owned),
        headers: RecordedHeaders::read(
            call.mcp.mcp_auth_header.as_ref(),
            Some(call.oauth2_headers),
            call.mcp.raw_headers.iter(),
        ),
        guardrail_context: call.guardrail_context.clone(),
        request_data: call.request_data.clone(),
        logging: true,
    }
}

fn record_execute(call: ExecuteToolCall<'_>) -> RecordedExecute {
    RecordedExecute {
        name: call.name.to_owned(),
        arguments: call.arguments.clone(),
        allowed_ids: call
            .allowed_servers
            .iter()
            .map(|server| server.fields.server_id.clone())
            .collect(),
        requested_server_id: call.requested_server_id.to_owned(),
        auth_user: call
            .auth
            .and_then(|auth| McpAuth::from_auth(auth).ok())
            .and_then(|record| record.user_id),
        server_auth_headers: call.server_auth_headers.clone(),
        headers: RecordedHeaders::read(
            call.mcp_auth_header,
            call.oauth2_headers,
            call.raw_headers.iter().map(|pair| (&pair.0, &pair.1)),
        ),
        client_ip: call.client_ip.map(str::to_owned),
        guardrail_context: call.guardrail_context.clone(),
        request_data: call.request_data.clone(),
        start_time: call.start_time,
    }
}

fn record_search(call: VirtualSearchCall<'_>) -> RecordedSearch {
    let headers = RecordedHeaders::read(
        call.mcp.mcp_auth_header.as_ref(),
        Some(call.oauth2_headers),
        call.mcp.raw_headers.iter(),
    );
    RecordedSearch {
        tool_name: call.tool_name.to_owned(),
        query: call.query.to_owned(),
        top_k: call.top_k.cloned(),
        client_ip: call.client_ip.map(str::to_owned),
        headers,
    }
}

impl ActingPorts for FakeDeps {
    fn acting_user_auth(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, RestAccessError>> + Send {
        self.acting_calls.fetch_add(1, Ordering::SeqCst);
        ready(access_or(&self.acting_error, auth.clone()))
    }

    fn toolset_by_name(
        &self,
        _name: &str,
    ) -> impl Future<Output = Result<Option<ToolsetRef>, RestAccessError>> + Send {
        ready(Ok(None))
    }

    fn apply_toolset_scope(
        &self,
        auth: &UserAPIKeyAuth,
        _toolset_id: &str,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, RestAccessError>> + Send {
        ready(Ok(auth.clone()))
    }
}

impl AccessContexts for FakeDeps {
    fn contexts(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, RestAccessError>> + Send {
        ready(access_or(&self.contexts_error, vec![auth.clone()]))
    }

    fn allowed_servers(
        &self,
        _context: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<String>, RestAccessError>> + Send {
        ready(access_or(&self.allowed_error, self.allowed.clone()))
    }
}

impl UserTokenReads for FakeDeps {
    fn stored_credential(
        &self,
        _user_id: &str,
        _server_id: &str,
    ) -> impl Future<Output = Result<Option<OAuthCredentialPayload>, RestAccessError>> + Send {
        ready(access_or(&self.credential_error, self.credential.clone()))
    }

    fn user_credentials(
        &self,
        _user_id: &str,
    ) -> impl Future<Output = Result<Vec<(String, OAuthCredentialPayload)>, RestAccessError>> + Send
    {
        ready(Ok(Vec::new()))
    }

    fn valid_token(
        &self,
        _user_id: &str,
        _server: &MCPServer,
        credential: Option<OAuthCredentialPayload>,
    ) -> impl Future<Output = Result<Option<OAuthCredentialPayload>, RestAccessError>> + Send {
        ready(Ok(credential))
    }
}

pub(crate) struct FakeLog {
    origin: &'static str,
    hook: HookReply,
    record: RecordReply,
    failure_hook: FailureHookReply,
    events: Arc<Mutex<Vec<String>>>,
    stamps: Arc<Mutex<Vec<ToolCallMetadata>>>,
    windows: Arc<Mutex<Vec<(String, LogWindow)>>>,
    failure_auth: Arc<Mutex<Vec<Option<String>>>>,
    failure_data: Arc<Mutex<Vec<RequestData>>>,
}

impl CallLog for FakeLog {
    fn logging(&self) -> &dyn ToolCallLog {
        self
    }

    fn stamp_tool_metadata(&self, metadata: &ToolCallMetadata) {
        lock(&self.stamps).push(metadata.clone());
    }
}

#[async_trait]
impl ToolCallLog for FakeLog {
    fn suppress_completed_success(&self) {
        lock(&self.events).push(format!("{}:suppress", self.origin));
    }

    async fn post_mcp_tool_call_hook(
        &self,
        result: CallToolResult,
        start_time: DateTime<FixedOffset>,
        end_time: DateTime<FixedOffset>,
    ) -> Result<CallToolResult, LogError> {
        lock(&self.events).push(format!("{}:hook", self.origin));
        lock(&self.windows).push((
            self.origin.to_owned(),
            LogWindow {
                start: start_time,
                end: end_time,
            },
        ));
        match self.hook {
            HookReply::Pass => Ok(result),
            HookReply::Rewrite => Ok(text_result("rewritten")),
            HookReply::Guardrail => Err(LogError::Guardrail(ProxyHookError::GuardrailRaised {
                message: "blocked by hook".to_owned(),
                guardrail_name: Some("hook-guard".to_owned()),
                status: 400,
                blocked_content: true,
            })),
            HookReply::Cancelled => Err(LogError::Cancelled),
            HookReply::Failed => Err(LogError::Failed("hook down".to_owned())),
        }
    }

    async fn record(
        &self,
        record: CallRecord<'_>,
        start_time: DateTime<FixedOffset>,
        end_time: DateTime<FixedOffset>,
    ) -> Result<(), LogError> {
        let label = match record {
            CallRecord::Success(_result) => "success".to_owned(),
            CallRecord::Failure(failure) => format!("failure:{}", failure.error_type),
        };
        lock(&self.events).push(format!("{}:{label}", self.origin));
        lock(&self.windows).push((
            self.origin.to_owned(),
            LogWindow {
                start: start_time,
                end: end_time,
            },
        ));
        match self.record {
            RecordReply::Ok => Ok(()),
            RecordReply::Failed => Err(LogError::Failed("record down".to_owned())),
        }
    }

    async fn post_call_failure(
        &self,
        _failure: &crate::mcp::ops_execution::types::CallFailure,
        request_data: &RequestData,
        auth: &UserAPIKeyAuth,
        route: &str,
    ) -> Result<(), LogError> {
        lock(&self.events).push(format!("{}:post_call_failure:{route}", self.origin));
        let user_id = McpAuth::from_auth(auth)
            .ok()
            .and_then(|record| record.user_id);
        lock(&self.failure_auth).push(user_id);
        lock(&self.failure_data).push(request_data.clone());
        match self.failure_hook {
            FailureHookReply::Ok => Ok(()),
            FailureHookReply::Failed => Err(LogError::Failed("failure hook down".to_owned())),
        }
    }
}

#[derive(Default)]
pub(crate) struct FakeLogs {
    pub(crate) hook: HookReply,
    pub(crate) record: RecordReply,
    pub(crate) failure_hook: FailureHookReply,
    pub(crate) events: Arc<Mutex<Vec<String>>>,
    pub(crate) stamps: Arc<Mutex<Vec<ToolCallMetadata>>>,
    pub(crate) windows: Arc<Mutex<Vec<(String, LogWindow)>>>,
    pub(crate) call_data: Arc<Mutex<Vec<RequestData>>>,
    pub(crate) failure_log_data: Arc<Mutex<Vec<RequestData>>>,
    pub(crate) failure_auth: Arc<Mutex<Vec<Option<String>>>>,
    pub(crate) failure_hook_data: Arc<Mutex<Vec<RequestData>>>,
}

impl FakeLogs {
    pub(crate) fn with_hook(hook: HookReply) -> Self {
        let mut logs = Self::default();
        logs.hook = hook;
        logs
    }

    pub(crate) fn events(&self) -> Vec<String> {
        lock(&self.events).clone()
    }

    pub(crate) fn stamps(&self) -> Vec<ToolCallMetadata> {
        lock(&self.stamps).clone()
    }

    fn make(&self, origin: &'static str) -> Box<dyn CallLog> {
        Box::new(FakeLog {
            origin,
            hook: self.hook,
            record: self.record,
            failure_hook: self.failure_hook,
            events: Arc::clone(&self.events),
            stamps: Arc::clone(&self.stamps),
            windows: Arc::clone(&self.windows),
            failure_auth: Arc::clone(&self.failure_auth),
            failure_data: Arc::clone(&self.failure_hook_data),
        })
    }
}

impl ToolCallLogs for FakeLogs {
    fn call_log(&self, _logging: LoggingState, data: &RequestData) -> Box<dyn CallLog> {
        lock(&self.call_data).push(data.clone());
        self.make("call")
    }

    fn failure_log(&self, data: &RequestData) -> Box<dyn CallLog> {
        lock(&self.failure_log_data).push(data.clone());
        self.make("failure")
    }
}

pub(crate) fn call_log(logs: &FakeLogs) -> Box<dyn CallLog> {
    logs.make("call")
}

#[derive(Clone)]
enum PreCallReply {
    PassThrough,
    Replace(JsonMap),
    Fail(PreCallFailure),
}

#[derive(Clone)]
pub(crate) struct RecordedPreCall {
    pub(crate) data: JsonMap,
    pub(crate) route_type: RouteType,
    pub(crate) version: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) skip_guardrails: bool,
}

pub(crate) struct FakePreCall {
    reply: PreCallReply,
    calls: Mutex<Vec<RecordedPreCall>>,
}

impl FakePreCall {
    pub(crate) fn passing() -> Arc<Self> {
        Arc::new(Self {
            reply: PreCallReply::PassThrough,
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn replacing(data: JsonMap) -> Arc<Self> {
        Arc::new(Self {
            reply: PreCallReply::Replace(data),
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn failing(failure: PreCallFailure) -> Arc<Self> {
        Arc::new(Self {
            reply: PreCallReply::Fail(failure),
            calls: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn calls(&self) -> Vec<RecordedPreCall> {
        lock(&self.calls).clone()
    }
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for FakePreCall {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        lock(&self.calls).push(RecordedPreCall {
            data: input.data.clone(),
            route_type: input.route_type,
            version: input.version.map(str::to_owned),
            model: input.model.map(str::to_owned),
            skip_guardrails: input.skip_guardrails,
        });
        match &self.reply {
            PreCallReply::PassThrough => Ok(PreCallOutput {
                data: input.data,
                logging: logging_state(),
            }),
            PreCallReply::Replace(replacement) => Ok(PreCallOutput {
                data: replacement.clone(),
                logging: logging_state(),
            }),
            PreCallReply::Fail(failure) => Err(PreCallError {
                failure: failure.clone(),
                data: input.data,
            }),
        }
    }
}

fn logging_init() -> LoggingInit {
    LoggingInit {
        model: "fixture-model".to_owned(),
        call_type: "call_mcp_tool".to_owned(),
        start_time: start_time(),
        litellm_call_id: "call-1".to_owned(),
        function_id: "function-1".to_owned(),
        messages: None,
        stream: Some(false),
        litellm_trace_id: Some("trace-1".to_owned()),
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    }
}

pub(crate) fn start_time() -> DateTime<FixedOffset> {
    DateTime::parse_from_rfc3339("2024-01-01T00:00:00+00:00").expect("a valid timestamp")
}

pub(crate) fn logging_state() -> LoggingState {
    let redactor = Redactor::new(16).expect("a valid redactor");
    let mut correlation = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut correlation,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        logging_init(),
        setup,
        &redactor,
        || "generated-trace".to_owned(),
        || Duration::ZERO,
    )
    .expect("a valid logging state")
}

pub(crate) fn state(
    ports: FakeDeps,
    logs: FakeLogs,
    servers: Vec<MCPServer>,
) -> ToolCallState<FakeDeps, FakeLogs> {
    state_with(ports, logs, servers, FakePreCall::passing())
}

pub(crate) fn state_with(
    ports: FakeDeps,
    logs: FakeLogs,
    servers: Vec<MCPServer>,
    pre_call: Arc<FakePreCall>,
) -> ToolCallState<FakeDeps, FakeLogs> {
    let pre_call_step: Arc<dyn PreCall<UserAPIKeyAuth>> = pre_call;
    ToolCallState {
        ports: Arc::new(ports),
        logs: Arc::new(logs),
        pre_call: pre_call_step,
        registry: Arc::new(RwLock::new(ServerRegistry::new(
            RegistrySettings {
                public_mcp_servers: Vec::new(),
                public_hub_strict: false,
                internal_ip_ranges: None,
            },
            servers,
            Vec::new(),
        ))),
        network: TrustedNetworkSettings::default(),
    }
}

pub(crate) fn auth(source: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(source).expect("auth fields");
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("auth record")
}

pub(crate) fn user_auth() -> UserAPIKeyAuth {
    auth(r#"{"user_id":"u1"}"#)
}

pub(crate) fn search_auth() -> UserAPIKeyAuth {
    auth(
        r#"{"user_id":"u2","object_permission":{"object_permission_id":"p1","mcp_servers":["s1"],"mcp_tool_search_enabled":true}}"#,
    )
}

pub(crate) fn plain_search_auth() -> UserAPIKeyAuth {
    auth(
        r#"{"user_id":"u3","object_permission":{"object_permission_id":"p2","mcp_servers":["s1"]}}"#,
    )
}

pub(crate) fn credential(token: &str) -> OAuthCredentialPayload {
    let mut credential = OAuthCredentialPayload::default();
    credential.access_token = Some(SecretString::from(token.to_owned()));
    credential
}

pub(crate) fn proxy_exception(message: &str, error_type: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: error_type.to_owned(),
        param: None,
        code: ExceptionCode::Absent,
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

#[derive(Default)]
pub(crate) struct CallSpec {
    pub(crate) body: Vec<u8>,
    pub(crate) headers: Vec<(Vec<u8>, Vec<u8>)>,
    pub(crate) peer: Option<String>,
    pub(crate) base_url: Option<String>,
    pub(crate) original_path: Option<String>,
}

impl CallSpec {
    pub(crate) fn json(text: &str) -> Self {
        let mut spec = Self::default();
        spec.body = text.as_bytes().to_vec();
        spec
    }

    pub(crate) fn header(mut self, name: &str, value: &str) -> Self {
        self.headers
            .push((name.as_bytes().to_vec(), value.as_bytes().to_vec()));
        self
    }

    pub(crate) fn peer(mut self, peer: &str) -> Self {
        self.peer = Some(peer.to_owned());
        self
    }

    pub(crate) fn base_url(mut self, base_url: &str) -> Self {
        self.base_url = Some(base_url.to_owned());
        self
    }

    pub(crate) fn original_path(mut self, path: &str) -> Self {
        self.original_path = Some(path.to_owned());
        self
    }
}

pub(crate) async fn respond(
    state: &ToolCallState<FakeDeps, FakeLogs>,
    auth: &UserAPIKeyAuth,
    spec: CallSpec,
) -> ToolListReply {
    let pairs: Vec<(&[u8], &[u8])> = spec
        .headers
        .iter()
        .map(|(name, value)| (name.as_slice(), value.as_slice()))
        .collect();
    let request = Request::builder()
        .uri("/mcp-rest/tools/call")
        .body(())
        .expect("request");
    let (parts, ()) = request.into_parts();
    let call = CallToolRequest {
        body: &spec.body,
        header_pairs: &pairs,
        parts: &parts,
        peer: spec.peer.as_deref(),
        base_url: spec.base_url.as_deref(),
        request_path: "/mcp-rest/tools/call",
        original_path: spec.original_path.as_deref(),
    };
    Box::pin(super::super::flow::call_tool_rest_api(state, auth, call)).await
}

pub(crate) fn decode<T>(reply: &ToolListReply) -> T
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_str(&reply.body).expect("response body")
}

pub(crate) fn detail_value(
    reply: &ToolListReply,
) -> betterlite_config::sections::settings::JsonValue {
    #[derive(serde::Deserialize)]
    struct Detail {
        detail: betterlite_config::sections::settings::JsonValue,
    }
    decode::<Detail>(reply).detail
}

pub(crate) fn text_of<'value>(
    value: &'value betterlite_config::sections::settings::JsonValue,
    field: &str,
) -> &'value str {
    value
        .get(field)
        .and_then(betterlite_config::sections::settings::JsonValue::as_str)
        .expect("a text field")
}

pub(crate) fn detail_text(reply: &ToolListReply) -> String {
    #[derive(serde::Deserialize)]
    struct TextDetail {
        detail: String,
    }
    decode::<TextDetail>(reply).detail
}

pub(crate) fn upstream_auth_error(
    status_code: u16,
    challenge: Option<&str>,
    name: &str,
) -> UpstreamAuthError {
    UpstreamAuthError {
        status_code,
        www_authenticate: challenge.map(str::to_owned),
        server_name: name.to_owned(),
    }
}

pub(crate) fn rest_error(status: u16, error: &str, message: &str) -> RestAccessError {
    RestAccessError::Http {
        status,
        detail: RestDetail::ErrorMessage {
            error: error.to_owned(),
            message: message.to_owned(),
        },
    }
}
