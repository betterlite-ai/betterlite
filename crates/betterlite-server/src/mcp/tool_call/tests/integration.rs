#![cfg(test)]

use super::super::error::{CallError, DispatchError};
use super::super::limits::CallLimits;
use super::super::resolve::Lookup;
use super::super::{ToolCall, ToolCalls};
use super::{headers, server, setup};
use crate::guardrails::callback_caps::errors::ProxyHookError as HookError;
use crate::mcp::catalog_guard::headers::HeaderSanitizeContext;
use crate::mcp::hook_payloads::ToolArguments;
use crate::mcp::ops_auth::byok::{ByokChecks, CredentialRead};
use crate::mcp::tool_precheck::checks::KeyTeamToolAccess;
use crate::mcp::tool_precheck::hooks::{AuthGuardrailsInputs, McpGuardrailHooks};
use crate::mcp::upstream_client::UpstreamClients;
use crate::mcp::upstream_client::environment::EnvError;
use async_trait::async_trait;
use axum::{
    Json as JsonBody, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse as _, Response},
    routing::post,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth as KeyAuth;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_guardrail_policy::GuardrailPolicySettings;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_db::mcp_user_credentials::types::CredentialError;
use betterlite_db::oauth_token_resolution::TokenResolutionError;
use betterlite_mcp::client::http_transport::{
    capture::{BodyChunks, CapturedBody, ErrorCapture, Exchange},
    send::HttpBase,
};
use betterlite_mcp::client::sdk_runtime::runtime::SdkRuntime;
use betterlite_mcp::client::sessions::stdio::SDK_SHUTDOWN;
use betterlite_mcp::client::tools::{
    progress::ProgressHost,
    result::{ContentBlock, ToolCallResult},
};
use betterlite_mcp::credential_contracts::byok_cache::{ByokCredentialCache, SystemClock};
use betterlite_mcp::credential_contracts::errors::CredResult;
use betterlite_mcp::openapi_tools::{
    output::OpenApiToolOutput, request_headers::OpenApiCallContext,
};
use betterlite_mcp::outbound_credentials::collaborators::{
    ExchangeRequest, OAuthToken, TokenExchanger,
};
use betterlite_mcp::registry::{
    servers::{RegistrySettings, ServerRegistry},
    tool_owner::ToolOwners,
};
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_health::instructions::ServerInstructions;
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::prefixes::PrefixPolicy;
use betterlite_mcp::tool_registry::{
    handler::{ToolHandler, ToolHandlerError},
    registry::ToolRegistry,
};
use betterlite_mcp::wire_compat::tool_outcome::WireCompat;
use betterlite_openai::openai_base_config::Object as HookData;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_prompts::arguments::json::{Json, Object};
use futures_util::future::BoxFuture;
use rmcp::model::ProgressToken;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use std::fs::read_to_string;
use std::{
    collections::{BTreeMap, HashMap},
    future::pending,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::NamedTempFile;
use tokio::{net::TcpListener, task::JoinSet};
use tokio_util::{sync::CancellationToken, task::TaskTracker};
use tracing::subscriber::set_default;

struct Store;
impl CredentialRead for Store {
    async fn credential(
        &self,
        _user: &str,
        _server: &str,
    ) -> Result<Option<SecretString>, CredentialError> {
        Ok(None)
    }
}
struct NoCapture;
impl ErrorCapture for NoCapture {
    fn capture<'body>(
        &'body self,
        _exchange: Exchange,
        _body: BodyChunks<'body>,
    ) -> BoxFuture<'body, CapturedBody> {
        Box::pin(async {
            CapturedBody {
                retained: Vec::new(),
                preview: String::new(),
            }
        })
    }
}
struct Access;
#[async_trait]
impl KeyTeamToolAccess for Access {
    type Error = io::Error;
    async fn is_tool_allowed_for_server(
        &self,
        _tool: &str,
        _server: &str,
        _auth: &KeyAuth,
    ) -> Result<bool, io::Error> {
        Ok(true)
    }
}
struct Host(Mutex<Vec<f64>>);
impl ProgressHost for Host {
    type Error = io::Error;
    async fn report(&self, progress: f64, _total: Option<f64>) -> Result<(), io::Error> {
        self.0.lock().unwrap().push(progress);
        Ok(())
    }
}
#[derive(Default)]
struct Instructions(Mutex<Vec<(String, Option<String>)>>);
impl ServerInstructions for Instructions {
    fn remember_instructions(&self, server: &str, instructions: Option<&str>) {
        self.0
            .lock()
            .unwrap()
            .push((server.to_owned(), instructions.map(str::to_owned)));
    }
    async fn ensure_instructions_cached(&self, _server: &MCPServer) {}
    fn instructions_are_ready(&self, _server: &MCPServer) -> bool {
        false
    }
    fn last_probe_within_cooldown(&self, _server_id: &str) -> bool {
        false
    }
    fn record_instructions_probe(&self, _server_id: &str) {}
}
fn no_token<'call>(
    _server: &'call MCPServer,
    _user: &'call str,
) -> BoxFuture<'call, Result<Option<SecretString>, TokenResolutionError>> {
    Box::pin(async { Ok(None) })
}

