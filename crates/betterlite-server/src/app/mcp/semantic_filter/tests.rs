#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};

use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_ops::hooks::mcp_semantic_filter::{
    SemanticFilterError, SemanticFilterRuntime, SemanticToolFilterConfig,
    SemanticToolFilterSettings, SemanticToolIndex as _,
};
use betterlite_server_ops::hooks::semantic_filter_proxy::runtime::FilterRuntimeCell;
use betterlite_server_ops::hooks::semantic_filter_proxy::startup::start_semantic_filter;
use rmcp::model::{
    ErrorData, JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities,
    ServerConfig, Tool,
};
use rmcp::service::RequestContext;
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rmcp::{RoleServer, ServerHandler};
use serde::Deserialize;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

use super::{GatewayFilterRuntime, start};
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::install_router;
use crate::app::mcp::llm_tools::McpLlmTools;
use crate::app::mcp::state::McpState;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const CONTEXT_ERROR: &str = r#"{"error":{"message":"This model's maximum context length is 8192 tokens, however you requested 9000 tokens. Please reduce your prompt.","type":"invalid_request_error","param":"input","code":"context_length_exceeded"}}"#;
const ALPHA_REFERENCE: &str =
    r#"{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha"}"#;
const SERVER_ERROR: &str = r#"{"error":{"message":"embedding backend unavailable","type":"server_error","param":null,"code":null}}"#;

#[derive(Deserialize)]
struct SentBody {
    model: String,
    input: Vec<String>,
}

// the mock provider: every embeddings body in the order it came; 200 answers one vector per text, 400 a context overflow, anything else a server error
struct Upstream {
    inputs: Mutex<Vec<Vec<String>>>,
    status: StatusCode,
}

struct Weather;

impl ServerHandler for Weather {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> {
        // a tool without a description, which the filter names by its name and the expansion sends without a null
        let mut rain = Tool::new("rain", "Chance of rain", JsonObject::new());
        rain.description = None;
        // listed against the order of semantic-router's sync keys, which the startup batch follows
        ready(Ok(ListToolsResult::with_all_items(vec![
            rain,
            Tool::new("history", "Past weather", JsonObject::new()),
            Tool::new("forecast", "Future weather", JsonObject::new()),
        ])))
    }
}

fn routes(upstream: &Arc<Upstream>) -> Router {
    let service: StreamableHttpService<Weather, LocalSessionManager> = StreamableHttpService::new(
        || Ok(Weather),
        Arc::default(),
        StreamableHttpServerConfig::default(),
    );
    let record = Arc::clone(upstream);
    let embeddings = post(move |Json(body): Json<SentBody>| async move {
        assert_eq!(body.model, "text-embedding-3-small");
        let data: Vec<String> = (0_usize..body.input.len())
            .map(|index| {
                format!(r#"{{"object":"embedding","index":{index},"embedding":[1.0,0.5]}}"#)
            })
            .collect();
        record.inputs.lock().unwrap().push(body.input);
        let text = if record.status == StatusCode::OK {
            format!(
                r#"{{"object":"list","model":"text-embedding-3-small","usage":{{"prompt_tokens":1,"total_tokens":1}},"data":[{}]}}"#,
                data.join(",")
            )
        } else if record.status == StatusCode::BAD_REQUEST {
            CONTEXT_ERROR.to_owned()
        } else {
            SERVER_ERROR.to_owned()
        };
        let answer: JsonValue = serde_json::from_str(&text).unwrap();
        (record.status, Json(answer))
    });
    Router::new()
        .nest_service("/mcp", service)
        .route("/v1/embeddings", embeddings)
}

fn config(address: SocketAddr) -> String {
    format!(
        "model_list:\n  - model_name: filter-embed\n    model_info:\n      id: filter-embed-one\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{address}/v1\n      api_key: deployment-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n"
    )
}

fn state_from(source: &str) -> Arc<ServerState> {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    state_for(&loader.load(source).unwrap())
}

fn installed(source: &str) -> Arc<ServerState> {
    let state = state_from(source);
    assert!(install_router(&state, false));
    state
}

async fn register(state: &ServerState, address: SocketAddr) {
    let mut server: MCPServer = serde_json::from_str(
        r#"{"server_id":"alpha","name":"alpha","transport":"http","allow_all_keys":true,"available_on_public_internet":true}"#,
    )
    .unwrap();
    server.fields.url = Some(format!("http://{address}/mcp"));
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *state.shared.mcp_registry.servers.write().await =
        ServerRegistry::new(settings, vec![server], Vec::new());
}

// one server that is both the MCP server alpha and the embedding provider, and a state over it
async fn gateway(
    status: StatusCode,
    build: fn(&str) -> Arc<ServerState>,
) -> (Arc<ServerState>, Arc<Upstream>, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = Arc::new(Upstream {
        inputs: Mutex::default(),
        status,
    });
    let app = routes(&upstream);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let state = build(&config(address));
    register(&state, address).await;
    (state, upstream, tasks)
}

fn filter_config() -> SemanticToolFilterConfig {
    SemanticToolFilterConfig {
        enabled: Some(true),
        embedding_model: Some(String::from("filter-embed")),
        top_k: Some(1_i64),
        similarity_threshold: None,
    }
}

// the lifespan's startup step, which asks the slot's cell for a build before the server starts
async fn ask_for_a_build(state: &ServerState) {
    let slot = &state.shared.semantic_filter;
    let cell: Arc<dyn SemanticFilterRuntime> = Arc::<FilterRuntimeCell>::clone(&slot.runtime);
    start_semantic_filter(Some(&filter_config()), Some(&cell), slot).await;
    assert!(slot.current().is_some());
}

fn admin() -> UserAPIKeyAuth {
    let fields = serde_json::from_str(r#"{"user_role":"proxy_admin"}"#).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn recorded(upstream: &Upstream) -> Vec<Vec<String>> {
    upstream.inputs.lock().unwrap().clone()
}

async fn expanded(state: &ServerState, tool: JsonValue) -> Vec<JsonValue> {
    let cell = &state.shared.semantic_filter.runtime;
    cell.expand_mcp_tools(&[tool], &admin()).await.unwrap()
}

fn tool_names(tools: &[JsonValue]) -> BTreeSet<String> {
    tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap().to_owned())
        .collect()
}

fn names(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

#[tokio::test]
async fn start_builds_the_waiting_index_through_the_router() {
    let (state, upstream, mut tasks) = gateway(StatusCode::OK, installed).await;
    ask_for_a_build(&state).await;
    start(&state).await;
    let hook = state.shared.semantic_filter.current().unwrap();
    assert!(hook.index.is_ready().await);
    let inputs = recorded(&upstream);
    tasks.shutdown().await;
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0], ["test"]);
    let batch = &inputs[1];
    assert_eq!(batch.len(), 3);
    assert_eq!(batch[..2], ["Future weather", "Past weather"]);
    assert!(batch[2].ends_with("rain"), "{batch:?}");
}

