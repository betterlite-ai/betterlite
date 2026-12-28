#![cfg(test)]
use crate::{
    app::start,
    server::{application, chat_setup::chat_executor, shared_state::shared},
    state::{ServerState, logging_wiring},
};
use axum::{
    Json, Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
    response::{IntoResponse as _, Response},
    routing::post,
};
use betterlite_config::{loader::ConfigLoader, sections::settings::JsonValue};
use rand::{SeedableRng as _, rngs::StdRng};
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
use serde_json::json;
use std::{
    collections::BTreeMap,
    future::{Future, ready},
    sync::{Arc, Mutex},
};
use tokio::{net::TcpListener, task::JoinSet};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

#[derive(Default)]
struct Record {
    actions: Mutex<Vec<&'static str>>,
    requests: Mutex<Vec<JsonValue>>,
    fail: bool,
}
struct Echo(Arc<Record>);
impl ServerHandler for Echo {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
    }
    fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<ListToolsResult, ErrorData>> {
        self.0.actions.lock().unwrap().push("list");
        let mut schema = JsonObject::new();
        schema.insert("type".to_owned(), json!("object"));
        ready(Ok(ListToolsResult::with_all_items(vec![Tool::new(
            "echo",
            "Say hello",
            schema,
        )])))
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        assert_eq!(request.name, "echo");
        self.0.actions.lock().unwrap().push("call");
        if self.0.fail {
            return Err(ErrorData::internal_error("tool unavailable", None));
        }
        Ok(CallToolResponse::from(CallToolResult::success(vec![
            ContentBlock::text("orchid"),
        ])))
    }
}
fn chat_reply(first: bool, stream: bool) -> Response {
    let mut message = json!({"role":"assistant","content":"finished"});
    let mut reason = "stop";
    if first {
        message = json!({"role":"assistant","tool_calls":[{"id":"call_1","type":"function","function":{"name":"alpha-echo","arguments":"{}"}}]});
        reason = "tool_calls";
    }
    let mut data = json!({"id":"chatcmpl-model","created":1700000000,"model":"gpt-4o","object":"chat.completion","choices":[{"index":0,"message":message,"finish_reason":reason}]});
    if stream {
        if first {
            message["tool_calls"][0]["index"] = json!(0);
        }
        data["object"] = json!("chat.completion.chunk");
        data["choices"] = json!([{"index":0,"delta":message,"finish_reason":null}]);
        let mut end = data.clone();
        end["choices"] = json!([{"index":0,"delta":{},"finish_reason":reason}]);
        sse(&[data, end])
    } else {
        Json(data).into_response()
    }
}
fn sse(events: &[JsonValue]) -> Response {
    let mut body = String::new();
    for event in events {
        body.push_str(&format!("data: {event}\n\n"));
    }
    body.push_str("data: [DONE]\n\n");
    ([("content-type", "text/event-stream")], body).into_response()
}
fn responses_reply(first: bool, stream: bool) -> Response {
    let item = if first {
        json!({"id":"fc_1","type":"function_call","status":"completed","call_id":"call_1","name":"alpha-echo","arguments":"{}"})
    } else {
        json!({"id":"msg_1","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"finished","annotations":[]}]})
    };
    let data = json!({"id":"resp_one","object":"response","created_at":1700000000,"model":"gpt-4o","status":"completed","output":[item],"parallel_tool_calls":true,"tool_choice":"auto","tools":[],"usage":{"input_tokens":2,"output_tokens":1,"total_tokens":3}});
    if stream {
        let mut start = data.clone();
        start["output"] = json!([]);
        start["status"] = json!("in_progress");
        sse(&[
            json!({"type":"response.created","response":start,"sequence_number":0}),
            json!({"type":"response.output_item.added","output_index":0,"item":item,"sequence_number":1}),
            json!({"type":"response.output_item.done","output_index":0,"item":item,"sequence_number":2}),
            json!({"type":"response.completed","response":data,"sequence_number":3}),
        ])
    } else {
        Json(data).into_response()
    }
}

async fn boot(record: &Arc<Record>, tasks: &mut JoinSet<()>) -> (Router, Arc<ServerState>) {
    let echo = Arc::clone(record);
    let service: StreamableHttpService<Echo, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(Echo(Arc::clone(&echo))),
        Arc::default(),
        StreamableHttpServerConfig::default(),
    );
    let capture = Arc::clone(record);
    let model = post(move |Json(body): Json<JsonValue>| async move {
        capture.actions.lock().unwrap().push("model");
        let mut requests = capture.requests.lock().unwrap();
        let first = requests.is_empty();
        let stream = body["stream"] == true;
        let chat = body.get("messages").is_some();
        requests.push(body);
        if chat {
            chat_reply(first, stream)
        } else {
            responses_reply(first, stream)
        }
    });
    let upstream = Router::new()
        .nest_service("/mcp", service)
        .route("/chat/completions", model.clone())
        .route("/responses", model);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tasks.spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });
    let config=ConfigLoader{lookup:BTreeMap::<String,String>::new()}.load(&format!("model_list:\n  - model_name: mcp-model\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{addr}', api_key: sk-provider}}\ngeneral_settings:\n  master_key: sk-master\n")).unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let values = shared(
        Arc::clone(&chat.model_cost),
        chat.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    let servers = json!({"alpha":{"server_id":"alpha","transport":"http","url":format!("http://{addr}/mcp"),"available_on_public_internet":true}});
    values
        .mcp_registry
        .load_servers_from_config(&servers, None)
        .await
        .unwrap();
    let (app, state) = application(&config, chat, Arc::new(values), &TaskTracker::new())
        .await
        .unwrap();
    start(&state).await.unwrap();
    (app, state)
}

