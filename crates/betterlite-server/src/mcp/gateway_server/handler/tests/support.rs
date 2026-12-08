use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::client::tools::result::ToolCallResult;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::wire_compat::capabilities::policy::GatewayVersionPolicy;
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_prompts::arguments::json::{Json, Object};
use futures_channel::mpsc;
use futures_util::SinkExt as _;
use futures_util::StreamExt as _;
use rmcp::model::{ClientJsonRpcMessage, ClientRequest, JsonRpcRequest, RequestId, ServerConfig};
use rmcp::service::{Peer, RequestContext, RunningService, TxJsonRpcMessage, serve_directly};
use rmcp::{RoleServer, ServerHandler};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::time::timeout;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::fmt;

use crate::mcp::auth_user::McpAuthFields;
use crate::mcp::gateway_server::init_options::InitOverrides;
use crate::mcp::gateway_server::{GatewayServer, OperationsPort};
use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_gateway::context::OperationContext;
use crate::mcp::ops_gateway::error::GatewayError;
use crate::mcp::ops_gateway::operation::{GatewayOperation, ProgressSink};
use crate::mcp::ops_gateway::results::GatewayResult;
use crate::mcp::session_auth::SessionAuth;

pub(super) const TEST_AUTH_KEY: &str = "test-user";
pub(super) const TEST_TOKEN: &str = "test-auth-token";
pub(super) const TEST_SERVER: &str = "test-server";
pub(super) const TEST_SERVER_SECRET: &str = "test-server-secret";
pub(super) const TEST_CLIENT_IP: &str = "203.0.113.9";
pub(super) const TEST_RAW_HEADER: &str = "test-raw-header";

const CHANNEL_CAPACITY: usize = 8;
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(5);
const TEST_AUTH: &str = r#"{"api_key":"sk-test-key","user_id":"test-user"}"#;
const DISCOVER_WIRE: &str = concat!(
    r#"{"supportedVersions":["2025-11-25","2025-06-18"],"#,
    r#""capabilities":{"tools":{"listChanged":false},"prompts":{"listChanged":false},"#,
    r#""resources":{"subscribe":false,"listChanged":false}},"instructions":"test instructions","#,
    r#""resultType":"complete","cacheScope":"private","ttlMs":0,"_meta":{"test-key":"test-value"}}"#
);
const LIST_TOOLS_WIRE: &str = concat!(
    r#"{"tools":[{"name":"test-tool","description":"test tool","#,
    r#""inputSchema":{"type":"object","properties":{}},"execution":{"taskSupport":"optional"},"#,
    r#""_meta":{"test-key":"test-tool-meta"}},{"name":"test-bare-tool"}],"#,
    r#""nextCursor":"test-cursor","_meta":{"test-key":"test-value"}}"#
);
const TOOL_CALL_WIRE: &str = r#"{"content":[{"type":"text","text":"test tool result"}],"isError":false,"_meta":{"test-key":"test-value"}}"#;
const INPUT_REQUIRED_WIRE: &str =
    r#"{"resultType":"input_required","requestState":"test-request-state"}"#;
const LIST_PROMPTS_WIRE: &str = concat!(
    r#"{"prompts":[{"name":"test-prompt","description":"test prompt"}],"#,
    r#""nextCursor":"test-cursor","_meta":{"test-key":"test-value"}}"#
);
const GET_PROMPT_WIRE: &str = concat!(
    r#"{"description":"test prompt description","#,
    r#""messages":[{"role":"user","content":{"type":"text","text":"test prompt message"}}]}"#
);
const LIST_RESOURCES_WIRE: &str = concat!(
    r#"{"resources":[{"uri":"test://resource","name":"test-resource","#,
    r#""description":"test resource","mimeType":"text/plain"}],"#,
    r#""nextCursor":"test-cursor","_meta":{"test-key":"test-value"}}"#
);
const LIST_TEMPLATES_WIRE: &str = concat!(
    r#"{"resourceTemplates":[{"uriTemplate":"test://resource/{id}","name":"test-template","#,
    r#""description":"test template"}],"nextCursor":"test-cursor","_meta":{"test-key":"test-value"}}"#
);
const READ_RESOURCE_WIRE: &str =
    r#"{"contents":[{"uri":"test://resource","text":"test resource text"}]}"#;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum OperationKind {
    Discover,
    Authorized,
    ListTools,
    CallTool,
    ListPrompts,
    GetPrompt,
    ListResources,
    ListResourceTemplates,
    ReadResource,
}