struct World {
    clients: UpstreamClients,
    registry: ServerRegistry,
    owners: ToolOwners,
    tools: ToolRegistry,
    limits: CallLimits,
    tasks: TaskTracker,
    cache: ByokCredentialCache,
    runtime: Arc<SdkRuntime>,
    instructions: Instructions,
    policy: PrefixPolicy,
}
impl World {
    fn new(record: &MCPServer) -> Self {
        let clients = setup::clients(record);
        let tasks = TaskTracker::new();
        let runtime = SdkRuntime::new(
            HttpBase {
                proxy: Arc::new(
                    ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap(),
                ),
                tls: clients.settings.tls.clone(),
            },
            Arc::new(NoCapture),
            tasks.clone(),
            SDK_SHUTDOWN,
        );
        Self {
            clients,
            registry: ServerRegistry::new(
                RegistrySettings {
                    public_mcp_servers: Vec::new(),
                    public_hub_strict: false,
                    internal_ip_ranges: None,
                },
                vec![record.clone()],
                Vec::new(),
            ),
            owners: ToolOwners {
                mapping: BTreeMap::from([("alias-work".to_owned(), "alias".to_owned())]),
            },
            tools: ToolRegistry::default(),
            limits: CallLimits::default(),
            tasks,
            cache: ByokCredentialCache {
                max_size: 4,
                ttl: Duration::from_secs(60),
                clock: Box::new(SystemClock),
                entries: Mutex::new(HashMap::new()),
            },
            runtime: Arc::new(runtime),
            instructions: Instructions::default(),
            policy: PrefixPolicy::default(),
        }
    }
    fn calls(&self) -> ToolCalls<'_, Store, Instructions> {
        ToolCalls {
            lookup: Lookup {
                registry: &self.registry,
                owners: &self.owners,
                policy: &self.policy,
                stdio: &self.clients.settings.stdio,
            },
            clients: &self.clients,
            byok: ByokChecks {
                database: None,
                cache: &self.cache,
                proxy_base_url: "https://proxy.test",
                root_path: "",
            },
            oauth: &no_token,
            limits: &self.limits,
            registry: &self.tools,
            runtime: Arc::clone(&self.runtime),
            instructions: &self.instructions,
            tasks: self.tasks.clone(),
        }
    }
}
static HEADER_CONTEXT: HeaderSanitizeContext<'static> = HeaderSanitizeContext {
    upstream_credential_names: &[],
    identity_header_names: &[],
    custom_key_header_name: None,
    client_side_auth_header_name: "authorization",
};
fn request() -> ToolCall<'static, Host> {
    ToolCall {
        server_name: "alias",
        name: "work",
        arguments: ToolArguments::new(),
        auth: None,
        mcp_auth_header: None,
        server_auth_headers: None,
        oauth2_headers: None,
        raw_headers: &[],
        hooks: None,
        logging: None,
        guardrail_context: None,
        header_context: &HEADER_CONTEXT,
        client_ip: None,
        root_path: "",
        progress: None,
        cancelled: CancellationToken::new(),
        wire_compat: WireCompat::Legacy,
    }
}
struct Hooks(Arc<Mutex<Vec<&'static str>>>);
enum HookPhase {
    Pre,
    During,
}
impl Hooks {
    fn apply(&self, phase: HookPhase, data: &mut HookData) {
        let event = match phase {
            HookPhase::Pre => {
                data.insert(
                    "modified_arguments".to_owned(),
                    serde_json::from_str(r#"{"changed":true}"#).unwrap(),
                );
                data.insert(
                    "extra_headers".to_owned(),
                    serde_json::from_str(r#"{"X-Hook":"hook"}"#).unwrap(),
                );
                "pre"
            }
            HookPhase::During => {
                assert_eq!(
                    data.get("mcp_arguments"),
                    Some(&serde_json::from_str(r#"{"changed":true}"#).unwrap())
                );
                "during"
            }
        };
        self.0.lock().unwrap().push(event);
    }
}
#[async_trait]
impl McpGuardrailHooks for Hooks {
    fn auth_guardrails(&self) -> AuthGuardrailsInputs {
        AuthGuardrailsInputs {
            policies: PolicyRegistry::default(),
            settings: GuardrailPolicySettings {
                premium_user: false,
                limits: ApiLimits::default(),
            },
        }
    }
    async fn pre_call(&self, _: Option<&KeyAuth>, data: &mut HookData) -> Result<(), HookError> {
        self.apply(HookPhase::Pre, data);
        Ok(())
    }
    async fn during_call(&self, _: Option<&KeyAuth>, data: &mut HookData) -> Result<(), HookError> {
        self.apply(HookPhase::During, data);
        Ok(())
    }
}
struct Handler(Arc<Mutex<Vec<(Object, OpenApiCallContext)>>>);
impl ToolHandler for Handler {
    fn call<'call>(
        &'call self,
        arguments: &'call Object,
        context: &'call OpenApiCallContext,
    ) -> BoxFuture<'call, Result<OpenApiToolOutput, ToolHandlerError>> {
        self.0
            .lock()
            .unwrap()
            .push((arguments.clone(), context.clone()));
        Box::pin(async { Ok(OpenApiToolOutput::Text("completed".to_owned())) })
    }
}

#[tokio::test]
async fn dispatch_openapi_runs_hooks_and_ignores_hook_headers() {
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    let mut record = server();
    record.fields.spec_path = Some("spec".to_owned());
    let world = World::new(&record);
    let seen = Arc::new(Mutex::new(Vec::new()));
    world.tools.register_tool(
        "alias-work",
        "test",
        Object::new(),
        Arc::new(Handler(Arc::clone(&seen))),
    );
    let hooks = Arc::new(Mutex::new(Vec::new()));
    let mut input = request();
    input.hooks = Some(Arc::new(Hooks(Arc::clone(&hooks))));
    input.mcp_auth_header = Some(SecretString::from("byok".to_owned()));
    let result = world
        .calls()
        .call_tool(input, &Access, &mut McpContext::default())
        .await
        .unwrap();
    let ToolCallResult::Complete(complete) = result else {
        panic!("expected complete");
    };
    let [ContentBlock::Text(text)] = complete.content.as_slice() else {
        panic!("expected text");
    };
    assert_eq!(text.text, "completed");
    assert_eq!(*hooks.lock().unwrap(), ["pre", "during"]);
    let recorded = seen.lock().unwrap();
    let (arguments, context) = recorded.first().unwrap();
    assert_eq!(arguments.get("changed"), Some(&Json::Bool(true)));
    assert_eq!(context.auth_header.as_deref(), Some("Bearer byok"));
    assert!(context.extra_headers.is_empty());
    assert!(context.resolved_auth_headers.is_empty());
    assert!(world.instructions.0.lock().unwrap().is_empty());
    drop(guard);
    let text = read_to_string(log.path()).unwrap();
    assert!(text.contains(
        "pre_mcp_call hook returned extra_headers for OpenAPI-backed MCP server 'alias'"
    ));
    assert!(text.contains("headers will be ignored"));
}

#[tokio::test]
async fn missing_byok_and_precheck_denials_never_run_hooks() {
    let mut record = server();
    record.fields.is_byok = true;
    let world = World::new(&record);
    let hooks = Arc::new(Mutex::new(Vec::new()));
    let mut input = request();
    input.hooks = Some(Arc::new(Hooks(Arc::clone(&hooks))));
    let error = world
        .calls()
        .call_tool(input, &Access, &mut McpContext::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("byok_auth_required"));
    assert!(hooks.lock().unwrap().is_empty());
    record.fields.is_byok = false;
    record.fields.disallowed_tools = Some(vec!["work".to_owned()]);
    let denied_world = World::new(&record);
    let mut denied = request();
    denied.hooks = Some(Arc::new(Hooks(Arc::clone(&hooks))));
    let denied_error = denied_world
        .calls()
        .call_tool(denied, &Access, &mut McpContext::default())
        .await
        .unwrap_err();
    assert!(denied_error.to_string().contains("denied"));
    assert!(hooks.lock().unwrap().is_empty());
}

#[derive(Deserialize)]
struct Rpc {
    method: String,
    id: Option<u64>,
    params: Option<Params>,
}
#[derive(Deserialize)]
struct Params {
    arguments: Option<Object>,
    #[serde(rename = "_meta")]
    meta: Option<ProgressMeta>,
}
#[derive(Deserialize)]
struct ProgressMeta {
    #[serde(rename = "progressToken")]
    token: ProgressToken,
}
type Received = Arc<Mutex<Vec<(HeaderMap, Option<Object>)>>>;

async fn upstream(
    State(seen): State<Received>,
    headers: HeaderMap,
    JsonBody(rpc): JsonBody<Rpc>,
) -> Response {
    let Some(id) = rpc.id else {
        return StatusCode::ACCEPTED.into_response();
    };
    let result = match rpc.method.as_str() {
        "initialize" => {
            r#"{"protocolVersion":"2025-03-26","capabilities":{"tools":{}},"serverInfo":{"name":"mock","version":"1"},"instructions":"remember me"}"#
        }
        "tools/list" => r#"{"tools":[]}"#,
        "tools/call" => {
            let token = rpc
                .params
                .as_ref()
                .and_then(|params| params.meta.as_ref())
                .map(|meta| serde_json::to_string(&meta.token).unwrap());
            let arguments = rpc.params.and_then(|params| params.arguments);
            let report_progress = arguments
                .as_ref()
                .is_some_and(|values| values.contains_key("report_progress"));
            let needs_input = arguments
                .as_ref()
                .is_some_and(|values| values.contains_key("request_input"));
            seen.lock().unwrap().push((headers, arguments));
            if report_progress {
                let progress_token = token.unwrap();
                let body = format!(
                    "event: message\ndata: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{\"progressToken\":{progress_token},\"progress\":1,\"total\":2}}}}\n\nevent: message\ndata: {{\"jsonrpc\":\"2.0\",\"id\":{id},\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"progressed\"}}]}}}}\n\n"
                );
                return ([("content-type", "text/event-stream")], body).into_response();
            }
            if needs_input {
                return ([("content-type", "application/json")], format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{{"resultType":"input_required","requestState":"opaque"}}}}"#)).into_response();
            }
            r#"{"content":[{"type":"text","text":"wire result"}],"isError":false}"#
        }
        other => panic!("unexpected method {other}"),
    };
    (
        [("content-type", "application/json")],
        format!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#),
    )
        .into_response()
}

#[tokio::test]
async fn regular_dispatch_uses_real_client_headers_arguments_and_instructions() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new()
        .route("/mcp", post(upstream))
        .with_state(Arc::clone(&seen));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let mut record = server();
    record.fields.url = Some(format!("http://{address}/mcp"));
    record.fields.static_headers = Some(BTreeMap::from([(
        "X-Static".to_owned(),
        "static".to_owned(),
    )]));
    let world = World::new(&record);
    let mut input = request();
    input.hooks = Some(Arc::new(Hooks(Arc::new(Mutex::new(Vec::new())))));
    let result = Box::pin(
        world
            .calls()
            .call_tool(input, &Access, &mut McpContext::default()),
    )
    .await
    .unwrap();
    let ToolCallResult::Complete(complete) = result else {
        panic!("expected complete");
    };
    assert!(!complete.is_error, "{complete:?}");
    let recorded = seen.lock().unwrap();
    let (headers, arguments) = recorded.first().unwrap();
    assert_eq!(headers.get("x-static").unwrap(), "static");
    assert_eq!(headers.get("x-hook").unwrap(), "hook");
    assert_eq!(
        arguments.as_ref().unwrap().get("changed"),
        Some(&Json::Bool(true))
    );
    assert_eq!(
        *world.instructions.0.lock().unwrap(),
        [("one".to_owned(), Some("remember me".to_owned()))]
    );
}

struct Exchanger(Mutex<Vec<String>>);
impl Exchanger {
    fn record(&self, operation: &str, exchange: &ExchangeRequest<'_>) -> usize {
        let mut events = self.0.lock().unwrap();
        events.push(format!(
            "{operation}:{}:{}",
            exchange.server.server_id,
            exchange.subject_token.expose_secret()
        ));
        events.len()
    }
}
impl TokenExchanger for Exchanger {
    fn exchange<'call>(
        &'call self,
        exchange: ExchangeRequest<'call>,
    ) -> BoxFuture<'call, CredResult<OAuthToken>> {
        Box::pin(async move {
            let token = if self.record("exchange", &exchange) == 1 {
                "stale"
            } else {
                "fresh"
            };
            Ok(OAuthToken {
                access_token: SecretString::from(token.to_owned()),
                expires_at: None,
                scopes: Vec::new(),
            })
        })
    }
    fn invalidate<'call>(&'call self, exchange: ExchangeRequest<'call>) -> BoxFuture<'call, ()> {
        Box::pin(async move {
            self.record("invalidate", &exchange);
        })
    }
}

