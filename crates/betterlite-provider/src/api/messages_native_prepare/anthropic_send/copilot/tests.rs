#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::messages_native_call::seams::NativeMessagesCall;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_test_ports::refused_port::RefusedPort;

use super::super::tests::{base, call, header, host};
use super::CopilotTarget;

const CLOSED: &str = "http://127.0.0.1:1";
const EXPIRES_AT: i64 = 4_102_444_800;
const ANSWER: &str = r#"{"type":"message","content":[{"type":"text","text":"hello"}]}"#;

fn runtime(token_dir: &Path, device_url: &str) -> Arc<SubscriptionRuntime> {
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
    let config: Config = ConfigLoader { lookup }
        .load("")
        .expect("the empty config loads");
    let client = host(CLOSED).client;
    Arc::new(SubscriptionRuntime::new(&config, &client))
}

fn copilot_key(token_dir: &Path, token: &str, api_base: &str) {
    fs::create_dir_all(token_dir).expect("the token directory is created");
    fs::write(
        token_dir.join("api-key.json"),
        serde_json::json!({
            "token": token,
            "expires_at": EXPIRES_AT,
            "endpoints": {"api": api_base},
        })
        .to_string(),
    )
    .expect("the stored key is written");
}

fn copilot_call(stream: bool) -> NativeMessagesCall<()> {
    let mut call = call(stream);
    call.custom_llm_provider = String::from("github_copilot");
    call
}

fn body(request: &Request) -> Json {
    serde_json::from_str(&request.body).expect("the request body is JSON")
}