#[derive(Clone, Debug)]
pub(super) struct Record {
    pub(super) kind: OperationKind,
    pub(super) tool_name: Option<String>,
    pub(super) tool_arguments: Option<ToolArguments>,
    pub(super) prompt_name: Option<String>,
    pub(super) prompt_arguments: Option<BTreeMap<String, String>>,
    pub(super) resource_uri: Option<String>,
    pub(super) has_progress: bool,
    pub(super) proxy_mode: bool,
    pub(super) protocol_version: Option<String>,
    pub(super) wire_compat: WireCompat,
    pub(super) client_ip: Option<String>,
    pub(super) servers: Option<Vec<String>>,
    pub(super) auth_json: Option<String>,
    pub(super) auth_header: Option<String>,
    pub(super) server_header: Option<String>,
    pub(super) raw_header: Option<String>,
}

impl Record {
    pub(super) fn of(
        operation: &GatewayOperation,
        context: &OperationContext,
        has_progress: bool,
    ) -> Self {
        let mut record = Self {
            kind: OperationKind::Discover,
            tool_name: None,
            tool_arguments: None,
            prompt_name: None,
            prompt_arguments: None,
            resource_uri: None,
            has_progress,
            proxy_mode: context.mcp_proxy_mode,
            protocol_version: context.protocol_version.clone(),
            wire_compat: context.wire_compat,
            client_ip: context.client_ip.clone(),
            servers: context.mcp_servers.clone(),
            auth_json: context
                .user_api_key_auth
                .as_ref()
                .map(|auth| serde_json::to_string(auth).expect("the auth record serializes")),
            auth_header: exposed(context.mcp_auth_header.as_ref()),
            server_header: context
                .mcp_server_auth_headers
                .as_ref()
                .and_then(|servers| servers.get(TEST_SERVER))
                .and_then(|headers| headers.get("authorization"))
                .map(|value| value.expose_secret().to_owned()),
            raw_header: context
                .raw_headers
                .iter()
                .find(|(name, _value)| name == "x-test-header")
                .map(|(_name, value)| value.expose_secret().to_owned()),
        };
        record.apply(operation);
        record
    }

    fn apply(&mut self, operation: &GatewayOperation) {
        match operation {
            GatewayOperation::Discover => self.kind = OperationKind::Discover,
            GatewayOperation::Authorized(call) => {
                self.kind = OperationKind::Authorized;
                self.tool_name = Some(call.name.clone());
            }
            GatewayOperation::ListTools => self.kind = OperationKind::ListTools,
            GatewayOperation::CallTool(params) => {
                self.kind = OperationKind::CallTool;
                self.tool_name = Some(params.name.clone());
                self.tool_arguments = params.arguments.clone();
            }
            GatewayOperation::ListPrompts => self.kind = OperationKind::ListPrompts,
            GatewayOperation::GetPrompt(params) => {
                self.kind = OperationKind::GetPrompt;
                self.prompt_name = Some(params.name.clone());
                self.prompt_arguments = params.arguments.clone();
            }
            GatewayOperation::ListResources => self.kind = OperationKind::ListResources,
            GatewayOperation::ListResourceTemplates => {
                self.kind = OperationKind::ListResourceTemplates;
            }
            GatewayOperation::ReadResource(url) => {
                self.kind = OperationKind::ReadResource;
                self.resource_uri = Some(url.to_string());
            }
        }
    }
}

fn exposed(value: Option<&SecretString>) -> Option<String> {
    value.map(|secret| secret.expose_secret().to_owned())
}

#[derive(Clone, Debug, Default)]
pub(super) enum Reply {
    #[default]
    Canonical,
    Error(GatewayError),
    Mismatch,
    Unconvertible,
    InputRequired,
}

