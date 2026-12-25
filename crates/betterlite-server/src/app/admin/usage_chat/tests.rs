#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::pending;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::routing::post;
use axum::serve as serve_http;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_core::operation::chat::ChatCall as _;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as ProviderRequest;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::ports::{IdSource as _, WrapperClock as _};
use betterlite_sdk::completion_call::ports::Sleeper as _;
use betterlite_sdk::completion_request::call::PreparedTimeout;
use betterlite_sdk::completion_request::ports::{
    CompletionTimeout as _, PromptManagement as _, TimeoutRequest,
};
use betterlite_server_ops::policy_catalog_routes::sdk::ports::{Deadline, Runtime};
use chrono::Local;
use futures_util::{StreamExt as _, TryStreamExt as _};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{Instant as TokioInstant, timeout};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::chat_state;
use super::stream::LiveChat;
use crate::auth::auth_key_lookup::tests::caller_through_key_stage;
use crate::routes::tests::router;
use crate::routes::tests::{empty_config, state_for};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::usage_ai_chat::constants::{DEFAULT_CHAT_MODEL, USAGE_AI_TEMPERATURE};
use crate::usage_ai_chat::error::UsageChatError;
use crate::usage_ai_chat::messages::ChatMessage;
use crate::usage_ai_chat::model::{ModelRequest, ModelToolCall, UsageChatModel as _};
use crate::usage_ai_chat::source::UsageDataSource as _;
use crate::usage_ai_chat::tools::tools_for_role;
use crate::usage_ai_chat_route::state::UsageChatFactory as _;

const PATH: &str = "/usage/ai/chat";
const MASTER: &str =
    "general_settings:\n  master_key: oracle-master\n  disable_budget_reservation: true\n";
const DEPLOYMENT: &str = "
model_list:
  - model_name: gpt-4o-mini
    model_info:
      id: gpt-4o-mini
    litellm_params:
      model: openai/gpt-4o-mini
      api_base: http://127.0.0.1:1/v1
      api_key: deployment-key
      mock_response: configured
";

fn server(base: String, db: Option<Arc<PostgresStore>>) -> Arc<ServerState> {
    let environment = BTreeMap::from([
        ("OPENAI_BASE_URL".to_owned(), base),
        ("OPENAI_API_KEY".to_owned(), "fixture-key".to_owned()),
    ]);
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&format!("{MASTER}{DEPLOYMENT}"))
    .unwrap();
    let executor = chat_executor(&config, &environment, StdRng::seed_from_u64(5)).unwrap();
    let mut memory = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        environment,
    )
    .unwrap();
    memory.db = db;
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(memory),
    ))
}

#[rstest]
#[case::missing_key(None, StatusCode::UNAUTHORIZED)]
#[case::master(Some("Bearer oracle-master"), StatusCode::UNPROCESSABLE_ENTITY)]
#[tokio::test]
async fn oneshot_auth_before_body(#[case] key: Option<&str>, #[case] status: StatusCode) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(MASTER)
    .unwrap();
    let application = router(state_for(&config), Router::new(), Router::new());
    let mut request = Request::post(PATH).header(header::CONTENT_TYPE, "application/json");
    if let Some(value) = key {
        request = request.header(header::AUTHORIZATION, value);
    }
    let response = application
        .oneshot(request.body(Body::from("{}")).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), status);
}

#[rstest]
#[case::number("2", Some(PingSetting::Seconds(2.0)))]
#[case::text("\"1.5\"", Some(PingSetting::Text("1.5".to_owned())))]
#[case::null("null", None)]
#[tokio::test]
async fn usage_parts_raw_interval(#[case] value: &str, #[case] expected: Option<PingSetting>) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "litellm_settings:\n  sse_keepalive_ping_interval_seconds: {value}\n"
    ))
    .unwrap();
    let state = chat_state(&state_for(&config));
    assert_eq!(state.ping_interval, expected);
}

