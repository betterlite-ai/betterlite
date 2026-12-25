#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_context::non_default_params::Params;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as CapturedRequest;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, LogRecord, LogSink, PrePostEnv,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::response_events::{RawResponse, ReplyBody, ResponsesReply};
use betterlite_openai::response_input::ResponsesInput;
use betterlite_prompts::arguments::json::Json as BodyJson;
use betterlite_prompts::arguments::json::Object;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use chrono::{DateTime, FixedOffset};
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap as HttpHeaders, Method};
use indexmap::IndexMap;
use serde_json::Number;
use tokio::sync::Mutex as AsyncMutex;
use url::Url;

use super::super::configs::{ResponsesConfigs, ResponsesProviderConfig};
use crate::api::responses_create::deps::{ConfigRequest, CreateConfigFactory as _};
use crate::api::responses_create_http::config::{
    CreateConfig, CreateParams, CreateTransformRequest, Headers,
};
use crate::api::responses_create_http::service::{CreateRequest, CreateTransport, SentReply};
use crate::api::responses_parameters::provider::ResponsesParamProvider as _;
use crate::api::responses_provider_selection::provider_config::ConfigLookup as _;
use crate::api::subscription_dispatch::SubscriptionRuntime;
use crate::api::vector_store_http_write::error::BaseLlmException;

// 2100-01-01T00:00:00Z, far past any test run, so neither login refreshes
const EXPIRES_AT: i64 = 4_102_444_800;
const CHATGPT_BASE: &str = "http://chatgpt.test";
const COPILOT_ENDPOINT: &str = "http://copilot.test";
const COPILOT_ENV_BASE: &str = "http://copilot-env.test";
const COMPLETED: &str = concat!(
    r#"data: {"type":"response.completed","response":"#,
    r#"{"id":"resp_1","created_at":1700000000,"object":"response","output":[]}}"#,
);

struct Subscriptions {
    root: tempfile::TempDir,
    secrets: LiveSecrets,
    runtime: SubscriptionRuntime,
    client: ProxiedClient,
}

impl Subscriptions {
    fn copilot_key_file(&self) -> PathBuf {
        self.root.path().join("copilot/api-key.json")
    }
}

fn chatgpt_record(token: &str, account: &str) -> String {
    format!(
        "{{\"access_token\":\"{token}\",\"refresh_token\":\"refresh-token\",\"expires_at\":{EXPIRES_AT},\"account_id\":\"{account}\"}}"
    )
}

fn copilot_record(token: &str, endpoint: &str) -> String {
    format!(
        "{{\"token\":\"{token}\",\"expires_at\":{EXPIRES_AT},\"endpoints\":{{\"api\":\"{endpoint}\"}}}}"
    )
}

fn path_text(path: &Path) -> String {
    path.to_str().expect("a UTF-8 path").to_owned()
}

fn seed_token_dirs(root: &Path) -> (PathBuf, PathBuf) {
    let chatgpt = root.join("chatgpt");
    let copilot = root.join("copilot");
    fs::create_dir_all(&chatgpt).expect("the ChatGPT token dir");
    fs::create_dir_all(&copilot).expect("the Copilot token dir");
    fs::write(
        chatgpt.join("auth.json"),
        chatgpt_record("chatgpt-token", "acct-1"),
    )
    .expect("the ChatGPT auth file");
    fs::write(
        copilot.join("api-key.json"),
        copilot_record("copilot-token", COPILOT_ENDPOINT),
    )
    .expect("the Copilot key file");
    (chatgpt, copilot)
}

fn subscriptions_for(chatgpt_base: &str) -> Subscriptions {
    let root = tempfile::tempdir().expect("a temp dir");
    let (chatgpt_dir, copilot_dir) = seed_token_dirs(root.path());
    let environment = BTreeMap::from([
        (String::from("CHATGPT_TOKEN_DIR"), path_text(&chatgpt_dir)),
        (
            String::from("GITHUB_COPILOT_TOKEN_DIR"),
            path_text(&copilot_dir),
        ),
        (String::from("CHATGPT_API_BASE"), chatgpt_base.to_owned()),
        (
            String::from("GITHUB_COPILOT_API_BASE"),
            String::from(COPILOT_ENV_BASE),
        ),
    ]);
    let config: Config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("{}")
    .expect("an empty config");
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("a proxy policy");
    let client = ProxiedClient::outbound(&Arc::new(policy)).expect("a proxied client");
    let runtime = SubscriptionRuntime::new(&config, &client);
    Subscriptions {
        root,
        secrets: LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(AsyncMutex::new(environment)),
        },
        runtime,
        client,
    }
}

