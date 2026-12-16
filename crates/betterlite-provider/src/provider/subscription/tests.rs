#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_core::api::subscription_dispatch::SubscriptionRuntime;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::embedding::{EmbeddingResponse, EmbeddingVector};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use http::header::AUTHORIZATION;
use http::{HeaderMap, HeaderValue};
use indexmap::IndexMap;
use rstest::rstest;
use serde::Deserialize;

use super::headers;
use super::stream;
use crate::operation::{
    ChatCompletion, ChatOperation, EmbeddingOperation, OperationError, OperationRequest,
    OperationResult,
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter as _;
use crate::provider::subscription::{Subscription, SubscriptionPrepared};
use crate::regional_host_dispatch::gateway::RegionalResult;

// 2100-01-01T00:00:00Z, far past any test run
const EXPIRES_AT: i64 = 4_102_444_800;
const CHAT: &str = r#"{"messages":[{"role":"system","content":"be nice"},{"role":"user","content":"hi"}],"temperature":0.2}"#;
const STREAM_CHAT: &str = r#"{"messages":[{"role":"user","content":"hi"}],"stream":true}"#;
const USAGE_STREAM_CHAT: &str = r#"{"messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":true}}"#;
const USAGE_STREAM: &str = concat!(
    "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"gpt-5\",\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
    "data: [DONE]\n\n",
);
const EXTRA_CHAT: &str = r#"{"messages":[{"role":"system","content":"be nice"},{"role":"user","content":"hi"}],"extra_headers":{"x-caller":"caller-value","editor-version":"caller-editor"}}"#;
const REPLY_BODY: &str = r#"{"id":"chatcmpl-copilot","object":"chat.completion","created":7,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hello from copilot"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const NATIVE_BODY: &str = r#"{"role":"assistant","content":"native hello","stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}}"#;
const EMBEDDING_REPLY: &str = r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.25]}],"model":"text-embedding-3-small","usage":{"prompt_tokens":2,"total_tokens":2}}"#;
const EMBEDDING_REQUEST: &str = r#"{"model":"github_copilot/text-embedding-3-small","input":"hello","dimensions":2,"user":"route-user","custom":"dropped"}"#;

#[derive(Deserialize)]
struct FrameChunk {
    choices: Vec<FrameChoice>,
}

#[derive(Deserialize)]
struct FrameChoice {
    delta: FrameDelta,
}

#[derive(Deserialize)]
struct FrameDelta {
    tool_calls: Option<Vec<FrameCall>>,
}

#[derive(Deserialize)]
struct FrameCall {
    id: Option<String>,
}

#[derive(Deserialize)]
struct UsageChunk {
    usage: Option<UsageCounts>,
}

#[derive(Deserialize)]
struct UsageCounts {
    total_tokens: u64,
}

fn client() -> ProxiedClient {
    let policy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("a proxy policy"),
    );
    ProxiedClient::outbound(&policy).expect("a proxied client")
}

fn config(root: &Path, base: &str, experimental: bool) -> Config {
    let mut lookup = BTreeMap::from([
        (
            String::from("CHATGPT_TOKEN_DIR"),
            root.join("chatgpt")
                .to_str()
                .expect("a UTF-8 path")
                .to_owned(),
        ),
        (
            String::from("GITHUB_COPILOT_TOKEN_DIR"),
            root.join("copilot")
                .to_str()
                .expect("a UTF-8 path")
                .to_owned(),
        ),
        (String::from("CHATGPT_API_BASE"), base.to_owned()),
    ]);
    if experimental {
        lookup.insert(
            String::from("EXPERIMENTAL_OPENAI_BASE_LLM_HTTP_HANDLER"),
            String::from("true"),
        );
    }
    ConfigLoader { lookup }.load("{}").expect("an empty config")
}

fn runtime(root: &Path, base: &str, experimental: bool) -> Arc<SubscriptionRuntime> {
    Arc::new(SubscriptionRuntime::new(
        &config(root, base, experimental),
        &client(),
    ))
}

fn subscriber(root: &Path, base: &str, experimental: bool) -> Deployment {
    deployment(Some(runtime(root, base, experimental)), "")
}

fn chatgpt_auth(root: &Path, token: &str, account_id: &str) {
    let directory = root.join("chatgpt");
    fs::create_dir_all(&directory).expect("the ChatGPT token dir");
    let auth = format!(
        "{{\"access_token\":\"{token}\",\"refresh_token\":\"refresh\",\"expires_at\":{EXPIRES_AT},\"account_id\":\"{account_id}\"}}"
    );
    fs::write(directory.join("auth.json"), auth).expect("the auth file");
}