// the router calls reach the logging that lists the slot, so the runtime and its encoders hold them weakly; a dropped state frees nothing here, since RouterCalls' managed agents hold the ServerState
#[tokio::test]
async fn start_keeps_no_strong_handle_on_the_router_calls_or_the_area() {
    let (state, _upstream, mut tasks) = gateway(StatusCode::OK, installed).await;
    ask_for_a_build(&state).await;
    let calls = router_calls(&state).unwrap();
    let area = McpState::shared(&state);
    let slot = &state.shared.semantic_filter;
    let before = [
        Arc::strong_count(&calls.single),
        Arc::strong_count(&area),
        Arc::strong_count(slot),
    ];
    start(&state).await;
    let hook = slot.current().unwrap();
    let ready_index = hook.index.is_ready().await;
    let after = [
        Arc::strong_count(&calls.single),
        Arc::strong_count(&area),
        Arc::strong_count(slot),
    ];
    tasks.shutdown().await;
    assert!(ready_index);
    assert_eq!(after, before);
}

#[tokio::test]
async fn a_runtime_whose_server_is_gone_answers_failures() {
    let (state, upstream, mut tasks) = gateway(StatusCode::OK, installed).await;
    let runtime = GatewayFilterRuntime {
        router: Arc::downgrade(&state.shared.router),
        single: Weak::new(),
        upstream: Weak::new(),
        area: Weak::new(),
        tools: McpLlmTools::from_state(&state),
    };
    let settings = filter_config().resolve();
    let built = runtime.build_index(&settings).await;
    let reference: JsonValue = serde_json::from_str(ALPHA_REFERENCE).unwrap();
    let expanded = runtime.expand_mcp_tools(&[reference], &admin()).await;
    let served = runtime.served_mcp_names(names(&["alpha"])).await;
    let routerless = GatewayFilterRuntime {
        router: Weak::new(),
        ..runtime
    };
    let refused = routerless.build_index(&settings).await;
    let inputs = recorded(&upstream);
    tasks.shutdown().await;
    let gone = SemanticFilterError::Failed(String::from("the server state is gone"));
    assert_eq!(built.err(), Some(gone.clone()));
    assert_eq!(expanded.err(), Some(gone));
    assert!(served.is_empty());
    assert_eq!(
        refused.err(),
        Some(SemanticFilterError::Failed(String::from(
            "llm_router is None"
        )))
    );
    assert!(inputs.is_empty());
}

#[tokio::test]
async fn start_leaves_no_hook_when_the_startup_embedding_fails() {
    let (state, upstream, mut tasks) = gateway(StatusCode::INTERNAL_SERVER_ERROR, installed).await;
    ask_for_a_build(&state).await;
    start(&state).await;
    let inputs = recorded(&upstream);
    tasks.shutdown().await;
    assert!(state.shared.semantic_filter.current().is_none());
    assert_eq!(inputs[0], ["test"]);
    let described = inputs.iter().flatten().any(|text| text == "Future weather");
    assert!(!described);
}

