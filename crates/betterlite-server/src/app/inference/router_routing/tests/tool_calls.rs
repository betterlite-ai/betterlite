use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use crate::api::responses_routes::handler::request_tool_calls;
use crate::api::vector_management_read::caller::CallerView;
use crate::auth::auth_identity::AuthContext;
use crate::state::ServerState;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::responses_tool_results::{
    records::ResultMessage, tool_output::tool_call_output_messages,
};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use tower::ServiceExt as _;

use crate::app::inference::router_completion::tests::install_router;
use crate::auth_context::testing::caller_through_key_stage;
use crate::routes::tests::{router, state_for};

const JSON_TYPE: [(&str, &str); 1] = [("content-type", "application/json")];

const CHAT_TOOL: &str = r#"{"id":"chat_tool","object":"chat.completion","created":1741476542,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#;

const CHAT_PLAIN: &str = r#"{"id":"chat_ok","object":"chat.completion","created":1741476542,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#;

const FAILURE: &str = r#"{"error":{"message":"boom","type":"server_error"}}"#;

const CREATE: &str = r#"{"model":"gpt-4o","input":"hello","use_chat_completions_api":true,"tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}]}"#;

const ALICE: &str = r#"{"api_key":"sk-first-key","user_id":"user-a"}"#;
const BOB: &str = r#"{"api_key":"sk-second-key","user_id":"user-b"}"#;

fn config_for(upstream: SocketAddr) -> Config {
    let yaml = format!(
        "general_settings: {{master_key: sk-test-master}}\nmodel_list:\n  - model_name: gpt-4o\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{upstream}/v1', api_key: sk-provider}}\nrouter_settings: {{retry_after: 0, num_retries: 1}}\n"
    );
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .unwrap()
}

// Interactions wraps content in user messages. Replay a Responses tool result against
// the same caller view the real chat adapter wrote when it handled the create.
struct RecordingAdapter {
    caller: AuthContext,
    recovered: Vec<String>,
}

impl RecordingAdapter {
    fn new(fields: &str) -> Self {
        Self {
            caller: caller_through_key_stage(fields),
            recovered: Vec::new(),
        }
    }

    fn replay(&mut self, state: &ServerState, id: &str) {
        let view = CallerView::from_principal(&self.caller.principal).unwrap();
        let cache = request_tool_calls(state, Some(&view.key));
        let result = IndexMap::from([
            ("call_id".to_owned(), Json::Text(id.to_owned())),
            ("output".to_owned(), Json::Text("x".to_owned())),
        ]);
        let messages = tool_call_output_messages(&result, &cache).unwrap();
        if let Some(ResultMessage::CachedCall(assistant)) = messages.first() {
            self.recovered
                .push(assistant.tool_calls[0].function.name.clone());
        }
    }

    async fn create(&self, app: &Router) -> HeaderMap {
        let request = Request::post("/v1beta/interactions")
            .header("content-type", "application/json")
            .extension(self.caller.clone())
            .body(Body::from(CREATE))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-litellm-model-name"], "openai/gpt-4o");
        response.into_parts().0.headers
    }
}

#[tokio::test]
async fn interaction_bridge_recovers_the_callers_tool_call_after_a_retry() {
    let after_retry = CHAT_TOOL
        .replace("call_1", "call_2")
        .replace("lookup", "search");
    let upstream = serve_each(vec![
        reply("200 OK", &JSON_TYPE, CHAT_TOOL),
        reply("500 Internal Server Error", &JSON_TYPE, FAILURE),
        reply("200 OK", &JSON_TYPE, &after_retry),
        reply("200 OK", &JSON_TYPE, CHAT_PLAIN),
    ])
    .unwrap();
    let state = state_for(&config_for(upstream.address));
    assert!(install_router(&state, false));
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let mut alice = RecordingAdapter::new(ALICE);
    let mut bob = RecordingAdapter::new(BOB);

    alice.create(&app).await;
    let headers = alice.create(&app).await;
    assert_eq!(headers["x-litellm-attempted-retries"], "1");
    alice.replay(&state, "call_1");
    alice.replay(&state, "call_2");
    bob.create(&app).await;
    bob.replay(&state, "call_1");
    bob.replay(&state, "call_2");
    assert_eq!(alice.recovered, ["lookup", "search"]);
    assert!(bob.recovered.is_empty());
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.len(), 4);
    assert!(
        sent.iter()
            .all(|call| call.line == "POST /v1/chat/completions HTTP/1.1")
    );
}

#[tokio::test]
async fn interaction_bridge_isolates_the_same_tool_id_for_two_callers() {
    let other_tool = CHAT_TOOL.replace("lookup", "search");
    let upstream = serve_each(vec![
        reply("200 OK", &JSON_TYPE, CHAT_TOOL),
        reply("200 OK", &JSON_TYPE, &other_tool),
    ])
    .unwrap();
    let state = state_for(&config_for(upstream.address));
    assert!(install_router(&state, false));
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let mut alice = RecordingAdapter::new(ALICE);
    let mut bob = RecordingAdapter::new(BOB);
    bob.create(&app).await;
    alice.replay(&state, "call_1");
    assert!(alice.recovered.is_empty());
    alice.create(&app).await;
    bob.replay(&state, "call_1");
    alice.replay(&state, "call_1");
    assert_eq!(bob.recovered, ["lookup"]);
    assert_eq!(alice.recovered, ["search"]);
    assert_eq!(upstream.finish().unwrap().len(), 2);
}
