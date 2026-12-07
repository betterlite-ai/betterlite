#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as CapturedRequest;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_tokenizer::count::error::CountError;
use serde_json::from_str;
use tower::ServiceExt as _;

use super::RESPONSE;
use super::blocked_create_body_and_stream::services;
use crate::api::responses_routes::handler::create;
use crate::routes::router;
use crate::routes::tests::state_for;
use crate::server::error::ChatCallsError;

// 2100-01-01T00:00:00Z, far past any test run, so neither login refreshes
const EXPIRES_AT: i64 = 4_102_444_800;
const MASTER: &str = "sk-test-master";
const CHAT_REPLY: &str = r#"{"id":"chatcmpl-a","object":"chat.completion","created":7,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hello from copilot"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;

fn text(path: &Path) -> String {
    path.to_str().expect("a UTF-8 path").to_owned()
}

fn token_environment(
    root: &Path,
    chatgpt_base: &str,
    copilot_endpoint: &str,
    copilot_token: &str,
) -> BTreeMap<String, String> {
    let chatgpt = root.join("chatgpt");
    let copilot = root.join("copilot");
    fs::create_dir_all(&chatgpt).expect("the ChatGPT token dir");
    fs::create_dir_all(&copilot).expect("the Copilot token dir");
    fs::write(
        chatgpt.join("auth.json"),
        format!(
            "{{\"access_token\":\"chatgpt-token\",\"refresh_token\":\"refresh-token\",\"expires_at\":{EXPIRES_AT},\"account_id\":\"acct-1\"}}"
        ),
    )
    .expect("the ChatGPT auth file");
    fs::write(
        copilot.join("api-key.json"),
        format!(
            "{{\"token\":\"{copilot_token}\",\"expires_at\":{EXPIRES_AT},\"endpoints\":{{\"api\":\"{copilot_endpoint}\"}}}}"
        ),
    )
    .expect("the Copilot key file");
    BTreeMap::from([
        (String::from("CHATGPT_TOKEN_DIR"), text(&chatgpt)),
        (String::from("GITHUB_COPILOT_TOKEN_DIR"), text(&copilot)),
        (String::from("CHATGPT_API_BASE"), chatgpt_base.to_owned()),
    ])
}

fn boot(config: &Config) -> Router {
    router(
        state_for(config),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    )
}

async fn ask(app: Router, body: &str) -> Response {
    app.oneshot(
        Request::post("/v1/responses")
            .header("authorization", format!("Bearer {MASTER}"))
            .header("x-litellm-call-id", "call-bridge")
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .expect("the request builds"),
    )
    .await
    .expect("the router answers")
}

async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 1 << 20)
        .await
        .expect("the body");
    String::from_utf8(bytes.to_vec()).expect("the body text")
}

fn assert_copilot_headers(captured: &CapturedRequest) {
    let head = captured.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer copilot-key"),
        "{}",
        captured.head
    );
    assert!(
        head.contains("copilot-integration-id: vscode-chat"),
        "{}",
        captured.head
    );
}