fn subscriptions() -> Subscriptions {
    subscriptions_for(CHATGPT_BASE)
}

fn provider<'env>(
    subscriptions: &'env Subscriptions,
    name: &str,
    copilot_native: bool,
) -> ResponsesProviderConfig<'env> {
    let configs = ResponsesConfigs {
        secrets: &subscriptions.secrets,
        subscription: &subscriptions.runtime,
        copilot_native,
        normalize: Ok,
    };
    configs
        .create_config(&ConfigRequest {
            model: "test-model",
            provider: name,
            api_base: None,
            model_info: &JsonValue::Null,
        })
        .expect("the provider binding exists")
}

fn headers(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[test]
fn the_lookup_answers_chatgpt_always_and_copilot_only_when_native() {
    let subscriptions = subscriptions();
    let plain = ResponsesConfigs {
        secrets: &subscriptions.secrets,
        subscription: &subscriptions.runtime,
        copilot_native: false,
        normalize: Ok,
    };
    let chatgpt = plain
        .responses_api_config("test-model", "chatgpt", None)
        .expect("chatgpt is native without a gate");
    assert!(!chatgpt.encrypted_agent_messages);
    assert!(
        plain
            .responses_api_config("test-model", "github_copilot", None)
            .is_none()
    );
    let native = ResponsesConfigs {
        secrets: &subscriptions.secrets,
        subscription: &subscriptions.runtime,
        copilot_native: true,
        normalize: Ok,
    };
    let copilot = native
        .responses_api_config("test-model", "github_copilot", None)
        .expect("the gate made Copilot native");
    assert!(!copilot.encrypted_agent_messages);
    assert!(
        native
            .responses_api_config("test-model", "anthropic", None)
            .is_none()
    );
}

#[tokio::test]
async fn the_chatgpt_url_appends_responses_and_an_explicit_base_wins() {
    let subscriptions = subscriptions();
    let config = provider(&subscriptions, "chatgpt", false);
    let mut params = CreateParams::default();
    assert_eq!(
        config.complete_url(&params).await.expect("the login base"),
        "http://chatgpt.test/responses"
    );
    params.api_base = Some(String::from("http://explicit.test/v1/"));
    assert_eq!(
        config
            .complete_url(&params)
            .await
            .expect("the explicit base"),
        "http://explicit.test/v1/responses"
    );
}

#[tokio::test]
async fn the_copilot_url_prefers_explicit_then_cached_then_the_environment() {
    let subscriptions = subscriptions();
    let config = provider(&subscriptions, "github_copilot", true);
    let mut params = CreateParams::default();
    assert_eq!(
        config
            .complete_url(&params)
            .await
            .expect("the cached endpoint"),
        "http://copilot.test/responses"
    );
    params.api_base = Some(String::from("http://explicit.test/v1/"));
    assert_eq!(
        config
            .complete_url(&params)
            .await
            .expect("the explicit base"),
        "http://explicit.test/v1/responses"
    );
    params.api_base = Some(String::new());
    assert_eq!(
        config
            .complete_url(&params)
            .await
            .expect("the empty base falls back"),
        "http://copilot.test/responses"
    );
    params.api_base = None;
    fs::write(
        subscriptions.copilot_key_file(),
        format!("{{\"token\":\"copilot-token\",\"expires_at\":{EXPIRES_AT}}}"),
    )
    .expect("a record without endpoints");
    assert_eq!(
        config
            .complete_url(&params)
            .await
            .expect("the environment base"),
        "http://copilot-env.test/responses"
    );
}

#[tokio::test]
async fn chatgpt_headers_carry_the_login_under_the_caller_headers() {
    let subscriptions = subscriptions();
    let config = provider(&subscriptions, "chatgpt", false);
    let caller = headers(&[("originator", "caller-originator"), ("x-caller", "yes")]);
    let merged = config
        .validate_environment(caller, "gpt-5", &CreateParams::default())
        .await
        .expect("the login token");
    assert_eq!(merged["Authorization"], "Bearer chatgpt-token");
    assert_eq!(merged["ChatGPT-Account-Id"], "acct-1");
    assert_eq!(merged["accept"], "text/event-stream");
    assert_eq!(merged["originator"], "caller-originator");
    assert_eq!(merged["x-caller"], "yes");
    assert!(merged.contains_key("session_id"));
    assert!(merged.contains_key("user-agent"));
}

#[tokio::test]
async fn copilot_headers_put_the_defaults_under_the_caller_headers() {
    let subscriptions = subscriptions();
    let config = provider(&subscriptions, "github_copilot", true);
    let caller = headers(&[("user-agent", "caller-agent"), ("x-caller", "yes")]);
    let merged = config
        .validate_environment(caller, "gpt-5.3-codex", &CreateParams::default())
        .await
        .expect("the stored key");
    assert_eq!(merged["Authorization"], "Bearer copilot-token");
    assert_eq!(merged["copilot-integration-id"], "vscode-chat");
    assert_eq!(merged["user-agent"], "caller-agent");
    assert_eq!(merged["x-caller"], "yes");
    assert!(merged.contains_key("x-request-id"));
    assert!(!merged.contains_key("X-Initiator"));
}

#[tokio::test]
async fn an_empty_copilot_key_answers_missing_key_at_401() {
    let subscriptions = subscriptions();
    fs::write(
        subscriptions.copilot_key_file(),
        copilot_record("", COPILOT_ENDPOINT),
    )
    .expect("an empty key record");
    let config = provider(&subscriptions, "github_copilot", true);
    let failure = config
        .validate_environment(Headers::new(), "gpt-5.3-codex", &CreateParams::default())
        .await
        .expect_err("the empty key is refused");
    let exception = failure
        .source
        .downcast_ref::<BaseLlmException>()
        .expect("the leaf's status carrier");
    assert_eq!(exception.status_code, 401);
    assert!(
        exception
            .message
            .contains("GitHub Copilot API key is required"),
        "{}",
        exception.message
    );
}

#[tokio::test]
async fn the_chatgpt_body_forces_store_false_and_stream_true() {
    let subscriptions = subscriptions();
    let config = provider(&subscriptions, "chatgpt", false);
    let params = CreateParams::default();
    let merged = config
        .validate_environment(Headers::new(), "gpt-5", &params)
        .await
        .expect("the login token");
    let input = ResponsesInput::Text(String::from("hello"));
    let optional = Object::new();
    let body = config
        .transform_request(&CreateTransformRequest {
            model: "gpt-5",
            input: &input,
            optional_params: &optional,
            params: &params,
            headers: &merged,
        })
        .expect("the Codex body");
    assert_eq!(body.get("store"), Some(&BodyJson::Bool(false)));
    assert_eq!(body.get("stream"), Some(&BodyJson::Bool(true)));
    assert_eq!(
        body.get("model"),
        Some(&BodyJson::Text(String::from("gpt-5")))
    );
    assert!(body.contains_key("instructions"));
    let Some(BodyJson::List(include)) = body.get("include") else {
        panic!("expected the include list");
    };
    assert!(include.iter().any(|item| matches!(
        item,
        BodyJson::Text(text) if text == "reasoning.encrypted_content"
    )));
}

#[test]
fn the_copilot_body_is_the_shared_preparation() {
    let subscriptions = subscriptions();
    let config = provider(&subscriptions, "github_copilot", true);
    let params = CreateParams::default();
    let input = ResponsesInput::Text(String::from("hello"));
    let optional = Object::new();
    let body = config
        .transform_request(&CreateTransformRequest {
            model: "gpt-5.3-codex",
            input: &input,
            optional_params: &optional,
            params: &params,
            headers: &Headers::new(),
        })
        .expect("the shared body");
    assert_eq!(
        body.get("model"),
        Some(&BodyJson::Text(String::from("gpt-5.3-codex")))
    );
    assert!(body.contains_key("input"));
    assert!(!body.contains_key("store"));
}

fn wire_headers(values: &Headers) -> HttpHeaders {
    let mut map = HttpHeaders::new();
    for (name, value) in values {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    map
}

fn reply_headers(values: &HttpHeaders) -> IndexMap<String, String> {
    values
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().expect("a text header").to_owned(),
            )
        })
        .collect()
}

