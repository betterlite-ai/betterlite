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
use betterlite_test_ports::refused_port::RefusedPort;

use super::super::tests::{assert_header, base, body, call, header, host, json};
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
    let key = format!(
        "{{\"token\":\"{token}\",\"expires_at\":{EXPIRES_AT},\"endpoints\":{{\"api\":\"{api_base}\"}}}}"
    );
    fs::write(token_dir.join("api-key.json"), key).expect("the stored key is written");
}

fn copilot_call(stream: bool) -> NativeMessagesCall<()> {
    let mut call = call(stream);
    call.custom_llm_provider = String::from("github_copilot");
    call
}

fn assert_copilot_headers(request: &Request) {
    assert_header(request, "authorization", "Bearer copilot-key");
    assert_header(request, "copilot-integration-id", "vscode-chat");
    assert_header(request, "editor-version", "vscode/1.95.0");
    assert_header(request, "editor-plugin-version", "copilot-chat/0.26.7");
    assert_header(request, "user-agent", "GitHubCopilotChat/0.26.7");
    assert_header(
        request,
        "x-vscode-user-agent-library-version",
        "electron-fetch",
    );
    assert_header(request, "openai-intent", "messages-proxy");
    assert_header(request, "x-interaction-type", "messages-proxy");
    assert_header(request, "x-github-api-version", "2026-06-01");
    assert_header(request, "anthropic-version", "2023-06-01");
    assert_header(request, "content-type", "application/json");
    assert_eq!(header(request, "x-api-key"), None);
}

#[tokio::test]
async fn send_posts_to_the_stored_copilot_endpoint_with_its_bearer() {
    let root = tempfile::tempdir().expect("a temp directory");
    let tokens = root.path().join("copilot");
    let serving = serve(reply("200 OK", &[], ANSWER), Duration::ZERO).expect("the fixture serves");
    // a trailing slash on the stored endpoint must not double the one the path adds
    let stored = format!("{}/", base(serving.address));
    copilot_key(&tokens, "copilot-key", &stored);
    let target = CopilotTarget {
        runtime: runtime(&tokens, CLOSED),
    };
    let host = host(CLOSED);
    let Ok(MessagesEntryResult::Response(answer)) =
        host.send_to(copilot_call(false), &target, None).await
    else {
        panic!("a non-stream Copilot send answers with its body");
    };
    let request = serving.finish().expect("the fixture reads the request");
    assert_eq!(request.line, "POST /v1/messages HTTP/1.1");
    assert_copilot_headers(&request);
    assert_eq!(
        body(&request),
        json(
            r#"{"messages":[{"role":"user","content":"hi"}],"max_tokens":16,"model":"claude-sonnet-4-5"}"#
        )
    );
    assert_eq!(answer, json(ANSWER));
}

#[tokio::test]
async fn send_keeps_the_callers_headers_over_the_copilot_defaults() {
    let root = tempfile::tempdir().expect("a temp directory");
    let tokens = root.path().join("copilot");
    let serving = serve(reply("200 OK", &[], ANSWER), Duration::ZERO).expect("the fixture serves");
    copilot_key(&tokens, "copilot-key", &base(serving.address));
    let target = CopilotTarget {
        runtime: runtime(&tokens, CLOSED),
    };
    let host = host(CLOSED);
    let mut call = copilot_call(false);
    call.optional_request_params =
        serde_json::from_str(r#"{"max_tokens":16,"speed":"fast"}"#).expect("the params parse");
    call.kwargs = serde_json::from_str(
        r#"{"headers":{"authorization":"Bearer caller-key","editor-version":"caller-editor","x-caller":"caller","anthropic-beta":"existing-beta"}}"#,
    )
    .expect("the kwargs parse");
    host.send_to(call, &target, None)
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
    let target = CopilotTarget {
        runtime: runtime(&tokens, CLOSED),
    };
    let host = host(CLOSED);
    let mut call = copilot_call(false);
    call.api_base = Some(format!("http://{}", elsewhere.address));
    host.send_to(call, &target, None)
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
    let target = CopilotTarget {
        runtime: runtime(&tokens, CLOSED),
    };
    let host = host(CLOSED);
    let Err(failure) = host.send_to(copilot_call(false), &target, None).await else {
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
    let target = CopilotTarget {
        runtime: runtime(&tokens, CLOSED),
    };
    let host = host(CLOSED);
    let Err(failure) = host.send_to(copilot_call(false), &target, None).await else {
        panic!("an unopenable token directory is refused");
    };
    assert_eq!(failure.class, "InternalServerError");
    assert_eq!(failure.status, Some(500));
    assert!(failure.message.contains("GitHub Copilot token directory"));
}