#[derive(Clone, Default)]
pub(super) struct FakeOperations {
    reply: Arc<Mutex<Option<Reply>>>,
    records: Arc<Mutex<Vec<Record>>>,
}

impl FakeOperations {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn set_reply(&self, reply: Reply) {
        *self.reply.lock().expect("the reply lock") = Some(reply);
    }

    pub(super) fn records(&self) -> Vec<Record> {
        self.records.lock().expect("the records lock").clone()
    }
}

#[async_trait]
impl OperationsPort for FakeOperations {
    async fn execute(
        &self,
        operation: GatewayOperation,
        context: &OperationContext,
        host_progress: Option<Arc<dyn ProgressSink>>,
    ) -> Result<GatewayResult, GatewayError> {
        self.records
            .lock()
            .expect("the records lock")
            .push(Record::of(&operation, context, host_progress.is_some()));
        if let Some(sink) = host_progress.as_ref() {
            sink.report(1.0_f64, Some(2.0_f64)).await;
        }
        match self
            .reply
            .lock()
            .expect("the reply lock")
            .clone()
            .unwrap_or_default()
        {
            Reply::Canonical => Ok(match &operation {
                GatewayOperation::Discover => GatewayResult::Discover(parse(DISCOVER_WIRE)),
                GatewayOperation::Authorized(_) | GatewayOperation::CallTool(_) => {
                    GatewayResult::ToolCall(parse(TOOL_CALL_WIRE))
                }
                GatewayOperation::ListTools => GatewayResult::ListTools(parse(LIST_TOOLS_WIRE)),
                GatewayOperation::ListPrompts => {
                    GatewayResult::ListPrompts(parse(LIST_PROMPTS_WIRE))
                }
                GatewayOperation::GetPrompt(_) => GatewayResult::GetPrompt(parse(GET_PROMPT_WIRE)),
                GatewayOperation::ListResources => {
                    GatewayResult::ListResources(parse(LIST_RESOURCES_WIRE))
                }
                GatewayOperation::ListResourceTemplates => {
                    GatewayResult::ListResourceTemplates(parse(LIST_TEMPLATES_WIRE))
                }
                GatewayOperation::ReadResource(_) => {
                    GatewayResult::ReadResource(parse(READ_RESOURCE_WIRE))
                }
            }),
            Reply::Error(error) => Err(error),
            Reply::Mismatch => Ok(mismatch_result()),
            Reply::Unconvertible => Ok(unconvertible_result()),
            Reply::InputRequired => Ok(GatewayResult::ToolCall(ToolCallResult::InputRequired(
                parse(INPUT_REQUIRED_WIRE),
            ))),
        }
    }
}

fn mismatch_result() -> GatewayResult {
    GatewayResult::Discover(parse(DISCOVER_WIRE))
}

// rmcp's PromptMessage content is a typed block, so a bare string fails the conversion
fn unconvertible_result() -> GatewayResult {
    GatewayResult::GetPrompt(parse(
        r#"{"messages":[{"role":"user","content":"test unconvertible"}]}"#,
    ))
}

fn parse<Value>(encoded: &str) -> Value
where
    Value: DeserializeOwned,
{
    serde_json::from_str(encoded).expect("the canonical result parses")
}

pub(super) fn authenticated_session() -> SessionAuth {
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(TEST_AUTH).expect("the auth fixture parses");
    let user = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the auth fixture builds");
    let mut server_headers = BTreeMap::new();
    server_headers.insert(
        String::from(TEST_SERVER),
        BTreeMap::from([(
            String::from("authorization"),
            SecretString::from(TEST_SERVER_SECRET),
        )]),
    );
    SessionAuth::new(McpAuthFields {
        user_api_key_auth: Some(user),
        mcp_auth_header: Some(SecretString::from(TEST_TOKEN)),
        mcp_servers: Some(vec![String::from(TEST_SERVER)]),
        mcp_server_auth_headers: Some(server_headers),
        oauth2_headers: None,
        mcp_protocol_version: None,
        raw_headers: Some(BTreeMap::from([(
            String::from("x-test-header"),
            SecretString::from(TEST_RAW_HEADER),
        )])),
        client_ip: Some(String::from(TEST_CLIENT_IP)),
    })
}