async fn reject_stale(state: State<Received>, headers: HeaderMap, rpc: JsonBody<Rpc>) -> Response {
    if headers
        .get("authorization")
        .is_some_and(|value| value == "Bearer stale")
    {
        return (
            StatusCode::UNAUTHORIZED,
            [("www-authenticate", "Bearer realm=rotate")],
        )
            .into_response();
    }
    upstream(state, headers, rpc).await
}

#[tokio::test]
async fn obo_rebuilds_real_client_with_new_credential_after_invalidation() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let router = Router::new()
        .route("/mcp", post(reject_stale))
        .with_state(Arc::clone(&seen));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let mut record = server();
    record.fields.url = Some(format!("http://{address}/mcp"));
    record.fields.auth_type = Some(MCPAuth::Oauth2TokenExchange);
    let exchanger = Arc::new(Exchanger(Mutex::new(Vec::new())));
    let mut world = World::new(&record);
    world
        .clients
        .services
        .credentials
        .collaborators
        .token_exchanger = Arc::<Exchanger>::clone(&exchanger);
    let raw = vec![(
        "Authorization".to_owned(),
        SecretString::from("Bearer subject".to_owned()),
    )];
    let mut input = request();
    input.raw_headers = &raw;
    let result = Box::pin(
        world
            .calls()
            .call_tool(input, &Access, &mut McpContext::default()),
    )
    .await
    .unwrap();
    let ToolCallResult::Complete(complete) = result else {
        panic!("expected result");
    };
    assert!(!complete.is_error, "{complete:?}");
    assert_eq!(
        *exchanger.0.lock().unwrap(),
        [
            "exchange:one:subject",
            "invalidate:one:subject",
            "exchange:one:subject"
        ]
    );
    let recorded = seen.lock().unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded.first().unwrap().0.get("authorization").unwrap(),
        "Bearer fresh"
    );
    assert_eq!(
        *world.instructions.0.lock().unwrap(),
        [("one".to_owned(), None)]
    );
}

