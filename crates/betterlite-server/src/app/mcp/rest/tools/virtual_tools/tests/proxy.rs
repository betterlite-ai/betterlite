use std::future::{Future, ready};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::callback_logger::{CallbackLogger, error::LoggerError, event::LoggerEvent};
use betterlite_logging::mcp_tool_hook::types::{McpPostCallResponse, McpToolHookCall};
use betterlite_logging::registry::{
    Registration, identity::CallbackIdentity, phases::CallbackList, sink::CallbackSink,
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rmcp::{
    RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
        JsonObject, ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities,
        ServerConfig, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use rstest::rstest;
use tokio::{net::TcpListener, task::JoinSet};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::super::super::{
    Ports,
    tests::{register_local, registry_with, tool_server},
};
use crate::app::mcp::{mount_public, state::McpState};
use crate::app::tests::master_key_config;
use crate::guardrails::callback_caps::errors::HttpException;
use crate::proxy_logging::{state::callbacks::install_hooks_service, testing::RecordingProxyHooks};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::{router, state_for};
use crate::state::ServerState;

#[derive(Clone, Copy)]
enum Mode {
    Leave,
    Block,
    Rewrite,
}

struct Seen {
    text: String,
    call_id: Option<Json>,
    metadata: Option<Json>,
    kwargs: String,
}

struct Probe {
    mode: Mode,
    seen: Mutex<Vec<Seen>>,
    failures: Mutex<Vec<Arc<LoggerEvent>>>,
    successes: Mutex<Vec<Arc<LoggerEvent>>>,
}

#[async_trait]
impl CallbackLogger for Probe {
    fn callback_name(&self) -> &'static str {
        "proxy_probe"
    }

    async fn async_post_mcp_tool_call_hook(
        &self,
        call: McpToolHookCall<'_>,
    ) -> Result<Option<McpPostCallResponse>, LoggerError> {
        let [Json::Object(content)] = call.original.content.as_slice() else {
            panic!("expected one upstream content block");
        };
        let Some(Json::Text(text)) = content.get("text") else {
            panic!("expected upstream text");
        };
        self.seen.lock().unwrap().push(Seen {
            text: text.clone(),
            call_id: call.kwargs.get("litellm_call_id").cloned(),
            metadata: call.kwargs.get("mcp_tool_call_metadata").cloned(),
            kwargs: serde_json::to_string(call.kwargs).unwrap(),
        });
        let replacement = match self.mode {
            Mode::Leave => return Ok(None),
            Mode::Block => {
                call.original.is_error = true;
                r#"[{"type":"text","text":"MCP inspection blocked the result"}]"#
            }
            Mode::Rewrite => r#"[{"type":"text","text":"masked"}]"#,
        };
        call.response.mcp_tool_call_response = serde_json::from_str(replacement).unwrap();
        Ok(None)
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.failures.lock().unwrap().push(event);
        Ok(())
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.successes.lock().unwrap().push(event);
        Ok(())
    }
}

struct Upstream;
impl ServerHandler for Upstream {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_protocol_version(ProtocolVersion::LATEST_WITH_INITIALIZE)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let reply = if &*request.name == "fail" {
            CallToolResult::error(vec![ContentBlock::text("upstream tool failed")])
        } else {
            CallToolResult::success(vec![ContentBlock::text("done reading")])
        };
        Ok(CallToolResponse::from(reply))
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> {
        let tools = [
            Tool::new("read", "Read the document", JsonObject::new()),
            Tool::new("fail", "Fail the document", JsonObject::new()),
        ];
        ready(Ok(ListToolsResult::with_all_items(Vec::from(tools))))
    }
}

struct Harness {
    app: Router,
    rest: Router,
    state: Arc<ServerState>,
    probe: Arc<Probe>,
    hooks: Arc<RecordingProxyHooks>,
    tasks: JoinSet<()>,
    _backend: Arc<Ports>,
}

impl Harness {
    fn start(mode: Mode) -> Self {
        let state = state_for(&master_key_config());
        let hooks = Arc::new(RecordingProxyHooks::default());
        install_hooks_service(
            &state.shared.proxy_logging,
            Arc::<RecordingProxyHooks>::clone(&hooks),
        );
        let probe = Arc::new(Probe {
            mode,
            seen: Mutex::default(),
            failures: Mutex::default(),
            successes: Mutex::default(),
        });
        let identity = CallbackIdentity {
            class_name: "ProxyProbe".to_owned(),
            attributes: IndexMap::new(),
        };
        let sink = CallbackSink::Logger(Arc::<Probe>::clone(&probe));
        let registered = state.shared.callbacks.write().unwrap().register(
            identity,
            sink,
            CallbackList::Callbacks,
        );
        assert_eq!(registered, Registration::Registered);
        let mcp = McpState::shared(&state);
        let mut ports = Ports::build(&mcp, &state, mcp.upstream.as_ref().unwrap()).unwrap();
        ports.call_id = Uuid::nil;
        Self {
            app: mount_public(Router::new(), &state),
            rest: router(Arc::clone(&state), Router::new(), Router::new()),
            state,
            probe,
            hooks,
            tasks: JoinSet::new(),
            _backend: ports.share(),
        }
    }

    async fn serve_upstream(&mut self) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let service: StreamableHttpService<Upstream, LocalSessionManager> =
            StreamableHttpService::new(
                || Ok(Upstream),
                Arc::default(),
                StreamableHttpServerConfig::default(),
            );
        let upstream = Router::new().nest_service("/read", service);
        self.tasks.spawn(async move {
            axum::serve(listener, upstream).await.unwrap();
        });
        let mut server: MCPServer = serde_json::from_str(r#"{"server_id":"test_srv","name":"test_srv","transport":"http","available_on_public_internet":false,"allow_all_keys":true}"#).unwrap();
        server.fields.url = Some(format!("http://{address}/read"));
        let registry = &self.state.shared.mcp_registry;
        *registry.servers.write().await = registry_with(server, Vec::new());
    }

    async fn proxy(&self, name: &str, arguments: &str) -> String {
        let body = format!(
            r#"{{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{{"name":"{name}","arguments":{arguments}}}}}"#
        );
        send(&self.app, "/mcp/proxy", body).await
    }

    async fn tool_id(&self, query: &str) -> String {
        let payload = self
            .proxy("search_tools", &format!(r#"{{"query":"{query}"}}"#))
            .await;
        let text = reply(&payload)["content"][0]["text"].clone();
        let hits: JsonValue = serde_json::from_str(text.as_str().unwrap()).unwrap();
        hits[0]["tool_id"].as_str().unwrap().to_owned()
    }

    async fn call_tool(&self, query: &str) -> String {
        let id = self.tool_id(query).await;
        self.proxy(
            "call_tool",
            &format!(r#"{{"tool_id":"{id}","arguments":{{}}}}"#),
        )
        .await
    }

    async fn finish(mut self) -> (Arc<Probe>, Arc<RecordingProxyHooks>) {
        drain_tasks(&self.state).await;
        self.tasks.shutdown().await;
        (self.probe, self.hooks)
    }
}

async fn send(app: &Router, path: &str, body: String) -> String {
    let request = Request::post(path)
        .extension(ConnectInfo("127.0.0.1:8080".parse::<SocketAddr>().unwrap()))
        .header(header::AUTHORIZATION, "Bearer sk-master")
        .header(header::HOST, "gateway.example")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-mcp-auth", "seeded-secret")
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn reply(payload: &str) -> JsonValue {
    let frame = payload
        .lines()
        .map(|line| line.strip_prefix("data:").unwrap_or(line).trim())
        .find(|line| line.starts_with('{') && line.contains(r#""result""#))
        .unwrap_or_else(|| panic!("no result frame in {payload}"));
    serde_json::from_str::<JsonValue>(frame).unwrap()["result"].clone()
}

fn events(list: &Mutex<Vec<Arc<LoggerEvent>>>) -> Vec<JsonValue> {
    let events = list.lock().unwrap();
    let calls = events
        .iter()
        .filter(|event| event.payload.call_type == "call_mcp_tool");
    calls
        .map(|event| serde_json::to_value(&*event.payload).unwrap())
        .collect()
}

fn assert_nothing_leaked(probe: &Probe) {
    let everything = format!(
        "{:?}{:?}",
        events(&probe.failures),
        events(&probe.successes)
    );
    let hooks: String = probe
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|seen| seen.kwargs.clone())
        .collect();
    for text in [everything, hooks] {
        assert!(!text.contains("seeded-secret"), "{text}");
        assert!(!text.contains("secret_fields"), "{text}");
    }
}

#[tokio::test]
async fn blocks_proxy_result() {
    let mut harness = Harness::start(Mode::Block);
    harness.serve_upstream().await;
    let payload = harness.call_tool("read").await;
    let result = reply(&payload);
    assert_eq!(result["isError"], true);
    assert_eq!(
        result["content"][0]["text"],
        "MCP inspection blocked the result"
    );
    assert!(!payload.contains("done reading"), "{payload}");
    let (probe, hooks) = harness.finish().await;
    let seen = probe.seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen.first().unwrap().text, "done reading");
    let failures = events(&probe.failures);
    assert_eq!(failures.len(), 1);
    let failure = failures.first().unwrap();
    assert_eq!(
        failure["error_information"]["error_class"],
        "MCPToolResultError"
    );
    assert!(events(&probe.successes).is_empty());
    assert_eq!(hooks.calls().failures, 1);
    let handed = hooks.handed_failures();
    assert_eq!(
        handed.first().unwrap().route.as_deref(),
        Some("/mcp/call_tool")
    );
}

#[tokio::test]
async fn rewrites_proxy_result() {
    let mut harness = Harness::start(Mode::Rewrite);
    harness.serve_upstream().await;
    let payload = harness.call_tool("read").await;
    let result = reply(&payload);
    assert_eq!(result["content"][0]["text"], "masked");
    assert_ne!(result["isError"], true);
    assert!(!payload.contains("done reading"), "{payload}");
    let (probe, hooks) = harness.finish().await;
    let successes = events(&probe.successes);
    assert_eq!(successes.len(), 1);
    let logged = serde_json::to_string(&successes).unwrap();
    assert!(logged.contains("masked"), "{logged}");
    assert!(!logged.contains("done reading"), "{logged}");
    assert!(events(&probe.failures).is_empty());
    assert_eq!(hooks.calls().failures, 0);
}

#[tokio::test]
async fn logs_proxy_success() {
    let mut harness = Harness::start(Mode::Leave);
    harness.serve_upstream().await;
    let rest = r#"{"server_id":"test_srv","name":"read","arguments":{}}"#.to_owned();
    send(&harness.rest, "/mcp-rest/tools/call", rest).await;
    let payload = harness.call_tool("read").await;
    assert_eq!(reply(&payload)["content"][0]["text"], "done reading");
    let (probe, hooks) = harness.finish().await;
    let successes = events(&probe.successes);
    let [rest_event, proxy_event] = successes.as_slice() else {
        panic!("expected one REST and one proxy success: {successes:?}");
    };
    assert_eq!(proxy_event["litellm_call_id"], Uuid::nil().to_string());
    assert_eq!(proxy_event["call_type"], rest_event["call_type"]);
    assert_eq!(proxy_event["model"], rest_event["model"]);
    assert_eq!(proxy_event["response_cost"], rest_event["response_cost"]);
    let metadata = &proxy_event["metadata"];
    assert_eq!(
        metadata["mcp_tool_call_metadata"],
        rest_event["metadata"]["mcp_tool_call_metadata"]
    );
    assert_eq!(
        metadata["user_api_key_user_id"],
        rest_event["metadata"]["user_api_key_user_id"]
    );
    let seen = probe.seen.lock().unwrap();
    let hook = seen.last().unwrap();
    assert_eq!(hook.call_id, Some(Json::Text(Uuid::nil().to_string())));
    assert!(hook.metadata.is_some());
    assert!(events(&probe.failures).is_empty());
    assert_eq!(hooks.calls().failures, 0);
}

#[tokio::test]
async fn logs_proxy_tool_error() {
    let mut harness = Harness::start(Mode::Leave);
    harness.serve_upstream().await;
    let payload = harness.call_tool("fail").await;
    let result = reply(&payload);
    assert_eq!(result["isError"], true);
    assert_eq!(result["content"][0]["text"], "upstream tool failed");
    let (probe, hooks) = harness.finish().await;
    assert_eq!(probe.seen.lock().unwrap().len(), 1);
    let failures = events(&probe.failures);
    assert_eq!(failures.len(), 1);
    let failure = failures.first().unwrap();
    assert!(
        failure["error_str"]
            .as_str()
            .unwrap()
            .contains("upstream tool failed")
    );
    assert!(!failure["metadata"]["mcp_tool_call_metadata"].is_null());
    assert!(events(&probe.successes).is_empty());
    assert_eq!(hooks.calls().failures, 1);
    let handed = hooks.handed_failures();
    assert_eq!(
        handed.first().unwrap().route.as_deref(),
        Some("/mcp/call_tool")
    );
    assert_nothing_leaked(&probe);
}

#[tokio::test]
async fn logs_proxy_exception() {
    let mut harness = Harness::start(Mode::Leave);
    let registry = &harness.state.shared.mcp_registry;
    register_local(registry, tool_server(), "serialize", "toolsrv-serialize").await;
    harness.hooks.set_failure(Some(HttpException {
        status: 418,
        detail: "replaced".to_owned(),
    }));
    let payload = harness.call_tool("serialize").await;
    assert!(payload.contains("missing obj"), "{payload}");
    assert!(!payload.contains("replaced"), "{payload}");
    let (probe, hooks) = harness.finish().await;
    assert!(probe.seen.lock().unwrap().is_empty());
    assert_eq!(events(&probe.failures).len(), 1);
    assert!(events(&probe.successes).is_empty());
    assert_eq!(hooks.calls().failures, 1);
}

#[tokio::test]
async fn logs_proxy_auth_error() {
    let mut harness = Harness::start(Mode::Leave);
    let server = serde_json::from_str(r#"{"server_id":"toolsrv","name":"toolsrv","transport":"http","url":"https://example.invalid","spec_path":"openapi.json","auth_type":"oauth2","oauth2_flow":"authorization_code","allow_all_keys":true,"available_on_public_internet":true}"#).unwrap();
    let registry = &harness.state.shared.mcp_registry;
    register_local(registry, server, "get_stock", "toolsrv-get_stock").await;
    let id = harness.tool_id("get_stock").await;
    let arguments = format!(r#"{{"tool_id":"{id}","arguments":{{}}}}"#);
    let payload = harness.proxy("call_tool", &arguments).await;
    assert!(payload.contains("Unauthorized"), "{payload}");
    let (probe, hooks) = harness.finish().await;
    assert!(probe.seen.lock().unwrap().is_empty());
    assert_eq!(events(&probe.failures).len(), 1);
    assert!(events(&probe.successes).is_empty());
    assert_eq!(hooks.calls().failures, 0);
}

#[rstest]
#[case::search_tools("search_tools", r#"{"query":"read"}"#)]
#[case::get_tool_schema("get_tool_schema", "")]
#[tokio::test]
async fn skips_proxy_discovery(#[case] name: &str, #[case] arguments: &str) {
    let mut harness = Harness::start(Mode::Block);
    harness.serve_upstream().await;
    let id = harness.tool_id("read").await;
    let input = if arguments.is_empty() {
        format!(r#"{{"tool_id":"{id}"}}"#)
    } else {
        arguments.to_owned()
    };
    let payload = harness.proxy(name, &input).await;
    assert_ne!(reply(&payload)["isError"], true, "{payload}");
    assert!(payload.contains(&id), "{payload}");
    let (probe, hooks) = harness.finish().await;
    assert!(probe.seen.lock().unwrap().is_empty());
    assert!(events(&probe.failures).is_empty());
    assert!(events(&probe.successes).is_empty());
    assert_eq!(hooks.calls().failures, 0);
}