#[tokio::test]
async fn usage_parts_no_database() {
    let state = chat_state(&state_for(&empty_config()));
    assert!(state.ping_interval.is_none());
    let parts = state.factory.parts();
    let before = Local::now().date_naive();
    let today = (parts.clock)();
    assert!((before..=Local::now().date_naive()).contains(&today));
    assert!(parts.data.repository.is_none());
    assert!(matches!(
        parts.data.global("2025-01-01", "2025-01-02", None).await,
        Err(UsageChatError::DatabaseNotConnected)
    ));
}

#[tokio::test]
async fn usage_parts_with_database() {
    let store = Arc::new(PostgresStore { pool: None });
    let state = server("http://127.0.0.1:1/v1".to_owned(), Some(Arc::clone(&store)));
    let mounted = chat_state(&state);
    assert!(Arc::ptr_eq(
        &mounted.factory.database.as_ref().unwrap().writer,
        &store
    ));
    let parts = mounted.factory.parts();
    assert!(parts.data.repository.is_some());
    let result = parts.data.global("2025-01-01", "2025-01-02", None).await;
    assert!(!matches!(result, Err(UsageChatError::DatabaseNotConnected)));
}

#[tokio::test]
async fn oneshot_direct_completion() {
    let body = r#"{"id":"answer","model":"gpt-4o-mini","created":1,"object":"chat.completion",
        "choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}]}"#;
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let state = server(format!("http://{}/v1", upstream.address), None);
    let app = router(state, Router::new(), Router::new());
    let request = Request::post(PATH)
        .header(header::AUTHORIZATION, "Bearer oracle-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream; charset=utf-8"
    );
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let events = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(events.contains("Hello"), "{events}");
    assert!(events.contains("done"));
    let fields = provider_fields(&upstream.finish().unwrap());
    assert_eq!(
        fields["tools"],
        serde_json::from_value::<Json>(serde_json::to_value(tools_for_role(true)).unwrap())
            .unwrap()
    );
}

fn provider_fields(sent: &ProviderRequest) -> RequestMap {
    assert!(
        sent.head
            .to_lowercase()
            .contains("authorization: bearer fixture-key")
    );
    let fields: RequestMap = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(fields["model"], Json::Text(DEFAULT_CHAT_MODEL.to_owned()));
    assert_eq!(
        fields["temperature"],
        serde_json::from_str::<Json>("0.2").unwrap()
    );
    fields
}

const WITH_TOOLS: &str = r#"{"id":"answer","model":"gpt-4o-mini","created":1,"object":"chat.completion",
    "choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[
    {"id":"tc1","type":"function","function":{"name":"get_usage_data","arguments":"{}"}},
    {"id":"tc2","type":"function","function":{"name":"get_tag_usage_data","arguments":"{}"}}]},
    "finish_reason":"tool_calls"},{"index":1,"message":{"role":"assistant","content":"ignored"},"finish_reason":"stop"}]}"#;

fn tool_calls() -> Vec<ModelToolCall> {
    vec![
        ModelToolCall {
            id: "tc1".to_owned(),
            name: "get_usage_data".to_owned(),
            arguments: "{}".to_owned(),
        },
        ModelToolCall {
            id: "tc2".to_owned(),
            name: "get_tag_usage_data".to_owned(),
            arguments: "{}".to_owned(),
        },
    ]
}

#[tokio::test]
async fn usage_parts_tool_calls() {
    let upstream = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            WITH_TOOLS,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let state = server(format!("http://{}/v1", upstream.address), None);
    let parts = chat_state(&state).factory.parts();
    let tools = tools_for_role(false);
    let request = ModelRequest {
        model: "openai/gpt-4o-mini",
        messages: &[ChatMessage::User {
            content: "usage".to_owned(),
        }],
        tools: Some(&tools),
        temperature: USAGE_AI_TEMPERATURE,
    };
    let answer = Box::pin(parts.model.complete(&request)).await.unwrap();
    assert_eq!(answer.content, None);
    assert_eq!(answer.tool_calls, tool_calls());
    let sent = upstream.finish().unwrap();
    assert!(sent.line.starts_with("POST /v1/chat/completions "));
    let fields: RequestMap = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(
        fields["tools"],
        serde_json::from_value::<Json>(serde_json::to_value(tools).unwrap()).unwrap()
    );
}