pub(super) struct Session {
    operations: FakeOperations,
    to_service: mpsc::Sender<ClientJsonRpcMessage>,
    outgoing: mpsc::Receiver<TxJsonRpcMessage<RoleServer>>,
    running: Option<RunningService<RoleServer, GatewayServer<FakeOperations>>>,
}

impl Session {
    pub(super) fn start(operations: FakeOperations, context: McpContext) -> Self {
        Self::build(operations, context, None)
    }

    pub(super) fn start_with_policy(
        operations: FakeOperations,
        context: McpContext,
        policy: GatewayVersionPolicy,
    ) -> Self {
        Self::build(operations, context, Some(policy))
    }

    fn build(
        operations: FakeOperations,
        context: McpContext,
        policy: Option<GatewayVersionPolicy>,
    ) -> Self {
        let recorded = operations.clone();
        let mut server = GatewayServer::new(
            operations,
            authenticated_session(),
            InitOverrides::default(),
            context,
        );
        if let Some(policy) = policy {
            server = server.with_version_policy(policy);
        }
        let (to_service, to_service_rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (from_service, outgoing) = mpsc::channel(CHANNEL_CAPACITY);
        let running = serve_directly(server, (from_service, to_service_rx), None);
        Self {
            operations: recorded,
            to_service,
            outgoing,
            running: Some(running),
        }
    }

    pub(super) fn records(&self) -> Vec<Record> {
        self.operations.records()
    }

    pub(super) fn set_reply(&self, reply: Reply) {
        self.operations.set_reply(reply);
    }

    pub(super) async fn send(&mut self, request: &str) {
        let call: JsonRpcRequest<ClientRequest> =
            serde_json::from_str(request).expect("the request fixture parses");
        self.to_service
            .send(ClientJsonRpcMessage::Request(call))
            .await
            .expect("the gateway service accepts the request");
    }

    pub(super) async fn next(&mut self) -> WireMessage {
        let encoded = self.next_text().await;
        serde_json::from_str(&encoded).expect("the message matches the wire model")
    }

    pub(super) async fn call(&mut self, request: &str) -> WireMessage {
        self.send(request).await;
        self.next().await
    }

    pub(super) async fn next_text(&mut self) -> String {
        let message = timeout(MESSAGE_TIMEOUT, self.outgoing.next())
            .await
            .expect("a message before the timeout")
            .expect("the gateway service stays open");
        serde_json::to_string(&message).expect("the message serializes")
    }

    pub(super) async fn call_text(&mut self, request: &str) -> String {
        self.send(request).await;
        self.next_text().await
    }

    pub(super) async fn close(mut self) {
        let mut running = self.running.take().expect("the session runs once");
        running.close().await.expect("the gateway service closes");
    }
}

pub(super) struct PeerHarness {
    peer: Peer<RoleServer>,
    outgoing: Option<mpsc::Receiver<TxJsonRpcMessage<RoleServer>>>,
    running: Option<RunningService<RoleServer, DummyServer>>,
    _to_service: mpsc::Sender<ClientJsonRpcMessage>,
}

impl PeerHarness {
    pub(super) fn start() -> Self {
        let (to_service, to_service_rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (from_service, outgoing) = mpsc::channel(CHANNEL_CAPACITY);
        let running = serve_directly(DummyServer, (from_service, to_service_rx), None);
        Self {
            peer: running.peer().clone(),
            outgoing: Some(outgoing),
            running: Some(running),
            _to_service: to_service,
        }
    }

    pub(super) fn context(&self) -> RequestContext<RoleServer> {
        RequestContext::new(RequestId::Number(1), self.peer.clone())
    }

    pub(super) fn peer(&self) -> Peer<RoleServer> {
        self.peer.clone()
    }

    pub(super) fn take_outgoing(&mut self) -> mpsc::Receiver<TxJsonRpcMessage<RoleServer>> {
        self.outgoing.take().expect("the harness reads once")
    }

    pub(super) async fn next(&mut self) -> WireMessage {
        let mut outgoing = self.take_outgoing();
        let message = timeout(MESSAGE_TIMEOUT, outgoing.next())
            .await
            .expect("a message before the timeout")
            .expect("the gateway service stays open");
        let encoded = serde_json::to_string(&message).expect("the message serializes");
        serde_json::from_str(&encoded).expect("the message matches the wire model")
    }

    pub(super) async fn close(mut self) {
        let mut running = self.running.take().expect("the harness runs once");
        running.close().await.expect("the gateway service closes");
    }
}

pub(super) struct DummyServer;

impl ServerHandler for DummyServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::default()
    }
}