#[tokio::test]
async fn a_chatgpt_model_answers_natively_on_the_responses_route() {
    let serving = serve(
        reply(
            "200 OK",
            &[("content-type", "text/event-stream")],
            &format!(
                "data: {{\"type\":\"response.completed\",\"sequence_number\":0,\"response\":{RESPONSE}}}\n\ndata: [DONE]\n\n"
            ),
        ),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let root = tempfile::tempdir().expect("a temp dir");
    let environment = token_environment(
        root.path(),
        &format!("http://{}", serving.address),
        "http://copilot.test",
        "copilot-key",
    );
    let config = ConfigLoader { lookup: environment }
        .load("model_list:\n  - model_name: g\n    litellm_params: {model: chatgpt/gpt-5.3, timeout: 30}\ngeneral_settings:\n  master_key: sk-test-master\n")
        .expect("the config");
    let response = ask(boot(&config), r#"{"model":"g","input":"hello"}"#).await;
    assert_eq!(response.status(), StatusCode::OK);
    let captured = serving.finish().expect("the fixture received the request");
    assert_native_chatgpt_request(&captured);
    let body = body_text(response).await;
    assert!(body.contains("response.completed"), "{body}");
}

fn assert_native_chatgpt_request(captured: &CapturedRequest) {
    assert_eq!(captured.line, "POST /responses HTTP/1.1");
    let head = captured.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer chatgpt-token"),
        "{}",
        captured.head
    );
    assert!(
        head.contains("chatgpt-account-id: acct-1"),
        "{}",
        captured.head
    );
    assert!(
        captured.body.contains("\"store\":false"),
        "{}",
        captured.body
    );
    assert!(
        captured.body.contains("\"stream\":true"),
        "{}",
        captured.body
    );
}

#[tokio::test]
async fn a_copilot_responses_model_answers_natively() {
    let serving = serve(
        reply("200 OK", &[("content-type", "application/json")], RESPONSE),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let root = tempfile::tempdir().expect("a temp dir");
    let environment = token_environment(
        root.path(),
        "http://chatgpt.test",
        &format!("http://{}", serving.address),
        "copilot-key",
    );
    let config = ConfigLoader { lookup: environment }
        .load("model_list:\n  - model_name: g\n    litellm_params: {model: github_copilot/gpt-5.3-codex, timeout: 30}\ngeneral_settings:\n  master_key: sk-test-master\n")
        .expect("the config");
    let response = ask(boot(&config), r#"{"model":"g","input":"hello"}"#).await;
    assert_eq!(response.status(), StatusCode::OK);
    let captured = serving.finish().expect("the fixture received the request");
    assert_eq!(captured.line, "POST /responses HTTP/1.1");
    assert_copilot_headers(&captured);
    assert!(captured.body.contains("hello"), "{}", captured.body);
    let body: Json = from_str(&body_text(response).await).expect("the response body");
    let Json::Object(fields) = body else {
        panic!("expected a Responses object");
    };
    assert!(fields.get("output").is_some());
}

#[tokio::test]
async fn a_gate_refused_copilot_model_reaches_the_subscription_adapter_through_the_bridge() {
    let serving = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            CHAT_REPLY,
        ),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let endpoint = format!("http://{}", serving.address);
    let root = tempfile::tempdir().expect("a temp dir");
    let environment =
        token_environment(root.path(), "http://chatgpt.test", &endpoint, "copilot-key");
    let config = ConfigLoader { lookup: environment }
        .load(&format!(
            "model_list:\n  - model_name: g\n    litellm_params: {{model: github_copilot/gpt-4o, api_base: '{endpoint}', timeout: 30}}\ngeneral_settings:\n  master_key: sk-test-master\n"
        ))
        .expect("the config");
    let response = ask(boot(&config), r#"{"model":"g","input":"hello"}"#).await;
    assert_eq!(response.status(), StatusCode::OK);
    let captured = serving.finish().expect("the fixture received the request");
    assert_eq!(captured.line, "POST /chat/completions HTTP/1.1");
    assert_copilot_headers(&captured);
    assert!(
        !captured.body.contains("litellm_call_id"),
        "the proxy's call id stays out of the upstream body: {}",
        captured.body
    );
    let body: Json = from_str(&body_text(response).await).expect("the response body");
    let Json::Object(fields) = body else {
        panic!("expected a Responses object");
    };
    assert!(fields.get("output").is_some());
}

#[tokio::test]
async fn a_missing_chat_setup_answers_an_error_instead_of_panicking() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("model_list:\n  - model_name: g\n    litellm_params: {model: github_copilot/gpt-4o, timeout: 30}\ngeneral_settings:\n  master_key: sk-test-master\n")
    .expect("the config");
    let mut state = services(&config);
    state.chat = Err(Arc::new(ChatCallsError::Counter {
        source: CountError::TextAndMessages,
    }));
    let app = Router::new()
        .route("/v1/responses", post(create))
        .with_state(Arc::new(state));
    let response = ask(app, r#"{"model":"g","input":"hello"}"#).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = body_text(response).await;
    assert!(body.contains("token counter limits are invalid"), "{body}");
}