#[tokio::test]
async fn context_window_at_build_keeps_the_hook_and_blocks_filtering() {
    let (state, upstream, mut tasks) = gateway(StatusCode::BAD_REQUEST, installed).await;
    ask_for_a_build(&state).await;
    start(&state).await;
    let hook = state.shared.semantic_filter.current().unwrap();
    let tools: [JsonValue; 1] = [serde_json::from_str(
        r#"{"type":"function","name":"alpha-forecast","description":"Future weather"}"#,
    )
    .unwrap()];
    let answer = hook
        .index
        .filter_tool_names("Will it be sunny?", &tools)
        .await;
    let ready_index = hook.index.is_ready().await;
    let inputs = recorded(&upstream);
    tasks.shutdown().await;
    assert!(
        matches!(answer, Err(SemanticFilterError::ContextWindow(_))),
        "{answer:?}"
    );
    assert!(!ready_index);
    assert_eq!(inputs[0], ["test"]);
}

#[tokio::test]
async fn build_without_a_router_fails_and_leaves_no_hook() {
    let (state, upstream, mut tasks) = gateway(StatusCode::OK, state_from).await;
    ask_for_a_build(&state).await;
    start(&state).await;
    let slot = &state.shared.semantic_filter;
    assert!(slot.current().is_none());
    // the cell is ready, so the runtime itself refused the build
    let served = slot.runtime.served_mcp_names(names(&["alpha"])).await;
    assert_eq!(served, names(&["alpha"]));
    let settings = filter_config().resolve();
    let Err(error) = slot.runtime.build_index(&settings).await else {
        panic!("a build without a router answered an index");
    };
    let inputs = recorded(&upstream);
    tasks.shutdown().await;
    assert_eq!(
        error,
        SemanticFilterError::Failed(String::from("llm_router is None"))
    );
    assert!(inputs.is_empty());
}

#[tokio::test]
async fn build_reads_a_router_installed_after_start() {
    let (state, upstream, mut tasks) = gateway(StatusCode::OK, state_from).await;
    start(&state).await;
    assert!(install_router(&state, false));
    let settings: SemanticToolFilterSettings = filter_config().resolve();
    let runtime = &state.shared.semantic_filter.runtime;
    let index = runtime.build_index(&settings).await.unwrap();
    let inputs = recorded(&upstream);
    tasks.shutdown().await;
    assert!(index.is_ready().await);
    assert_eq!(inputs[0], ["test"]);
}

#[tokio::test]
async fn expand_answers_the_reference_servers_tools() {
    let (state, _upstream, mut tasks) = gateway(StatusCode::OK, installed).await;
    start(&state).await;
    let reference: JsonValue = serde_json::from_str(ALPHA_REFERENCE).unwrap();
    let tools = expanded(&state, reference).await;
    tasks.shutdown().await;
    assert_eq!(
        tool_names(&tools),
        names(&["alpha-forecast", "alpha-history", "alpha-rain"])
    );
    assert!(
        tools.iter().all(|tool| tool["type"] == "function"),
        "{tools:?}"
    );
    let null_free = tools.iter().all(|tool| {
        tool.as_object()
            .unwrap()
            .values()
            .all(|field| !field.is_null())
    });
    assert!(null_free, "{tools:?}");
}

#[tokio::test]
async fn expand_keeps_the_references_allowed_tools() {
    let (state, _upstream, mut tasks) = gateway(StatusCode::OK, installed).await;
    start(&state).await;
    let reference: JsonValue = serde_json::from_str(
        r#"{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha","allowed_tools":["forecast"]}"#,
    )
    .unwrap();
    let tools = expanded(&state, reference).await;
    tasks.shutdown().await;
    assert_eq!(tool_names(&tools), names(&["alpha-forecast"]));
}

#[tokio::test]
async fn expand_answers_nothing_without_a_gateway_reference() {
    let (state, _upstream, mut tasks) = gateway(StatusCode::OK, installed).await;
    start(&state).await;
    let foreign: JsonValue = serde_json::from_str(
        r#"{"type":"mcp","server_label":"alpha","server_url":"https://elsewhere.example/sse"}"#,
    )
    .unwrap();
    let tools = expanded(&state, foreign).await;
    tasks.shutdown().await;
    assert!(tools.is_empty());
}

#[tokio::test]
async fn expand_refuses_a_tool_that_does_not_decode() {
    let (state, _upstream, mut tasks) = gateway(StatusCode::OK, installed).await;
    start(&state).await;
    let cell = &state.shared.semantic_filter.runtime;
    let broken: JsonValue = serde_json::from_str(r#"{"type":"mcp","server_url":42}"#).unwrap();
    let answer = cell.expand_mcp_tools(&[broken], &admin()).await;
    tasks.shutdown().await;
    assert!(matches!(answer, Err(SemanticFilterError::Failed(_))));
}

#[tokio::test]
async fn served_names_keep_the_registry_server() {
    let (state, _upstream, mut tasks) = gateway(StatusCode::OK, installed).await;
    start(&state).await;
    let runtime = &state.shared.semantic_filter.runtime;
    let served = runtime.served_mcp_names(names(&["alpha", "missing"])).await;
    tasks.shutdown().await;
    assert_eq!(served, names(&["alpha"]));
}