fn copilot_key(root: &Path, token: &str, api_base: &str) {
    let directory = root.join("copilot");
    fs::create_dir_all(&directory).expect("the Copilot token dir");
    let key = format!(
        "{{\"token\":\"{token}\",\"expires_at\":{EXPIRES_AT},\"endpoints\":{{\"api\":\"{api_base}\"}}}}"
    );
    fs::write(directory.join("api-key.json"), key).expect("the key file");
}

fn deployment(subscription: Option<Arc<SubscriptionRuntime>>, api_base: &str) -> Deployment {
    let params = IndexMap::from([
        (
            String::from("model"),
            JsonValue::Text(String::from("forwarded-model")),
        ),
        (
            String::from("api_base"),
            JsonValue::Text(String::from("https://deployment.example/v1")),
        ),
        (
            String::from("api_key"),
            JsonValue::Text(String::from("forwarded-key")),
        ),
    ]);
    let mut built = Deployment::from_params(params).expect("a deployment");
    // the model_list entry's own base, empty when it names none
    built.api_base = api_base.to_owned();
    built.subscription = subscription;
    built
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

fn chat_operation(model: &str, body: &str, stream: bool) -> OperationRequest {
    let request: ChatRequest = serde_json::from_str(body).expect("a chat request");
    let operation = ChatOperation {
        model: model.to_owned(),
        request,
        control: ControlOptions::default(),
    };
    if stream {
        OperationRequest::Stream(Box::new(operation))
    } else {
        OperationRequest::Chat(Box::new(operation))
    }
}

fn embedding_operation(model: &str, body: &str) -> OperationRequest {
    let request = serde_json::from_str(body).expect("an embedding request");
    OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: model.to_owned(),
        request,
    }))
}

fn subscription_prepared(prepared: &PreparedRequest) -> &SubscriptionPrepared {
    let PreparedRequest::Subscription(inner) = prepared else {
        panic!("the adapter answered a different prepared shape");
    };
    inner
}

fn body_text(prepared: &SubscriptionPrepared) -> String {
    String::from_utf8(prepared.body.clone()).expect("a UTF-8 prepared body")
}

fn fixture(answer: &str) -> (Serving, String) {
    let serving = serve(reply("200 OK", &[], answer), Duration::ZERO).expect("a fixture server");
    let address = serving.address;
    (serving, format!("http://{address}"))
}

async fn execute(
    subscription: Subscription,
    prepared: &PreparedRequest,
    deployment: &Deployment,
) -> Result<Upstream, OperationError> {
    subscription.execute(&client(), prepared, deployment).await
}

fn decoded_chat(
    subscription: Subscription,
    prepared: &PreparedRequest,
    upstream: Upstream,
) -> ChatResponse {
    let decoded = subscription
        .decode(prepared, upstream)
        .expect("a decoded chat reply");
    let OperationResult::Chat(ChatCompletion::OpenAi(reply)) = decoded else {
        panic!("the adapter answered a different operation");
    };
    *reply
}

fn decoded_embedding(prepared: &PreparedRequest, upstream: Upstream) -> EmbeddingResponse {
    let decoded = Subscription::GithubCopilot
        .decode(prepared, upstream)
        .expect("a decoded embedding reply");
    let OperationResult::Embedding(reply) = decoded else {
        panic!("the adapter answered a different operation");
    };
    *reply
}

fn decoded_stream(
    prepared: &PreparedRequest,
    upstream: Upstream,
) -> BoxStream<'static, Result<Vec<u8>, HttpError>> {
    let decoded = Subscription::Chatgpt
        .decode(prepared, upstream)
        .expect("a decoded ChatGPT stream");
    let OperationResult::Regional(RegionalResult::Stream(frames)) = decoded else {
        panic!("the adapter answered a buffered operation");
    };
    frames
}

async fn stream_json(frames: &mut BoxStream<'static, Result<Vec<u8>, HttpError>>) -> Vec<String> {
    let mut texts = Vec::new();
    while let Some(frame) = frames.next().await {
        let bytes = frame.expect("a shaped frame");
        let text = String::from_utf8(bytes).expect("a UTF-8 frame");
        let Some(json) = text.strip_prefix("data: ") else {
            continue;
        };
        texts.push(json.trim().to_owned());
    }
    texts
}

fn assert_usage_stream_body(sent: &str) {
    assert!(sent.contains("\"stream_options\""), "{}", sent);
    assert!(sent.contains("\"include_usage\":true"), "{}", sent);
}

fn assert_copilot_headers(head: &str) {
    assert!(head.contains("authorization: Bearer copilot-key"), "{head}");
    assert!(
        head.contains("copilot-integration-id: vscode-chat"),
        "{head}"
    );
    assert!(!head.contains("forwarded-key"), "{head}");
    // LiteLLM joins its SDK's Content-Type and User-Agent with the Copilot defaults; betterlite sends one of each
    assert_eq!(head.matches("content-type:").count(), 1, "{head}");
    assert!(
        head.contains("user-agent: GitHubCopilotChat/0.26.7"),
        "{head}"
    );
}