struct Sink;

impl LogSink for Sink {
    fn emit(&self, _record: LogRecord) {}
}

struct Logging {
    redactor: Redactor,
    sink: Sink,
    state: LoggingState,
    now: DateTime<FixedOffset>,
}

impl Logging {
    fn new() -> Self {
        let init: LoggingInit = serde_json::from_str(
            r#"{"model":"gpt-5","call_type":"responses","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1","litellm_trace_id":"trace-1"}"#,
        )
        .expect("the logging init");
        let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor");
        let state = LoggingState::new(
            init,
            CorrelationSetup {
                context: &mut CorrelationContext::default(),
                settings: CorrelationSettings::default(),
            },
            &redactor,
            || String::from("generated"),
            Duration::default,
        )
        .expect("the logging state");
        Self {
            redactor,
            sink: Sink,
            state,
            now: DateTime::parse_from_rfc3339("2026-01-01T00:00:05+00:00").expect("the clock"),
        }
    }

    fn transform<C>(
        &mut self,
        config: &C,
        status: u16,
        reply_headers: &IndexMap<String, String>,
        text: &str,
    ) -> ResponsesReply
    where
        C: CreateConfig,
    {
        let sink: &dyn LogSink = &self.sink;
        let env = PrePostEnv {
            debug: DebugSettings::default(),
            globals: GlobalFlags::default(),
            decision: Decision {
                content: false,
                key_info: false,
            },
            redactor: &self.redactor,
            log: sink,
            input_callbacks: &[],
            sentry: None,
            logger_fn: None,
            now: self.now,
        };
        config
            .transform_response(
                &RawResponse {
                    status,
                    headers: reply_headers,
                    text,
                },
                &mut self.state,
                &env,
            )
            .expect("the reply transforms")
    }
}