struct HungHandler;
impl ToolHandler for HungHandler {
    fn call<'call>(
        &'call self,
        _arguments: &'call Object,
        _context: &'call OpenApiCallContext,
    ) -> BoxFuture<'call, Result<OpenApiToolOutput, ToolHandlerError>> {
        Box::pin(pending())
    }
}
#[tokio::test(start_paused = true)]
async fn openapi_timeout_releases_concurrency_permit() {
    let mut record = server();
    record.fields.spec_path = Some("spec".to_owned());
    record.fields.timeout = Some(2.0_f64);
    record.fields.max_concurrent_requests = Some(1);
    let world = World::new(&record);
    world
        .tools
        .register_tool("alias-work", "test", Object::new(), Arc::new(HungHandler));
    let error = world
        .calls()
        .call_tool(request(), &Access, &mut McpContext::default())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "MCP tool call timed out after 2s");
    let semaphore = world.limits.semaphore("one", Some(1)).unwrap().unwrap();
    assert_eq!(semaphore.available_permits(), 1);
}

#[rstest]
#[case::modern(WireCompat::Modern)]
#[case::legacy(WireCompat::Legacy)]
#[tokio::test]
async fn modern_wire_controls_input_required_results(#[case] wire: WireCompat) {
    let router = Router::new()
        .route("/mcp", post(upstream))
        .with_state(Arc::new(Mutex::new(Vec::new())));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let mut record = server();
    record.fields.url = Some(format!("http://{address}/mcp"));
    let world = World::new(&record);
    let mut input = request();
    input.wire_compat = wire;
    input.arguments = serde_json::from_str(r#"{"request_input":true}"#).unwrap();
    let result = Box::pin(
        world
            .calls()
            .call_tool(input, &Access, &mut McpContext::default()),
    )
    .await
    .unwrap();
    match (wire, result) {
        (WireCompat::Modern, ToolCallResult::InputRequired(result)) => {
            assert_eq!(result.request_state.as_deref(), Some("opaque"))
        }
        (WireCompat::Legacy, ToolCallResult::Complete(result)) => assert!(result.is_error),
        (WireCompat::Modern, ToolCallResult::Complete(_))
        | (WireCompat::Legacy, ToolCallResult::InputRequired(_)) => panic!("wrong wire result"),
    }
}

#[tokio::test(start_paused = true)]
async fn openapi_timeout_defaults_to_client_setting_and_bounds_permit_wait() {
    let mut record = server();
    record.fields.spec_path = Some("spec".to_owned());
    record.fields.max_concurrent_requests = Some(1);
    let world = World::new(&record);
    let seen = Arc::new(Mutex::new(Vec::new()));
    world.tools.register_tool(
        "alias-work",
        "test",
        Object::new(),
        Arc::new(Handler(Arc::clone(&seen))),
    );
    let semaphore = world.limits.semaphore("one", Some(1)).unwrap().unwrap();
    let permit = semaphore.acquire().await.unwrap();
    let failure = world
        .calls()
        .call_tool(request(), &Access, &mut McpContext::default())
        .await
        .unwrap_err();
    assert_eq!(failure.to_string(), "MCP tool call timed out after 60s");
    assert!(seen.lock().unwrap().is_empty());
    drop(permit);
    assert_eq!(semaphore.available_permits(), 1);
}

#[tokio::test]
async fn missing_user_static_header_fails_before_client_dispatch() {
    let mut record = server();
    record.fields.static_headers = Some(BTreeMap::from([(
        "X-Key".to_owned(),
        "${USER_KEY}".to_owned(),
    )]));
    record.fields.env_vars =
        Some(serde_json::from_str(r#"[{"name":"USER_KEY","scope":"user"}]"#).unwrap());
    let world = World::new(&record);
    let failure = world
        .calls()
        .call_tool(request(), &Access, &mut McpContext::default())
        .await
        .unwrap_err();
    let DispatchError::Call(CallError::Environment(EnvError::Missing(missing))) = failure else {
        panic!("expected missing user environment");
    };
    assert_eq!(missing.missing, ["USER_KEY"]);
    assert_eq!(missing.server_id, "one");
}

#[tokio::test]
async fn openapi_exchange_uses_original_caller_subject_and_resolved_headers() {
    let mut record = server();
    record.fields.spec_path = Some("spec".to_owned());
    record.fields.auth_type = Some(MCPAuth::Oauth2TokenExchange);
    record.fields.extra_headers = Some(vec!["X-Trace".to_owned(), "Authorization".to_owned()]);
    let mut world = World::new(&record);
    let exchanger = Arc::new(Exchanger(Mutex::new(Vec::new())));
    world
        .clients
        .services
        .credentials
        .collaborators
        .token_exchanger = Arc::<Exchanger>::clone(&exchanger);
    let seen = Arc::new(Mutex::new(Vec::new()));
    world.tools.register_tool(
        "alias-work",
        "test",
        Object::new(),
        Arc::new(Handler(Arc::clone(&seen))),
    );
    let oauth = headers(&[("Authorization", "Bearer original")]);
    let raw = vec![
        (
            "Authorization".to_owned(),
            SecretString::from("Bearer raw".to_owned()),
        ),
        ("X-Trace".to_owned(), SecretString::from("trace".to_owned())),
    ];
    let mut input = request();
    input.oauth2_headers = Some(&oauth);
    input.raw_headers = &raw;
    world
        .calls()
        .call_tool(input, &Access, &mut McpContext::default())
        .await
        .unwrap();
    assert_eq!(*exchanger.0.lock().unwrap(), ["exchange:one:original"]);
    let recorded = seen.lock().unwrap();
    let context = &recorded.first().unwrap().1;
    assert_eq!(context.extra_headers.get("X-Trace").unwrap(), "trace");
    assert!(!context.extra_headers.contains_key("Authorization"));
    assert_eq!(
        context.resolved_auth_headers.get("Authorization").unwrap(),
        "Bearer stale"
    );
}

#[tokio::test]
async fn dispatch_forwards_upstream_progress_to_the_host() {
    let router = Router::new()
        .route("/mcp", post(upstream))
        .with_state(Arc::new(Mutex::new(Vec::new())));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    let mut record = server();
    record.fields.url = Some(format!("http://{address}/mcp"));
    let world = World::new(&record);
    let host = Host(Mutex::new(Vec::new()));
    let mut input = request();
    input.progress = Some(&host);
    input.arguments = serde_json::from_str(r#"{"report_progress":true}"#).unwrap();
    let result = Box::pin(
        world
            .calls()
            .call_tool(input, &Access, &mut McpContext::default()),
    )
    .await
    .unwrap();
    let ToolCallResult::Complete(complete) = result else {
        panic!("expected completion");
    };
    assert!(!complete.is_error, "{complete:?}");
    let updates = host.0.lock().unwrap();
    assert_eq!(updates.len(), 1);
    assert_eq!(updates.first().unwrap().to_bits(), 1.0_f64.to_bits());
}