// the experimental base handler posts to the configured base; the OpenAI SDK appends the endpoint
fn expected_chat_line(experimental: bool) -> &'static str {
    if experimental {
        "POST / HTTP/1.1"
    } else {
        "POST /chat/completions HTTP/1.1"
    }
}

fn assert_caller_headers(head: &str) {
    assert!(head.contains("editor-version: caller-editor"), "{head}");
    assert!(head.contains("x-caller: caller-value"), "{head}");
}

fn assert_initiator(head: &str, experimental: bool) {
    if experimental {
        assert!(head.contains("x-initiator: user"), "{}", head);
    } else {
        assert!(!head.contains("x-initiator"), "{}", head);
    }
}

#[test]
fn slugs_resolve_only_the_two_subscription_members() {
    assert_eq!(
        Subscription::from_slug("chatgpt"),
        Some(Subscription::Chatgpt)
    );
    assert_eq!(
        Subscription::from_slug("github_copilot"),
        Some(Subscription::GithubCopilot)
    );
    assert_eq!(Subscription::from_slug("openai"), None);
    assert_eq!(Subscription::from_slug("chatgpt_extra"), None);
    assert_eq!(Subscription::NAME, "subscription");
    assert_eq!(Subscription::Chatgpt.slug(), "chatgpt");
    assert_eq!(Subscription::GithubCopilot.slug(), "github_copilot");
}