struct ChatGptExchange {
    received: CapturedRequest,
    answer: UpstreamResponse,
}

async fn chatgpt_exchange(upstream: Serving) -> ChatGptExchange {
    let base = format!("http://{}", upstream.address);
    let subscriptions = subscriptions_for(&base);
    let provider = provider(&subscriptions, "chatgpt", false);
    let params = CreateParams::default();
    let merged = provider
        .validate_environment(Headers::new(), "gpt-5", &params)
        .await
        .expect("the login token");
    let url = provider
        .complete_url(&params)
        .await
        .expect("the login base");
    let input = ResponsesInput::Text(String::from("hello"));
    let optional = Object::new();
    let body = provider
        .transform_request(&CreateTransformRequest {
            model: "gpt-5",
            input: &input,
            optional_params: &optional,
            params: &params,
            headers: &merged,
        })
        .expect("the Codex body");
    let request = CreateRequest {
        method: Method::POST,
        url: Url::parse(&url).expect("the request URL"),
        headers: wire_headers(&merged),
        body: RequestBody::Json(serde_json::to_vec(&body).expect("the body serializes")),
        timeout: Duration::from_secs(30),
    };
    let sent = CreateTransport::send(&subscriptions.client, request, false)
        .await
        .expect("the fixture answers");
    let SentReply::Buffered(answer) = sent else {
        panic!("the fixture answers in one body");
    };
    let received = upstream.finish().expect("the fixture received the request");
    ChatGptExchange { received, answer }
}