#[tokio::test]
async fn send_posts_to_the_stored_copilot_endpoint_with_its_bearer() {
    let root = tempfile::tempdir().expect("a temp directory");
    let tokens = root.path().join("copilot");
    let serving = serve(reply("200 OK", &[], ANSWER), Duration::ZERO).expect("the fixture serves");
    // a trailing slash on the stored endpoint must not double the one the path adds
    copilot_key(
        &tokens,
        "copilot-key",
        &format!("{}/", base(serving.address)),
    );
    let target = CopilotTarget::new(runtime(&tokens, CLOSED));
    let host = host(CLOSED);
    let Ok(MessagesEntryResult::Response(answer)) =
        host.send_to(copilot_call(false), &target).await
    else {
        panic!("a non-stream Copilot send answers with its body");
    };
    let request = serving.finish().expect("the fixture reads the request");
    assert_eq!(request.line, "POST /v1/messages HTTP/1.1");
    assert_eq!(
        header(&request, "authorization").as_deref(),
        Some("Bearer copilot-key")
    );
    assert_eq!(
        header(&request, "copilot-integration-id").as_deref(),
        Some("vscode-chat")
    );
    assert_eq!(
        header(&request, "editor-version").as_deref(),
        Some("vscode/1.95.0")
    );
    assert_eq!(
        header(&request, "editor-plugin-version").as_deref(),
        Some("copilot-chat/0.26.7")
    );
    assert_eq!(
        header(&request, "user-agent").as_deref(),
        Some("GitHubCopilotChat/0.26.7")
    );
    assert_eq!(
        header(&request, "x-vscode-user-agent-library-version").as_deref(),
        Some("electron-fetch")
    );
    assert_eq!(
        header(&request, "openai-intent").as_deref(),
        Some("messages-proxy")
    );
    assert_eq!(
        header(&request, "x-interaction-type").as_deref(),
        Some("messages-proxy")
    );
    assert_eq!(
        header(&request, "x-github-api-version").as_deref(),
        Some("2026-06-01")
    );
    assert_eq!(
        header(&request, "anthropic-version").as_deref(),
        Some("2023-06-01")
    );
    assert_eq!(
        header(&request, "content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(header(&request, "x-api-key"), None);
    assert_eq!(
        body(&request),
        serde_json::from_str(
            r#"{"messages":[{"role":"user","content":"hi"}],"max_tokens":16,"model":"claude-sonnet-4-5"}"#
        )
        .unwrap()
    );
    assert_eq!(
        answer,
        serde_json::from_str::<Json>(ANSWER).expect("the answer parses")
    );
}

#[tokio::test]
async fn send_keeps_the_callers_headers_over_the_copilot_defaults() {
    let root = tempfile::tempdir().expect("a temp directory");
    let tokens = root.path().join("copilot");
    let serving = serve(reply("200 OK", &[], ANSWER), Duration::ZERO).expect("the fixture serves");
    copilot_key(&tokens, "copilot-key", &base(serving.address));
    let target = CopilotTarget::new(runtime(&tokens, CLOSED));
    let host = host(CLOSED);
    let mut call = copilot_call(false);
    call.optional_request_params =
        serde_json::from_str(r#"{"max_tokens":16,"speed":"fast"}"#).expect("the params parse");
    call.kwargs = serde_json::from_str(
        r#"{"headers":{"authorization":"Bearer caller-key","editor-version":"caller-editor","x-caller":"caller","anthropic-beta":"existing-beta"}}"#,
    )
    .expect("the kwargs parse");
    host.send_to(call, &target)
        .await
        .expect("the send succeeds");
    let request = serving.finish().expect("the fixture reads the request");
    // the caller's editor-version wins, but never the Copilot bearer the session resolved
    assert_eq!(
        header(&request, "editor-version").as_deref(),
        Some("caller-editor")
    );
    assert_eq!(
        header(&request, "authorization").as_deref(),
        Some("Bearer copilot-key")
    );
    assert_eq!(header(&request, "x-caller").as_deref(), Some("caller"));
    assert_eq!(
        header(&request, "anthropic-beta").as_deref(),
        Some("existing-beta,fast-mode-2026-02-01")
    );
}

#[tokio::test]
async fn send_ignores_the_calls_api_base_and_its_key() {
    let root = tempfile::tempdir().expect("a temp directory");
    let tokens = root.path().join("copilot");
    let serving = serve(reply("200 OK", &[], ANSWER), Duration::ZERO).expect("the fixture serves");
    let elsewhere = RefusedPort::bind().expect("a closed port");
    copilot_key(&tokens, "copilot-key", &base(serving.address));
    let target = CopilotTarget::new(runtime(&tokens, CLOSED));
    let host = host(CLOSED);
    let mut call = copilot_call(false);
    call.api_base = Some(format!("http://{}", elsewhere.address));
    host.send_to(call, &target)
        .await
        .expect("the send succeeds");
    let request = serving.finish().expect("the fixture reads the request");
    assert_eq!(request.line, "POST /v1/messages HTTP/1.1");
    assert_eq!(
        header(&request, "authorization").as_deref(),
        Some("Bearer copilot-key")
    );
}

#[tokio::test]
async fn send_refuses_a_call_without_a_stored_key() {
    let root = tempfile::tempdir().expect("a temp directory");
    let tokens = root.path().join("copilot");
    let target = CopilotTarget::new(runtime(&tokens, CLOSED));
    let host = host(CLOSED);
    let Err(failure) = host.send_to(copilot_call(false), &target).await else {
        panic!("a call without a stored key is refused");
    };
    assert_eq!(failure.class, "AuthenticationError");
    assert_eq!(failure.status, Some(401));
    assert_eq!(failure.provider.as_deref(), Some("github_copilot"));
    assert_eq!(failure.model.as_deref(), Some("claude-sonnet-4-5"));
    assert!(!failure.message.contains("Bearer"));
    assert!(!failure.message.contains("copilot-key"));
}

#[tokio::test]
async fn send_maps_an_unopenable_token_directory_to_internal_server_error() {
    let root = tempfile::tempdir().expect("a temp directory");
    let blocked = root.path().join("blocked");
    fs::write(&blocked, b"not a directory").expect("the blocking file is written");
    let tokens = blocked.join("copilot");
    let target = CopilotTarget::new(runtime(&tokens, CLOSED));
    let host = host(CLOSED);
    let Err(failure) = host.send_to(copilot_call(false), &target).await else {
        panic!("an unopenable token directory is refused");
    };
    assert_eq!(failure.class, "InternalServerError");
    assert_eq!(failure.status, Some(500));
    assert!(failure.message.contains("GitHub Copilot token directory"));
}
