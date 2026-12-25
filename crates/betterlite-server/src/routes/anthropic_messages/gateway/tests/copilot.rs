use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::messages_native_call::MessagesConfigSelector as _;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::StreamExt as _;

use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::routes::tests::state_for;
use crate::stream_chunks::StreamItem;

use super::{
    GatewayMessagesConfig, GatewayMessagesDispatch, GatewaySelector, MESSAGE, STREAM, answer_of,
    clock, failure_of, no_interceptors, object, text_of,
};

const CLOSED: &str = "http://127.0.0.1:1";
const EXPIRES_AT: i64 = 4_102_444_800;

fn copilot_config(token_dir: &Path, device_url: &str, api_base: &str) -> Config {
    let lookup = BTreeMap::from([
        (
            String::from("GITHUB_COPILOT_TOKEN_DIR"),
            token_dir
                .to_str()
                .expect("the token directory is UTF-8")
                .to_owned(),
        ),
        (
            String::from("GITHUB_COPILOT_DEVICE_CODE_URL"),
            format!("{device_url}/login/device/code"),
        ),
        (
            String::from("GITHUB_COPILOT_ACCESS_TOKEN_URL"),
            format!("{device_url}/login/oauth/access_token"),
        ),
        (
            String::from("GITHUB_COPILOT_API_KEY_URL"),
            format!("{device_url}/copilot_internal/v2/token"),
        ),
    ]);
    let yaml = format!(
        "model_list:\n  - model_name: copilot-messages\n    litellm_params:\n      model: github_copilot/claude-sonnet-4-5\n      api_base: {api_base}\n      api_key: deployment-key\n"
    );
    ConfigLoader { lookup }
        .load(&yaml)
        .expect("the copilot config loads")
}

fn copilot_key(token_dir: &Path, token: &str, api_base: &str) {
    fs::create_dir_all(token_dir).expect("the token directory is created");
    let key = format!(
        "{{\"token\":\"{token}\",\"expires_at\":{EXPIRES_AT},\"endpoints\":{{\"api\":\"{api_base}\"}}}}"
    );
    fs::write(token_dir.join("api-key.json"), key).expect("the stored key is written");
}

fn copilot_request(api_base: &str, extra: &str) -> JsonMap {
    object(&format!(
        r#"{{"model":"github_copilot/claude-sonnet-4-5","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"api_base":"{api_base}","api_key":"deployment-key"{extra}}}"#
    ))
}

#[test]
fn the_selector_answers_github_copilot_only_for_claude_models() {
    let selector = GatewaySelector::new();
    assert!(matches!(
        selector.select("github_copilot", "claude-sonnet-4-5"),
        Some(GatewayMessagesConfig::GithubCopilot)
    ));
    assert!(matches!(
        selector.select("github_copilot", "Claude-Sonnet-4-5"),
        Some(GatewayMessagesConfig::GithubCopilot)
    ));
    assert!(selector.select("github_copilot", "gpt-4o").is_none());
    // a provider with no native messages config keeps falling to the service tail, whatever its model is called
    assert!(selector.select("openai", "claude-3-haiku").is_none());
    assert!(matches!(
        selector.select("bedrock_mantle", "anthropic.claude-3-haiku-20240307-v1:0"),
        Some(GatewayMessagesConfig::Unbuilt(
            "anthropic_messages_bedrock_mantle"
        ))
    ));
    assert!(matches!(
        selector.select("azure_ai", "claude-3-haiku"),
        Some(GatewayMessagesConfig::Unbuilt(
            "anthropic_messages_azure_ai"
        ))
    ));
}

#[tokio::test]
async fn a_copilot_claude_deployment_answers_on_the_copilot_host() {
    let root = tempfile::tempdir().expect("a temp directory");
    let tokens = root.path().join("copilot");
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], MESSAGE),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    copilot_key(
        &tokens,
        "copilot-key",
        &format!("http://{}", upstream.address),
    );
    let refused = RefusedPort::bind().expect("a closed port");
    let elsewhere = format!("http://{}", refused.address);
    let state = state_for(&copilot_config(&tokens, CLOSED, &elsewhere));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let body = answer_of(
        dispatch
            .dispatch(copilot_request(&elsewhere, ""), None)
            .await
            .unwrap(),
    );
    assert_eq!(text_of(&body), Some("hello"));
    let request = upstream.finish().expect("the fixture reads the request");
    assert_eq!(request.line, "POST /v1/messages HTTP/1.1");
    let head = request.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer copilot-key"));
    assert!(head.contains("copilot-integration-id: vscode-chat"));
    assert!(head.contains("openai-intent: messages-proxy"));
    assert!(head.contains("x-interaction-type: messages-proxy"));
    assert!(head.contains("x-github-api-version: 2026-06-01"));
    assert!(request.body.contains(r#""max_tokens":16"#));
    assert!(request.body.contains(r#""model":"claude-sonnet-4-5""#));
}

#[tokio::test]
async fn a_copilot_deployment_without_a_stored_key_answers_401_before_any_request() {
    let root = tempfile::tempdir().expect("a temp directory");
    let tokens = root.path().join("copilot");
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], MESSAGE),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let endpoint = format!("http://{}", upstream.address);
    let state = state_for(&copilot_config(&tokens, CLOSED, &endpoint));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let failure = failure_of(
        dispatch
            .dispatch(copilot_request(&endpoint, ""), None)
            .await,
    );
    assert_eq!(failure.status, Some(401_u16));
    assert_eq!(failure.error_type.as_deref(), Some("AuthenticationError"));
    assert!(!failure.message.contains("deployment-key"));
    assert!(upstream.finish().is_err());
}

#[tokio::test]
async fn a_copilot_claude_deployment_relays_the_upstream_stream() {
    let root = tempfile::tempdir().expect("a temp directory");
    let tokens = root.path().join("copilot");
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], STREAM),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let endpoint = format!("http://{}", upstream.address);
    copilot_key(&tokens, "copilot-key", &endpoint);
    let state = state_for(&copilot_config(&tokens, CLOSED, &endpoint));
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let MessagesOutcome::Stream { mut source, .. } = dispatch
        .dispatch(copilot_request(&endpoint, r#","stream":true"#), None)
        .await
        .unwrap()
    else {
        panic!("the Copilot Messages stream answered as a message");
    };
    let mut frames = Vec::new();
    while let Some(item) = source.items.next().await {
        match item.unwrap() {
            StreamItem::Bytes(bytes) => frames.extend_from_slice(&bytes),
            StreamItem::Chunk(_) | StreamItem::Text(_) => {
                panic!("the Copilot Messages stream yielded a shaped item")
            }
        }
    }
    let text = String::from_utf8(frames).expect("the stream is UTF-8");
    assert!(text.contains("message_start"));
    assert!(text.contains("message_stop"));
    upstream.finish().expect("the fixture reads the request");
}
