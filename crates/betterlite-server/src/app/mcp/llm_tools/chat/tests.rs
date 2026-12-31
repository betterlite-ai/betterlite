#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{Request, StatusCode},
    response::IntoResponse as _,
    routing::post,
};
use betterlite_config::loader::ConfigLoader;

use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_error::envelope::WireField;
use betterlite_http::error::{FailureMapping, HttpError, StreamReadError};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::stream::SseParser;
use http::HeaderMap;
use rmcp::{
    RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ErrorData,
        JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
        Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use rstest::rstest;
use tokio::{net::TcpListener, task::JoinSet, task::yield_now, time::timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::app::start;
use crate::routes::chat::call_hooks::tests::json;
use crate::routes::tests::executor_and_shared;
use crate::server::{application, error::STREAM_FAILURE_MESSAGE};
use crate::state::logging_wiring;

use super::{
    CallMode, ChatError, ChatMcpError, IndexMap, InitialCall, JsonValue, Plan, TransportError,
    encode_chunk,
};

#[test]
fn empty_listing_frame() {
    let context = CallContext::start(CallInputs {
        now: || UNIX_EPOCH,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    });
    let plan = Plan {
        initial: InitialCall {
            model: "mcp-model".to_owned(),
            messages: Vec::new(),
            tools: None,
            stream: true,
            skip_mcp_handler: true,
            mock_tool_calls: None,
            parameters: IndexMap::new(),
        },
        request: serde_json::from_str("{}").unwrap(),
        follow_up: None,
        mode: CallMode::Metadata,
        openai_tools: Vec::new(),
        discovery: None,
        call_state: *context.view().state,
        diagnostics: Vec::new(),
    };
    let chunk = serde_json::from_str(
        r#"{"hidden_params":{"private":true},"choices":[{"finish_reason":"stop","delta":{"provider_specific_fields":{"existing":true}}}]}"#,
    )
    .unwrap();
    let bytes = encode_chunk(&plan, chunk).unwrap();
    let frame = str::from_utf8(&bytes).unwrap();
    let data = frame.strip_prefix("data: ").unwrap();
    let payload: JsonValue = serde_json::from_str(data.strip_suffix("\n\n").unwrap()).unwrap();
    assert!(payload.get("hidden_params").is_none());
    assert!(payload.get("provider_specific_fields").is_none());
    let metadata = &payload["choices"][0]["delta"]["provider_specific_fields"];
    assert_eq!(metadata["existing"].as_bool(), Some(true));
    assert!(metadata.get("mcp_list_tools").is_none());
}

#[rstest]
#[case::throttled(429, r#""quota""#)]
#[case::bad_request(400, "429")]
fn follow_up_provider_fields(#[case] status: u16, #[case] code: &str) {
    let body = format!(
        r#"{{"error":{{"code":{code},"message":"private refusal","param":"model","type":"requests","extra":"secret"}}}}"#
    );
    let response = UpstreamResponse {
        status,
        body: body.into_bytes(),
        headers: HeaderMap::new(),
    };
    let failed = ChatMcpError::Completion(ChatError::Provider {
        response: Box::new(response),
    });
    let read = StreamReadError::from(failed);
    assert!(!read.to_string().contains("private"));
    let StreamReadError::Provider(cause) = read else {
        panic!("expected provider answer");
    };
    assert_eq!(cause.status, Some(status));
    assert_eq!(cause.error_type, WireField::Text("requests".to_owned()));
    assert_eq!(cause.param, WireField::Text("model".to_owned()));
    assert_eq!(cause.message, "private refusal");
    assert_eq!(cause.mapping, FailureMapping::Raw);
}

#[test]
fn follow_up_read_errors() {
    let broken = ChatError::Http {
        source: TransportError::BodyTooLarge { limit: 87 },
    };
    let read = StreamReadError::from(ChatMcpError::Completion(broken));
    assert!(matches!(
        read,
        StreamReadError::Connection(TransportError::BodyTooLarge { limit: 87 })
    ));
    let late = StreamReadError::from(ChatMcpError::Completion(ChatError::Timeout));
    assert!(matches!(
        late,
        StreamReadError::Transport(HttpError::Timeout)
    ));
    let json = serde_json::from_slice::<bool>(b"").unwrap_err();
    let local = StreamReadError::from(ChatMcpError::Record(json));
    assert!(matches!(local, StreamReadError::Encode(source) if source.is_eof()));
    let missing = StreamReadError::from(ChatMcpError::Completion(ChatError::MissingApiKey));
    assert!(
        matches!(missing, StreamReadError::Local(source) if source.get_ref().unwrap().is::<ChatMcpError>())
    );
}

struct Lookup;

impl ServerHandler for Lookup {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let input = JsonObject::from_iter([("type".to_owned(), json!("object"))]);
        let lookup = Tool::new("lookup", "Look up a value", input);
        Ok(ListToolsResult::with_all_items(vec![lookup]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        assert_eq!(request.name, "lookup");
        let result = CallToolResult::success(vec![ContentBlock::text("lookup-result")]);
        Ok(CallToolResponse::from(result))
    }
}

// Only a real continuation with the tool's result gets the refusal.
fn refusing_upstream(status: StatusCode, refusal: &'static str) -> Router {
    let tools: StreamableHttpService<Lookup, LocalSessionManager> = StreamableHttpService::new(
        || Ok(Lookup),
        Arc::default(),
        StreamableHttpServerConfig::default(),
    );
    let model = post(move |body: String| async move {
        if body.contains("lookup-result") {
            return (status, [("content-type", "application/json")], refusal).into_response();
        }
        assert!(body.contains("alpha-lookup"), "{body}");
        let delta = json!({
            "id":"chatcmpl-lookup","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o",
            "choices":[{"index":0,"finish_reason":null,"delta":{"role":"assistant","content":"before",
                "tool_calls":[{"id":"call_id","index":0,"type":"function","function":{"name":"alpha-lookup","arguments":"{}"}}]}}]
        });
        let finish = json!({
            "id":"chatcmpl-lookup","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o",
            "choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]
        });
        let stream = format!("data: {delta}\n\ndata: {finish}\n\ndata: [DONE]\n\n");
        ([("content-type", "text/event-stream")], stream).into_response()
    });
    Router::new()
        .nest_service("/mcp", tools)
        .route("/chat/completions", model)
}

async fn mcp_stream(address: SocketAddr) -> Bytes {
    let source = format!(
        "model_list:\n  - model_name: lookup\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{address}', api_key: sk-provider}}\ngeneral_settings: {{master_key: sk-master}}\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&source)
    .unwrap();
    let (executor, shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let mut servers = json!({"alpha":{"server_id":"alpha","transport":"http","available_on_public_internet":true,"allow_all_keys":false}});
    servers["alpha"]["url"] = JsonValue::from(format!("http://{address}/mcp"));
    let registry = &shared.mcp_registry;
    registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    while !registry.parts.tasks.is_empty() {
        yield_now().await;
    }
    let (app, state) = application(&config, executor, Arc::new(shared), &TaskTracker::new())
        .await
        .unwrap();
    start(&state).await.unwrap();
    let response = app.oneshot(mcp_request()).await.unwrap();
    let (head, stream) = response.into_parts();
    let body = to_bytes(stream, 0x0010_0000).await.unwrap();
    let wiring = logging_wiring::Slot::wiring(&state).unwrap();
    wiring.pipeline.stop().await;
    assert_eq!(head.status, StatusCode::OK, "{body:?}");
    assert!(
        head.headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    body
}

fn mcp_request() -> Request<Body> {
    let body = json!({
        "model":"lookup","stream":true,"messages":[{"role":"user","content":"go"}],
        "tools":[{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha","require_approval":"never"}]
    });
    Request::post("/v1/chat/completions")
        .header("authorization", "Bearer sk-master")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

#[rstest]
#[case::rate_limit(
    StatusCode::TOO_MANY_REQUESTS,
    r#"{"error":{"message":"refused","type":"requests","param":"model"}}"#,
    r#""type":"throttling_error","param":"model","code":"429""#
)]
#[case::bad_request(
    StatusCode::BAD_REQUEST,
    r#"{"error":{"message":"refused","type":"invalid_request_error","param":"messages"}}"#,
    r#""type":"invalid_request_error","param":"messages","code":"400""#
)]
#[case::routing(
    StatusCode::BAD_REQUEST,
    r#"{"error":"No healthy deployment available"}"#,
    r#""type":null,"param":null,"code":"429""#
)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streaming_follow_up_refusal(
    #[case] status: StatusCode,
    #[case] refusal: &'static str,
    #[case] fields: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let upstream = refusing_upstream(status, refusal);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let body = timeout(Duration::from_secs(30), mcp_stream(address))
        .await
        .unwrap();
    tasks.shutdown().await;
    let mut parser = SseParser::default();
    let events = parser.push(&body).unwrap();
    assert!(parser.finish().is_empty(), "{body:?}");
    let [first, last] = events.as_slice() else {
        panic!("expected exactly a delta and an error, got {events:?}");
    };
    let initial: JsonValue = serde_json::from_slice(first).unwrap();
    assert_eq!(initial["choices"][0]["delta"]["content"], "before");
    let expected = format!(r#"{{"error":{{"message":"{STREAM_FAILURE_MESSAGE}",{fields}}}}}"#);
    let terminal: JsonValue = serde_json::from_slice(last).unwrap();
    assert_eq!(
        terminal,
        serde_json::from_str::<JsonValue>(&expected).unwrap()
    );
}