#[derive(Deserialize)]
pub(super) struct WireMessage {
    pub(super) result: Option<WireResult>,
    pub(super) error: Option<WireError>,
    pub(super) method: Option<String>,
    pub(super) params: Option<WireParams>,
}

#[derive(Deserialize)]
pub(super) struct WireError {
    pub(super) code: i64,
    pub(super) message: String,
    pub(super) data: Option<Json>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WireParams {
    pub(super) progress_token: Option<Json>,
    pub(super) progress: Option<f64>,
    pub(super) total: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WireResult {
    pub(super) protocol_version: Option<String>,
    pub(super) capabilities: Option<WireCapabilities>,
    pub(super) server_info: Option<WireImplementation>,
    pub(super) instructions: Option<String>,
    pub(super) tools: Option<Vec<WireTool>>,
    pub(super) next_cursor: Option<String>,
    pub(super) prompts: Option<Vec<WirePrompt>>,
    pub(super) resources: Option<Vec<WireResource>>,
    pub(super) resource_templates: Option<Vec<WireResourceTemplate>>,
    pub(super) messages: Option<Vec<WirePromptMessage>>,
    pub(super) description: Option<String>,
    pub(super) contents: Option<Vec<WireContents>>,
    pub(super) content: Option<Vec<WireContent>>,
    pub(super) is_error: Option<bool>,
    pub(super) supported_versions: Option<Vec<String>>,
    pub(super) result_type: Option<String>,
    pub(super) cache_scope: Option<String>,
    pub(super) ttl_ms: Option<u64>,
    pub(super) request_state: Option<String>,
    #[serde(rename = "_meta")]
    pub(super) meta: Option<Object>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WireCapabilities {
    pub(super) tools: Option<WireListChanged>,
    pub(super) prompts: Option<WireListChanged>,
    pub(super) resources: Option<WireResources>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WireListChanged {
    pub(super) list_changed: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WireResources {
    pub(super) subscribe: Option<bool>,
    pub(super) list_changed: Option<bool>,
}

#[derive(Deserialize)]
pub(super) struct WireImplementation {
    pub(super) name: String,
    pub(super) version: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WireTool {
    pub(super) name: String,
    pub(super) description: Option<String>,
    pub(super) input_schema: Option<Object>,
    #[serde(rename = "_meta")]
    pub(super) meta: Option<Object>,
}

#[derive(Deserialize)]
pub(super) struct WirePrompt {
    pub(super) name: String,
    pub(super) description: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WireResource {
    pub(super) uri: String,
    pub(super) name: String,
    pub(super) mime_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct WireResourceTemplate {
    pub(super) uri_template: String,
    pub(super) name: String,
    pub(super) description: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct WirePromptMessage {
    pub(super) role: String,
    pub(super) content: WireContent,
}

#[derive(Deserialize)]
pub(super) struct WireContent {
    #[serde(rename = "type")]
    pub(super) kind: Option<String>,
    pub(super) text: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct WireContents {
    pub(super) uri: String,
    pub(super) text: Option<String>,
}

pub(super) fn message_meta(meta: Option<&Object>, key: &str) -> Option<Json> {
    meta.and_then(|fields| fields.get(key)).cloned()
}

#[derive(Clone, Default)]
pub(super) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    pub(super) fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.to_vec()).expect("the captured log lines are UTF-8")
    }
}

impl io::Write for Captured {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// a scoped fmt subscriber, so a test reads the handler's error log lines
pub(super) fn capture_logs() -> (Captured, DefaultGuard) {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    (captured, set_default(subscriber))
}