const DELTAS: &str = concat!(
    "data:  \n\n",
    "data: {\"id\":\"a\",\"created\":1,\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"\"}}]}\n\n",
    "data: {\"id\":\"a\",\"created\":1,\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\"}}]}\n\n",
    "data: {\"id\":\"a\",\"created\":1,\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"first\"}},{\"index\":1,\"delta\":{\"content\":\"ignored\"}}]}\n\n",
    "data: {\"id\":\"a\",\"created\":1,\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"provider_specific_fields\":{\"trace\":\"private\"},\"content\":\" from Vertex\"}}]}\n\n",
    "data: {\"id\":\"a\",\"created\":1,\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\" second\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

#[tokio::test]
async fn usage_parts_final_stream() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], DELTAS),
        Duration::ZERO,
    )
    .unwrap();
    let state = server(format!("http://{}/v1", upstream.address), None);
    let parts = chat_state(&state).factory.parts();
    let request = ModelRequest {
        model: DEFAULT_CHAT_MODEL,
        messages: &history(),
        tools: None,
        temperature: USAGE_AI_TEMPERATURE,
    };
    let stream = Box::pin(parts.model.stream(&request)).await.unwrap();
    let chunks = stream.try_collect::<Vec<_>>().await.unwrap();
    assert_eq!(chunks, ["first", " from Vertex", " second"]);
    let fields = provider_fields(&upstream.finish().unwrap());
    assert_eq!(fields["stream"], Json::Bool(true));
    assert!(!fields.contains_key("tools"));
    let messages: Vec<RequestMap> =
        serde_json::from_value(serde_json::to_value(&fields["messages"]).unwrap()).unwrap();
    assert_eq!(messages[0]["role"], Json::Text("system".to_owned()));
    assert_eq!(messages[1]["content"], Json::Text("usage".to_owned()));
    assert_eq!(messages[2]["role"], Json::Text("assistant".to_owned()));
    assert_eq!(messages[3]["tool_calls"], serde_json::from_str::<Json>(r#"[{"type":"function","id":"tc1","function":{"name":"get_usage_data","arguments":"{}"}},{"type":"function","id":"tc2","function":{"name":"get_tag_usage_data","arguments":"{}"}}]"#).unwrap());
    assert_eq!(messages[4]["tool_call_id"], Json::Text("tc1".to_owned()));
    assert_eq!(messages[5]["content"], Json::Text("two".to_owned()));
}

fn history() -> [ChatMessage; 6] {
    [
        ChatMessage::System {
            content: "system".to_owned(),
        },
        ChatMessage::User {
            content: "usage".to_owned(),
        },
        ChatMessage::Assistant {
            content: "ok".to_owned(),
        },
        ChatMessage::AssistantToolCalls {
            content: None,
            tool_calls: tool_calls(),
        },
        ChatMessage::Tool {
            tool_call_id: "tc1".to_owned(),
            content: "one".to_owned(),
        },
        ChatMessage::Tool {
            tool_call_id: "tc2".to_owned(),
            content: "two".to_owned(),
        },
    ]
}

#[tokio::test]
async fn oneshot_service_account() {
    let state = state_for(&empty_config());
    let app = router(state, Router::new(), Router::new());
    let request = Request::post(PATH)
        .extension(caller_through_key_stage("{}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"messages":[]}"#))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert!(
        String::from_utf8(bytes.to_vec())
            .unwrap()
            .contains("Service-account keys")
    );
}

#[tokio::test]
async fn usage_parts_stream_control() {
    let parts = chat_state(&state_for(&empty_config())).factory.parts();
    let client = parts.model.client.unwrap();
    let (output, _input) = mpsc::channel(1);
    let calls = LiveChat {
        inner: Arc::clone(&client.calls),
        output,
    };
    let request = serde_json::from_str(
        r#"{"model":"gpt-4o-mini","messages":[],"stream":true,"stream_chunk_size":4}"#,
    )
    .unwrap();
    assert_eq!(calls.prepare(&request).unwrap().stream_chunk_size, Some(4));
}

#[tokio::test]
async fn usage_parts_yields_before_eof() {
    let provider = Router::new().route("/v1/chat/completions", post(|| async {
        let body = async_stream::stream! {
            yield Ok::<_, Infallible>("data: {\"id\":\"a\",\"created\":1,\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"live\"}}]}\n\n");
            pending::<()>().await;
        };
        ([(header::CONTENT_TYPE, "text/event-stream")], Body::from_stream(body))
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let state = server(
        format!("http://{}/v1", listener.local_addr().unwrap()),
        None,
    );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        serve_http(listener, provider).await.unwrap();
    });
    let parts = chat_state(&state).factory.parts();
    let request = ModelRequest {
        model: DEFAULT_CHAT_MODEL,
        messages: &history(),
        tools: None,
        temperature: USAGE_AI_TEMPERATURE,
    };
    let first = async {
        let mut answer = Box::pin(parts.model.stream(&request).await.unwrap());
        answer.next().await.unwrap().unwrap()
    };
    assert_eq!(
        timeout(Duration::from_secs(10), first).await.unwrap(),
        "live"
    );
    tasks.shutdown().await;
}

#[rstest]
#[case::error_only("data: {\"error\":{\"message\":\"fixture-key\"}}\n\n")]
#[case::error_with_text(
    "data: {\"error\":{\"message\":\"fixture-key\"},\"choices\":[{\"delta\":{\"content\":\"discard\"}}]}\n\n"
)]
#[tokio::test]
async fn usage_parts_stream_failure(#[case] event: &str) {
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], event),
        Duration::ZERO,
    )
    .unwrap();
    let state = server(format!("http://{}/v1", upstream.address), None);
    let parts = chat_state(&state).factory.parts();
    let request = ModelRequest {
        model: DEFAULT_CHAT_MODEL,
        messages: &history(),
        tools: None,
        temperature: USAGE_AI_TEMPERATURE,
    };
    let stream = parts.model.stream(&request).await.unwrap();
    let error = stream.try_collect::<Vec<_>>().await.unwrap_err();
    assert!(!error.to_string().contains("fixture-key"));
    upstream.finish().unwrap();
}

#[tokio::test(start_paused = true)]
async fn usage_parts_sdk_ports() {
    let runtime = Runtime {
        start: Instant::now().checked_sub(Duration::from_secs(2)).unwrap(),
    };
    let before = Local::now();
    assert!(runtime.now() >= before);
    assert!(runtime.monotonic() >= Duration::from_secs(2));
    Uuid::parse_str(&runtime.next_call_id()).unwrap();
    assert_ne!(runtime.next_call_id(), runtime.next_call_id());
    let start = TokioInstant::now();
    runtime.sleep(Duration::from_secs(2)).await;
    assert_eq!(start.elapsed(), Duration::from_secs(2));
    assert!(!runtime.should_run(None, &RequestMap::new(), None));
    let deadline = Deadline(Duration::from_millis(1500));
    let request = TimeoutRequest {
        model_timeout: None,
        timeout: None,
        request_timeout: None,
        configured_request_timeout: None,
        custom_llm_provider: "openai",
    };
    assert_eq!(
        deadline.resolve(&request).unwrap(),
        PreparedTimeout::Seconds(1.5)
    );
}