async fn exchange(path: &str, stream: bool, record: &Arc<Record>) -> String {
    let mut tasks = JoinSet::new();
    let (app, state) = boot(record, &mut tasks).await;
    let mut data = json!({"model":"mcp-model","stream":stream,"tools":[{"type":"mcp","server_label":"alpha","server_url":"litellm_proxy/mcp/alpha","require_approval":"never"}]});
    if path.ends_with("responses") {
        data["input"] = json!("go");
    } else {
        data["messages"] = json!([{"role":"user","content":"go"}]);
    }
    let request = Request::post(path)
        .header("authorization", "Bearer sk-master")
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = String::from_utf8(
        to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    logging_wiring::Slot::wiring(&state)
        .unwrap()
        .pipeline
        .stop()
        .await;
    tasks.shutdown().await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let requests = record.requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "{body}");
    assert!(
        requests.first().unwrap()["tools"]
            .to_string()
            .contains("alpha-echo")
    );
    let follow = requests.last().unwrap().to_string();
    assert!(!follow.contains("_skip_mcp_handler"));
    let expected = if record.fail {
        "Error executing tool:"
    } else {
        "orchid"
    };
    assert!(follow.contains(expected), "{follow}");
    body
}

#[tokio::test]
async fn chat_auto_executes() {
    let record = Arc::default();
    let body = exchange("/v1/chat/completions", false, &record).await;
    assert!(body.contains("finished") && body.contains("mcp_call_results"));
    assert_eq!(
        *record.actions.lock().unwrap(),
        ["list", "model", "call", "model"]
    );
}

#[tokio::test]
async fn chat_auto_streams() {
    let record = Arc::default();
    let body = exchange("/v1/chat/completions", true, &record).await;
    assert!(body.contains("mcp_tool_calls") && body.contains("mcp_list_tools"));
    assert!(body.contains("finished") && body.contains("[DONE]"));
    assert_eq!(
        *record.actions.lock().unwrap(),
        ["list", "model", "call", "model"]
    );
}

#[tokio::test]
async fn responses_dispatch_reaches_tool() {
    let record = Arc::default();
    let body = exchange("/v1/responses", false, &record).await;
    assert!(body.contains("finished"));
    assert_eq!(
        *record.actions.lock().unwrap(),
        ["list", "model", "call", "model", "list"]
    );
}
#[tokio::test]
async fn responses_dispatch_streams() {
    let record = Arc::default();
    let body = exchange("/responses", true, &record).await;
    assert!(
        body.contains("response.completed") && body.contains("finished"),
        "{body}"
    );
    assert!(
        record
            .actions
            .lock()
            .unwrap()
            .starts_with(&["list", "model", "call", "model"])
    );
}
#[tokio::test]
async fn chat_tool_failure() {
    let mut value = Record::default();
    value.fail = true;
    let record = Arc::new(value);
    let body = exchange("/v1/chat/completions", false, &record).await;
    assert!(body.contains("finished"));
    assert_eq!(
        *record.actions.lock().unwrap(),
        ["list", "model", "call", "model"]
    );
}