#[rstest]
#[case(false)]
#[case(true)]
#[test]
fn no_runtime_answers_unavailable(#[case] stream: bool) {
    let built = deployment(None, "https://unused.example/v1");
    let chat = chat_operation("gpt-4o", CHAT, stream);
    let error = Subscription::Chatgpt
        .prepare(&chat, &built, &catalog())
        .expect_err("a deployment without the runtime");
    assert!(matches!(
        error,
        OperationError::UnavailableAdapter { provider } if provider == "subscription"
    ));
    let embedding =
        embedding_operation("github_copilot/text-embedding-3-small", r#"{"input":"hi"}"#);
    let embedding_error = Subscription::GithubCopilot
        .prepare(&embedding, &built, &catalog())
        .expect_err("a deployment without the runtime");
    assert!(matches!(
        embedding_error,
        OperationError::UnavailableAdapter { provider } if provider == "subscription"
    ));
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn copilot_chat_defaults_sit_under_the_caller_headers(#[case] experimental: bool) {
    let root = tempfile::tempdir().expect("a temp dir");
    let (serving, base) = fixture(REPLY_BODY);
    copilot_key(root.path(), "copilot-key", &base);
    let built = subscriber(root.path(), "https://chatgpt.example", experimental);
    let operation = chat_operation("gpt-4o", EXTRA_CHAT, false);
    let prepared = Subscription::GithubCopilot
        .prepare(&operation, &built, &catalog())
        .expect("a prepared copilot chat");
    let body = body_text(subscription_prepared(&prepared));
    // the system message becomes an assistant one, and the caller headers leave the body
    assert!(body.contains(r#""role":"assistant""#), "{body}");
    assert!(!body.contains("extra_headers"), "{body}");
    // the experimental handler writes the router's stream and max_retries defaults into the body
    assert_eq!(body.contains(r#""stream":false"#), experimental, "{body}");
    assert_eq!(body.contains(r#""max_retries":0"#), experimental, "{body}");
    let upstream = execute(Subscription::GithubCopilot, &prepared, &built)
        .await
        .expect("a copilot answer");
    let request = serving.finish().expect("the request");
    assert_eq!(request.line, expected_chat_line(experimental));
    if experimental {
        assert_copilot_headers(&request.head);
    } else {
        assert!(request.head.contains("authorization: Bearer copilot-key"));
        assert!(!request.head.contains("copilot-integration-id"));
    }
    assert_caller_headers(&request.head);
    // only the experimental handler validates the environment, and it reads the roles before the body transform
    assert_initiator(&request.head, experimental);
    let answer = decoded_chat(Subscription::GithubCopilot, &prepared, upstream);
    assert_eq!(
        answer.choices[0].message.content.as_deref(),
        Some("hello from copilot")
    );
}

// the experimental body carries the router's max_retries default, and a deployment's own value replaces it
#[rstest]
#[case(false)]
#[case(true)]
#[test]
fn experimental_bodies_carry_the_router_retries(#[case] experimental: bool) {
    let root = tempfile::tempdir().expect("a temp dir");
    let mut built = deployment(
        Some(runtime(
            root.path(),
            "https://chatgpt.example",
            experimental,
        )),
        "",
    );
    let operation = chat_operation(
        "gpt-4o",
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    let prepared = Subscription::GithubCopilot
        .prepare(&operation, &built, &catalog())
        .expect("a prepared copilot chat");
    let body = body_text(subscription_prepared(&prepared));
    if experimental {
        assert!(body.contains(r#""max_retries":0"#), "{body}");
    } else {
        assert!(!body.contains("max_retries"), "{body}");
    }
    built.max_retries = Some(2);
    let retried = Subscription::GithubCopilot
        .prepare(&operation, &built, &catalog())
        .expect("a prepared copilot chat with retries");
    let retried_body = body_text(subscription_prepared(&retried));
    if experimental {
        assert!(
            retried_body.contains(r#""max_retries":2"#),
            "{retried_body}"
        );
    } else {
        assert!(!retried_body.contains("max_retries"), "{retried_body}");
    }
}

#[tokio::test]
async fn copilot_chat_repairs_a_native_reply() {
    let root = tempfile::tempdir().expect("a temp dir");
    let (serving, base) = fixture(NATIVE_BODY);
    copilot_key(root.path(), "copilot-key", &base);
    let built = subscriber(root.path(), "https://chatgpt.example", false);
    let operation = chat_operation("gpt-4o", CHAT, false);
    let prepared = Subscription::GithubCopilot
        .prepare(&operation, &built, &catalog())
        .expect("a prepared copilot chat");
    let upstream = execute(Subscription::GithubCopilot, &prepared, &built)
        .await
        .expect("a copilot answer");
    serving.finish().expect("the request");
    let answer = decoded_chat(Subscription::GithubCopilot, &prepared, upstream);
    assert_eq!(
        answer.choices[0].message.content.as_deref(),
        Some("native hello")
    );
    assert_eq!(answer.choices[0].finish_reason.as_deref(), Some("stop"));
    assert_eq!(answer.usage.prompt_tokens, 3_u64);
    assert_eq!(answer.usage.completion_tokens, 2_u64);
    assert_eq!(answer.usage.total_tokens, 5_u64);
}

#[tokio::test]
async fn chatgpt_chat_uses_the_logins_base_token_and_account_id() {
    let root = tempfile::tempdir().expect("a temp dir");
    let (serving, base) = fixture(REPLY_BODY);
    chatgpt_auth(root.path(), "chatgpt-token", "account-1");
    // the ChatGPT defaults ride the experimental handler, the only LiteLLM path that validates the environment
    let built = deployment(
        Some(runtime(root.path(), &base, true)),
        "https://deployment.example/v1",
    );
    let operation = chat_operation("gpt-4o", CHAT, false);
    let prepared = Subscription::Chatgpt
        .prepare(&operation, &built, &catalog())
        .expect("a prepared chatgpt chat");
    // map_openai_params sets stream to false when the request leaves it out
    let body = body_text(subscription_prepared(&prepared));
    assert!(body.contains(r#""stream":false"#), "{body}");
    // Router.default_litellm_params carries max_retries 0, and this handler keeps it in the body
    assert!(body.contains(r#""max_retries":0"#), "{body}");
    let upstream = execute(Subscription::Chatgpt, &prepared, &built)
        .await
        .expect("a chatgpt answer");
    let request = serving.finish().expect("the request");
    assert_eq!(request.line, expected_chat_line(true));
    assert!(
        request.head.contains("authorization: Bearer chatgpt-token"),
        "{}",
        request.head
    );
    assert!(
        request.head.contains("chatgpt-account-id: account-1"),
        "{}",
        request.head
    );
    assert!(request.head.contains("session_id: "), "{}", request.head);
    assert!(
        request.head.contains("originator: codex_cli_rs"),
        "{}",
        request.head
    );
    let answer = decoded_chat(Subscription::Chatgpt, &prepared, upstream);
    assert_eq!(
        answer.choices[0].message.content.as_deref(),
        Some("hello from copilot")
    );
}

async fn tool_ids_from_stream(answer: &str) -> Vec<String> {
    let root = tempfile::tempdir().expect("a temp dir");
    let serving = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], answer),
        Duration::ZERO,
    )
    .expect("a fixture server");
    let address = serving.address;
    let base = format!("http://{address}");
    chatgpt_auth(root.path(), "chatgpt-token", "account-1");
    let built = deployment(Some(runtime(root.path(), &base, true)), "");
    let operation = chat_operation("gpt-5", STREAM_CHAT, true);
    let prepared = Subscription::Chatgpt
        .prepare(&operation, &built, &catalog())
        .expect("a prepared chatgpt stream");
    let upstream = execute(Subscription::Chatgpt, &prepared, &built)
        .await
        .expect("a chatgpt stream");
    let request = serving.finish().expect("the request");
    // B024's body builder adds this default to every stream, as docs/deviations/B045.yaml records
    assert_usage_stream_body(&request.body);
    let mut frames = decoded_stream(&prepared, upstream);
    let mut ids = Vec::new();
    for json in stream_json(&mut frames).await {
        let chunk: FrameChunk = serde_json::from_str(&json).expect("a JSON chunk");
        let calls = chunk
            .choices
            .into_iter()
            .flat_map(|choice| choice.delta.tool_calls.unwrap_or_default())
            .filter_map(|call| call.id);
        ids.extend(calls);
    }
    ids
}

async fn usage_chunks(request_body: &str) -> Vec<UsageChunk> {
    let root = tempfile::tempdir().expect("a temp dir");
    let serving = serve(
        reply(
            "200 OK",
            &[("content-type", "text/event-stream")],
            USAGE_STREAM,
        ),
        Duration::ZERO,
    )
    .expect("a fixture server");
    let address = serving.address;
    let base = format!("http://{address}");
    chatgpt_auth(root.path(), "chatgpt-token", "account-1");
    let built = deployment(Some(runtime(root.path(), &base, true)), "");
    let operation = chat_operation("gpt-5", request_body, true);
    let prepared = Subscription::Chatgpt
        .prepare(&operation, &built, &catalog())
        .expect("a prepared chatgpt stream");
    let upstream = execute(Subscription::Chatgpt, &prepared, &built)
        .await
        .expect("a chatgpt stream");
    serving.finish().expect("the request");
    let mut frames = decoded_stream(&prepared, upstream);
    stream_json(&mut frames)
        .await
        .into_iter()
        .map(|json| serde_json::from_str(&json).expect("a JSON chunk"))
        .collect()
}

#[tokio::test]
async fn chatgpt_chat_normalizes_repeated_tool_ids_per_stream() {
    let stream = concat!(
        "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"lookup\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"gpt-5\",\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"arguments\":\"{}\"}}]},\"finish_reason\":null}]}\n\n",
        "data: [DONE]\n\n",
    );
    // the second stream sees call_1 afresh, so no tool-call map outlives its call
    assert_eq!(
        tool_ids_from_stream(stream).await,
        vec![String::from("call_1")]
    );
    assert_eq!(
        tool_ids_from_stream(stream).await,
        vec![String::from("call_1")]
    );
}

#[test]
fn stream_usage_follows_the_include_usage_option() {
    let without_options: ChatRequest = serde_json::from_str(STREAM_CHAT).expect("a stream request");
    assert!(!stream::uses_usage(&without_options));
    let with_options: ChatRequest =
        serde_json::from_str(USAGE_STREAM_CHAT).expect("a stream request with usage");
    assert!(stream::uses_usage(&with_options));
}

#[tokio::test]
async fn chatgpt_stream_usage_follows_the_stream_options() {
    // without the option the usage-only chunk is dropped and no chunk carries usage
    let without_option = usage_chunks(STREAM_CHAT).await;
    assert!(without_option.iter().all(|chunk| chunk.usage.is_none()));
    // with it the usage chunk reaches the client
    let with_option = usage_chunks(USAGE_STREAM_CHAT).await;
    assert!(with_option.iter().any(|chunk| {
        chunk
            .usage
            .as_ref()
            .is_some_and(|usage| usage.total_tokens == 5)
    }));
}

#[tokio::test]
async fn a_decoded_shape_that_does_not_match_the_request_is_unsupported() {
    let root = tempfile::tempdir().expect("a temp dir");
    let (serving, base) = fixture(REPLY_BODY);
    chatgpt_auth(root.path(), "chatgpt-token", "account-1");
    let built = deployment(Some(runtime(root.path(), &base, true)), "");
    let buffered_operation = chat_operation("gpt-4o", CHAT, false);
    let buffered_prepared = Subscription::Chatgpt
        .prepare(&buffered_operation, &built, &catalog())
        .expect("a prepared buffered chat");
    let streamed_operation = chat_operation("gpt-4o", STREAM_CHAT, true);
    let streamed_prepared = Subscription::Chatgpt
        .prepare(&streamed_operation, &built, &catalog())
        .expect("a prepared streamed chat");
    let upstream = execute(Subscription::Chatgpt, &streamed_prepared, &built)
        .await
        .expect("a chatgpt stream");
    serving.finish().expect("the request");
    // a buffered request never reads a live stream as its reply
    let Err(stream_error) = Subscription::Chatgpt.decode(&buffered_prepared, upstream) else {
        panic!("a stream for a buffered request");
    };
    assert!(matches!(
        stream_error,
        OperationError::UnsupportedOperation { provider, operation }
            if provider == "chatgpt" && operation == "provider endpoint"
    ));
    // a streamed request never reads a finished body as its stream
    let finished = Upstream::Buffered(UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: REPLY_BODY.as_bytes().to_vec(),
    });
    let Err(finished_error) = Subscription::Chatgpt.decode(&streamed_prepared, finished) else {
        panic!("a finished body for a streamed request");
    };
    assert!(matches!(
        finished_error,
        OperationError::UnsupportedOperation { provider, operation }
            if provider == "chatgpt" && operation == "provider endpoint"
    ));
}

#[tokio::test]
async fn copilot_embedding_drops_the_prefix_and_uses_the_stored_key() {
    let root = tempfile::tempdir().expect("a temp dir");
    let (serving, base) = fixture(EMBEDDING_REPLY);
    copilot_key(root.path(), "copilot-key", &base);
    let built = subscriber(root.path(), "https://chatgpt.example", false);
    let operation = embedding_operation("github_copilot/text-embedding-3-small", EMBEDDING_REQUEST);
    let prepared = Subscription::GithubCopilot
        .prepare(&operation, &built, &catalog())
        .expect("a prepared copilot embedding");
    let body = body_text(subscription_prepared(&prepared));
    assert!(
        body.contains(r#""model":"text-embedding-3-small""#),
        "{body}"
    );
    assert!(!body.contains("github_copilot/"), "{body}");
    assert!(body.contains(r#""dimensions":2"#), "{body}");
    assert!(!body.contains("custom"), "{body}");
    let upstream = execute(Subscription::GithubCopilot, &prepared, &built)
        .await
        .expect("a copilot embedding answer");
    let request = serving.finish().expect("the request");
    assert_eq!(request.line, "POST /embeddings HTTP/1.1");
    assert!(
        request.head.contains("authorization: Bearer copilot-key"),
        "{}",
        request.head
    );
    assert!(!request.head.contains("forwarded-key"), "{}", request.head);
    let answer = decoded_embedding(&prepared, upstream);
    let EmbeddingVector::Floats(values) = &answer.data[0].embedding else {
        panic!("the embedding is not a float vector");
    };
    assert_eq!(values[0].as_f64(), Some(0.25_f64));
}

#[tokio::test]
async fn copilot_embedding_answers_401_for_an_empty_stored_key() {
    let root = tempfile::tempdir().expect("a temp dir");
    // no listener: a request that tried the network would fail as a transport error, not a 401
    copilot_key(root.path(), "", "http://127.0.0.1:9");
    let built = subscriber(root.path(), "https://chatgpt.example", false);
    let operation = embedding_operation(
        "github_copilot/text-embedding-3-small",
        r#"{"input":"hello"}"#,
    );
    let prepared = Subscription::GithubCopilot
        .prepare(&operation, &built, &catalog())
        .expect("a prepared copilot embedding");
    let Err(error) = execute(Subscription::GithubCopilot, &prepared, &built).await else {
        panic!("an empty stored key");
    };
    let OperationError::Provider { response } = error else {
        panic!("the empty key did not answer as a provider error");
    };
    assert_eq!(response.status, 401_u16);
    let body = String::from_utf8(response.body.clone()).expect("the error text");
    assert!(
        body.contains("GitHub Copilot API key is required"),
        "{body}"
    );
}

#[tokio::test]
async fn chatgpt_chat_does_not_serve_embeddings() {
    let root = tempfile::tempdir().expect("a temp dir");
    let built = subscriber(root.path(), "https://chatgpt.example", false);
    let operation = embedding_operation("text-embedding-3-small", r#"{"input":"hello"}"#);
    let error = Subscription::Chatgpt
        .prepare(&operation, &built, &catalog())
        .expect_err("a chatgpt embedding");
    assert!(matches!(
        error,
        OperationError::UnsupportedOperation {
            provider,
            operation: unsupported,
        } if provider == "chatgpt" && unsupported == "embedding"
    ));
}

async fn copilot_headers_for(body: &str, experimental: bool) -> headers::Authenticated {
    let root = tempfile::tempdir().expect("a temp dir");
    copilot_key(
        root.path(),
        "copilot-key",
        "https://api.githubcopilot.example",
    );
    let built = subscriber(root.path(), "https://chatgpt.example", experimental);
    let OperationRequest::Chat(operation) = chat_operation("gpt-4o", body, false) else {
        panic!("a buffered chat operation");
    };
    let subscription = built.subscription.as_deref().expect("the runtime");
    headers::chat(
        Subscription::GithubCopilot,
        subscription,
        &built,
        &operation,
    )
    .await
    .expect("the copilot headers")
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn copilot_chat_marks_the_authorization_header_sensitive(#[case] experimental: bool) {
    let authenticated = copilot_headers_for(CHAT, experimental).await;
    assert_authorization_is_sensitive(&authenticated);
}

fn authorization_values(headers: &HeaderMap) -> Vec<&str> {
    let values = headers.get_all(AUTHORIZATION);
    assert!(values.iter().all(HeaderValue::is_sensitive));
    values.iter().map(|value| value.to_str().unwrap()).collect()
}

#[rstest]
#[case::experimental_lowercase_caller(true, r#"{"messages":[{"role":"user","content":"hi"}],"extra_headers":{"authorization":"Bearer copilot-caller"}}"#, &["Bearer copilot-key", "Bearer copilot-caller"])]
#[case::sdk_two_spellings(false, r#"{"messages":[{"role":"user","content":"hi"}],"headers":{"authorization":"Bearer first"},"extra_headers":{"Authorization":"Bearer second"}}"#, &["Bearer second", "Bearer first"])]
#[case::base_two_spellings(true, r#"{"messages":[{"role":"user","content":"hi"}],"headers":{"authorization":"Bearer first"},"extra_headers":{"Authorization":"Bearer second"}}"#, &["Bearer second", "Bearer first"])]
#[tokio::test]
async fn copilot_chat_preserves_the_callers_authorization_entries(
    #[case] experimental: bool,
    #[case] body: &str,
    #[case] expected: &[&str],
) {
    let authenticated = copilot_headers_for(body, experimental).await;
    assert_eq!(authorization_values(&authenticated.headers), expected);
    assert!(!format!("{:?}", authenticated.headers).contains("copilot-key"));
}

#[tokio::test]
async fn copilot_embedding_marks_the_authorization_header_sensitive() {
    let root = tempfile::tempdir().expect("a temp dir");
    copilot_key(
        root.path(),
        "copilot-key",
        "https://api.githubcopilot.example",
    );
    let built = subscriber(root.path(), "https://chatgpt.example", false);
    let subscription = built.subscription.as_deref().expect("the runtime");
    let authenticated = headers::copilot_embedding(subscription, &built, "text-embedding-3-small")
        .await
        .expect("the copilot embedding headers");
    assert_authorization_is_sensitive(&authenticated);
}

fn assert_authorization_is_sensitive(authenticated: &headers::Authenticated) {
    let authorization = authenticated
        .headers
        .get(AUTHORIZATION)
        .expect("the authorization header");
    assert!(authorization.is_sensitive());
    let sent = &authenticated.headers;
    assert!(!format!("{sent:?}").contains("copilot-key"));
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn chatgpt_chat_sends_the_body_headers_map(#[case] experimental: bool) {
    let root = tempfile::tempdir().expect("a temp dir");
    let (serving, base) = fixture(REPLY_BODY);
    chatgpt_auth(root.path(), "chatgpt-token", "account-1");
    let built = deployment(
        Some(runtime(root.path(), &base, experimental)),
        "https://deployment.example/v1",
    );
    let operation = chat_operation(
        "gpt-4o",
        r#"{"messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body","aUtHoRiZaTiOn":"Bearer chatgpt-caller"}}"#,
        false,
    );
    let prepared = Subscription::Chatgpt
        .prepare(&operation, &built, &catalog())
        .expect("a prepared chatgpt chat");
    let body = body_text(subscription_prepared(&prepared));
    assert!(!body.contains(r#""headers""#), "{body}");
    let upstream = execute(Subscription::Chatgpt, &prepared, &built)
        .await
        .expect("a chatgpt answer");
    let request = serving.finish().expect("the request");
    assert!(request.head.contains("x-body: one"), "{}", request.head);
    assert!(request.head.contains("x-shared: body"), "{}", request.head);
    assert!(
        request
            .head
            .contains("authorization: Bearer chatgpt-caller"),
        "{}",
        request.head
    );
    assert!(!request.body.contains(r#""headers""#), "{}", request.body);
    let answer = decoded_chat(Subscription::Chatgpt, &prepared, upstream);
    assert_eq!(
        answer.choices[0].message.content.as_deref(),
        Some("hello from copilot")
    );
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn copilot_chat_overlays_extra_headers_over_the_body_map(#[case] experimental: bool) {
    let root = tempfile::tempdir().expect("a temp dir");
    let (serving, base) = fixture(REPLY_BODY);
    copilot_key(root.path(), "copilot-key", &base);
    let built = subscriber(root.path(), "https://chatgpt.example", experimental);
    let operation = chat_operation(
        "gpt-4o",
        r#"{"messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body","Authorization":"Bearer copilot-caller"},"extra_headers":{"x-shared":"extra","x-extra":"two"}}"#,
        false,
    );
    let prepared = Subscription::GithubCopilot
        .prepare(&operation, &built, &catalog())
        .expect("a prepared copilot chat");
    let body = body_text(subscription_prepared(&prepared));
    assert!(!body.contains(r#""headers""#), "{body}");
    let upstream = execute(Subscription::GithubCopilot, &prepared, &built)
        .await
        .expect("a copilot answer");
    let request = serving.finish().expect("the request");
    assert!(
        request
            .head
            .contains("authorization: Bearer copilot-caller")
    );
    assert_eq!(
        request.head.contains("copilot-integration-id"),
        experimental
    );
    assert!(request.head.contains("x-body: one"), "{}", request.head);
    assert!(request.head.contains("x-shared: extra"), "{}", request.head);
    assert!(request.head.contains("x-extra: two"), "{}", request.head);
    assert!(
        !request.body.contains(r#""extra_headers""#),
        "{}",
        request.body
    );
    let answer = decoded_chat(Subscription::GithubCopilot, &prepared, upstream);
    assert_eq!(
        answer.choices[0].message.content.as_deref(),
        Some("hello from copilot")
    );
}

#[rstest]
#[case::user_only(r#"[{"role":"user","content":"hi"}]"#, false)]
#[case::image(r#"[{"role":"user","content":[{"type":"text","text":"hi"},{"type":"image_url","image_url":{"url":"https://images.test/cat.png"}}]}]"#, true)]
#[tokio::test]
async fn experimental_copilot_headers_override_caller_role_and_vision(
    #[case] messages: &str,
    #[case] has_image: bool,
) {
    let root = tempfile::tempdir().expect("a temp dir");
    let (serving, base) = fixture(REPLY_BODY);
    copilot_key(root.path(), "copilot-key", &base);
    let built = deployment(
        Some(runtime(root.path(), "https://chatgpt.example", true)),
        "",
    );
    let body = format!(
        r#"{{"messages":{messages},"headers":{{"X-Initiator":"agent","Copilot-Vision-Request":"caller-value"}}}}"#
    );
    let operation = chat_operation("gpt-4o", &body, false);
    let prepared = Subscription::GithubCopilot
        .prepare(&operation, &built, &catalog())
        .expect("a prepared Copilot call");
    let upstream = execute(Subscription::GithubCopilot, &prepared, &built)
        .await
        .expect("the Copilot response");
    let request = serving.finish().expect("the upstream request");
    assert!(
        request.head.contains("x-initiator: user"),
        "{}",
        request.head
    );
    assert_eq!(
        request.head.contains("copilot-vision-request: true"),
        has_image,
        "{}",
        request.head
    );
    assert_eq!(
        request
            .head
            .contains("copilot-vision-request: caller-value"),
        !has_image,
        "{}",
        request.head
    );
    let _answer = decoded_chat(Subscription::GithubCopilot, &prepared, upstream);
}

#[tokio::test]
async fn experimental_copilot_headers_keep_lowercase_caller_entries_before_computed_values() {
    let body = r#"{"messages":[{"role":"user","content":[{"type":"text","text":"hi"},{"type":"image_url","image_url":{"url":"https://images.test/cat.png"}}]}],"headers":{"x-initiator":"agent","copilot-vision-request":"caller-value"}}"#;
    let authenticated = copilot_headers_for(body, true).await;
    let values = |name: &str| {
        authenticated
            .headers
            .get_all(name)
            .iter()
            .map(|value| value.to_str().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(values("x-initiator"), ["agent", "user"]);
    assert_eq!(values("copilot-vision-request"), ["caller-value", "true"]);
    assert_authorization_is_sensitive(&authenticated);
}

#[test]
fn subscription_prepared_debug_hides_the_caller_headers() {
    let root = tempfile::tempdir().expect("a temp dir");
    let built = subscriber(root.path(), "https://chatgpt.example", false);
    let operation = chat_operation(
        "gpt-4o",
        r#"{"messages":[{"role":"user","content":"hi"}],"headers":{"Authorization":"Bearer header-sentinel"},"extra_headers":{"x-api-key":"extra-sentinel"}}"#,
        false,
    );
    let prepared = Subscription::GithubCopilot
        .prepare(&operation, &built, &catalog())
        .expect("a prepared copilot chat");
    let printed = format!("{prepared:?}");
    assert!(printed.contains("SubscriptionPrepared"), "{printed}");
    assert!(!printed.contains("header-sentinel"), "{printed}");
    assert!(!printed.contains("extra-sentinel"), "{printed}");
}
#[tokio::test]
async fn copilot_chat_reports_an_unusable_organization_header() {
    let root = tempfile::tempdir().expect("a temp dir");
    copilot_key(root.path(), "copilot-key", "https://copilot.example");
    let mut built = subscriber(root.path(), "https://chatgpt.example", false);
    built.organization = Some(String::from("bad\norg"));
    let OperationRequest::Chat(op) = chat_operation("gpt-4o", CHAT, false) else {
        panic!()
    };
    let rt = built.subscription.as_deref().expect("the runtime");
    let Err(err) = headers::chat(Subscription::GithubCopilot, rt, &built, &op).await else {
        panic!("an unusable organization header must be refused")
    };
    let message = err.to_string().to_ascii_lowercase();
    assert!(message.contains("openai-organization"), "{err:?}");
}
