use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_models::decisions::Json;
use tower::ServiceExt as _;

use crate::app::inference::router_completion::tests::install_router;
use crate::auth_context::testing::caller_through_key_stage;
use crate::routes::tests::{router, state_for};

const JSON_TYPE: [(&str, &str); 1] = [("content-type", "application/json")];

const CHAT_TOOL: &str = r#"{"id":"chat_tool","object":"chat.completion","created":1741476542,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#;

const CHAT_PLAIN: &str = r#"{"id":"chat_ok","object":"chat.completion","created":1741476542,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#;

const FAILURE: &str = r#"{"error":{"message":"boom","type":"server_error"}}"#;

const FIRST_TURN: &str = r#"{"model":"gpt-4o","input":"hello","use_chat_completions_api":true,"tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}]}"#;

const SECOND_TURN: &str = r#"{"model":"gpt-4o","input":[{"type":"function_call_output","call_id":"call_1","output":"x"}],"use_chat_completions_api":true}"#;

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

// the ids of the assistant tool calls in the chat request the upstream saw
fn assistant_call_ids(body: &str) -> Vec<String> {
    let sent: Json = serde_json::from_str(body).unwrap();
    let Json::Object(fields) = sent else {
        panic!("the upstream chat request is an object");
    };
    let Some(Json::List(messages)) = fields.get("messages") else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for message in messages {
        let Json::Object(message) = message else {
            continue;
        };
        if !matches!(message.get("role"), Some(Json::Text(role)) if role == "assistant") {
            continue;
        }
        let Some(Json::List(calls)) = message.get("tool_calls") else {
            continue;
        };
        for call in calls {
            if let Json::Object(call) = call
                && let Some(Json::Text(id)) = call.get("id")
            {
                ids.push(id.clone());
            }
        }
    }
    ids
}

async fn post(app: &Router, body: &str, second_caller: bool) -> Response {
    let mut request = Request::post("/v1/responses")
        .header("content-type", "application/json")
        .header("x-litellm-call-id", "tool-call-scopes");
    if second_caller {
        let caller = caller_through_key_stage(r#"{"api_key":"sk-second-key","user_id":"user-b"}"#);
        request = request.extension(caller);
    } else {
        request = request.header("authorization", "Bearer sk-test-master");
    }
    app.clone()
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_routed_chat_adapter_recovers_its_own_callers_tool_calls_through_a_retry_and_no_one_elses()
 {
    let upstream = serve_each(vec![
        reply("200 OK", &JSON_TYPE, CHAT_TOOL),
        reply("500 Internal Server Error", &JSON_TYPE, FAILURE),
        reply("200 OK", &JSON_TYPE, CHAT_PLAIN),
        reply("200 OK", &JSON_TYPE, CHAT_PLAIN),
    ])
    .unwrap();
    let state = state_for(&config_for(upstream.address));
    assert!(install_router(&state, false));
    let app = router(Arc::clone(&state), Router::new(), Router::new());

    let first = post(&app, FIRST_TURN, false).await;
    assert_eq!(first.status(), StatusCode::OK);
    to_bytes(first.into_body(), usize::MAX).await.unwrap();
    let recovered = post(&app, SECOND_TURN, false).await;
    assert_eq!(recovered.status(), StatusCode::OK);
    assert_eq!(recovered.headers()["x-litellm-attempted-retries"], "1");
    let isolated = post(&app, SECOND_TURN, true).await;
    assert_eq!(isolated.status(), StatusCode::OK);

    let sent = upstream.finish().unwrap();
    assert_eq!(sent.len(), 4);
    assert!(assistant_call_ids(&sent[0].body).is_empty());
    assert_eq!(assistant_call_ids(&sent[1].body), ["call_1"]);
    assert_eq!(assistant_call_ids(&sent[2].body), ["call_1"]);
    assert!(assistant_call_ids(&sent[3].body).is_empty());
}

#[tokio::test]
async fn a_routed_chat_adapter_keeps_the_call_a_second_caller_stored_from_the_first() {
    let upstream = serve_each(vec![
        reply("200 OK", &JSON_TYPE, CHAT_TOOL),
        reply("200 OK", &JSON_TYPE, CHAT_PLAIN),
    ])
    .unwrap();
    let state = state_for(&config_for(upstream.address));
    assert!(install_router(&state, false));
    let app = router(Arc::clone(&state), Router::new(), Router::new());

    let stored = post(&app, FIRST_TURN, true).await;
    assert_eq!(stored.status(), StatusCode::OK);
    to_bytes(stored.into_body(), usize::MAX).await.unwrap();
    let master = post(&app, SECOND_TURN, false).await;
    assert_eq!(master.status(), StatusCode::OK);

    let sent = upstream.finish().unwrap();
    assert!(assistant_call_ids(&sent[1].body).is_empty());
}