#[tokio::test]
async fn the_chatgpt_request_reaches_the_upstream_with_the_codex_body() {
    let serving = serve(
        reply(
            "200 OK",
            &[("content-type", "text/event-stream")],
            COMPLETED,
        ),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let exchange = chatgpt_exchange(serving).await;
    assert!(
        exchange
            .received
            .line
            .starts_with("POST /responses HTTP/1.1")
    );
    let head = exchange.received.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer chatgpt-token"),
        "{}",
        exchange.received.head
    );
    assert!(
        head.contains("chatgpt-account-id: acct-1"),
        "{}",
        exchange.received.head
    );
    assert!(
        exchange.received.body.contains("\"store\":false"),
        "{}",
        exchange.received.body
    );
    assert!(
        exchange.received.body.contains("\"stream\":true"),
        "{}",
        exchange.received.body
    );
}

#[tokio::test]
async fn the_chatgpt_sse_body_becomes_one_response() {
    let serving = serve(
        reply(
            "200 OK",
            &[("content-type", "text/event-stream")],
            COMPLETED,
        ),
        Duration::ZERO,
    )
    .expect("the fixture serves");
    let exchange = chatgpt_exchange(serving).await;
    let subscriptions = subscriptions();
    let provider = provider(&subscriptions, "chatgpt", false);
    let text = from_utf8(&exchange.answer.body).expect("the reply text");
    let mut logging = Logging::new();
    let transformed = logging.transform(
        &provider,
        exchange.answer.status,
        &reply_headers(&exchange.answer.headers),
        text,
    );
    let ReplyBody::Typed(response) = transformed.response else {
        panic!("the completed event holds one response");
    };
    assert_eq!(response.id, "resp_1");
}

fn event(pairs: &[(&str, Json)]) -> IndexMap<String, Json> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect()
}

#[test]
fn each_copilot_stream_gets_its_own_item_id_map() {
    let subscriptions = subscriptions();
    let config = provider(&subscriptions, "github_copilot", true);
    let mut first = config.stream_item_ids().expect("a Copilot map");
    let mut second = config.stream_item_ids().expect("a fresh Copilot map");
    let added = event(&[
        (
            "type",
            Json::Text(String::from("response.output_item.added")),
        ),
        ("output_index", Json::Number(Number::from(0_i32))),
        (
            "item",
            Json::Object(event(&[("id", Json::Text(String::from("item_a")))])),
        ),
    ]);
    let untouched = event(&[
        (
            "type",
            Json::Text(String::from("response.output_text.delta")),
        ),
        ("output_index", Json::Number(Number::from(0_i32))),
        ("item_id", Json::Text(String::from("foreign"))),
    ]);
    let added_answer = first.normalize(added);
    assert_eq!(
        added_answer.get("type"),
        Some(&Json::Text(String::from("response.output_item.added")))
    );
    let second_answer = second.normalize(untouched.clone());
    assert_eq!(
        second_answer.get("item_id"),
        Some(&Json::Text(String::from("foreign"))),
        "a second stream starts with no anchors"
    );
    let first_answer = first.normalize(untouched);
    assert_eq!(
        first_answer.get("item_id"),
        Some(&Json::Text(String::from("item_a")))
    );
}

#[test]
fn only_the_copilot_binding_answers_a_stream_item_id_map() {
    let subscriptions = subscriptions();
    assert!(
        provider(&subscriptions, "chatgpt", false)
            .stream_item_ids()
            .is_none()
    );
    assert!(
        provider(&subscriptions, "openai", false)
            .stream_item_ids()
            .is_none()
    );
}

#[test]
fn the_copilot_binding_ignores_the_token_minimum() {
    let subscriptions = subscriptions();
    let mut params = Params::new();
    params.insert(
        String::from("max_output_tokens"),
        JsonValue::Number(Number::from(15_i32)),
    );
    let copilot = provider(&subscriptions, "github_copilot", true);
    let kept = copilot
        .map_params(&params, "gpt-5.3-codex", false)
        .expect("the mapped params");
    assert_eq!(
        kept.get("max_output_tokens"),
        Some(&JsonValue::Number(Number::from(15_i32)))
    );
    let chatgpt = provider(&subscriptions, "chatgpt", false);
    let clamped = chatgpt
        .map_params(&params, "gpt-5", false)
        .expect("the mapped params");
    assert_eq!(
        clamped.get("max_output_tokens"),
        Some(&JsonValue::Number(Number::from(16_i32)))
    );
}
