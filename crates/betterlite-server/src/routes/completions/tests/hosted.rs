use super::*;
use crate::app::inference::evals::tests::capture;
use crate::proxy_logging::testing::TestProxyLogging;
use crate::routes::chat::call_hooks::tests::posted;
use crate::routes::embeddings::tests::router_logging_calls::routed_app;
use crate::server::chat_setup::entry::RowInputs;
use crate::state::azure_runtime;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::{
    error::FixtureError,
    reply::reply,
    request::Request as Captured,
    server::{Serving, serve as serve_http},
};
use betterlite_models::{decisions::Json, model_registration::JsonObject, source::CatalogStore};
use rstest::rstest;

mod azure;
mod overrides;

const HOSTED_CHAT_STREAM: &str = concat!(
    "data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"upstream\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);
const HOSTED_CHAT_REPLY: &str = r#"{"id":"chat-reply","object":"chat.completion","created":1,"model":"upstream","choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const HOSTED_CHAT_STREAM_WITH_USAGE: &str = concat!(
    "data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"upstream\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n",
    "data: [DONE]\n\n",
);
pub(super) const HOSTED_TEXT_REPLY: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1,"model":"upstream","choices":[{"text":"answer","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

fn assert_hosted_credential(sent: &str) {
    let (headers, body) = sent.split_once("\r\n\r\n").unwrap();
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("x-tenant-token: hosted-credential")
    );
    assert!(!body.contains("hosted-credential"));
}

#[rstest]
#[case::literal(", base_model: 'openai/gpt-oss-20b'", "")]
#[case::environment(", base_model: 'os.environ/TEXT_BASE_MODEL'", "")]
#[case::metadata("", "    model_info: {base_model: 'os.environ/TEXT_BASE_MODEL'}\n")]
#[case::direct_wins(
    ", base_model: 'openai/gpt-oss-20b'",
    "    model_info: {base_model: other}\n"
)]
#[tokio::test]
async fn configured_base_model_supports_reasoning_on_a_hosted_model(
    #[case] hint: &str,
    #[case] info: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: together_ai/custom{hint}, api_base: 'http://{address}/v1', api_key: oracle-key}}\n{info}"
    );
    let loaded = ConfigLoader {
        lookup: BTreeMap::from([(
            "TEXT_BASE_MODEL".to_owned(),
            "openai/gpt-oss-20b".to_owned(),
        )]),
    }
    .load(&source)
    .expect("hosted config");
    let result = answered(
        state_for(&loaded),
        listener,
        "/v1/completions",
        r#"{"model":"hosted-text","prompt":"hello","reasoning_effort":"low"}"#,
        (200, HOSTED_TEXT_REPLY),
    )
    .await;
    assert_eq!(result.status, StatusCode::OK, "{}", result.raw);
    assert!(result.sent.contains(r#""model":"custom""#));
    assert!(!result.sent.contains("base_model"));
}

#[test]
fn dynamic_deployment_preserves_configured_base_model() {
    let loaded = config(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {model: together_ai/custom, api_key: oracle-key}\n",
    );
    let rows = RowInputs::new(
        &loaded,
        BTreeMap::new(),
        Arc::new(CatalogStore::bundled()),
        Arc::new(azure_runtime::build(&loaded)),
    );
    let params = JsonObject::from([(
        "base_model".to_owned(),
        Json::Text("openai/gpt-oss-20b".to_owned()),
    )]);
    let resolved = rows.resolve(&loaded.model_list[0], &params).unwrap();
    assert_eq!(resolved.base_model, params.get("base_model").cloned());
}

#[rstest]
#[case::direct(r#""base_model":"openai/gpt-oss-20b""#)]
#[case::metadata(r#""model_info":{"base_model":"openai/gpt-oss-20b"}"#)]
#[tokio::test]
async fn caller_base_model_supports_reasoning_on_a_hosted_model(#[case] hint: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: together_ai/custom, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let request_body = format!(
        r#"{{"model":"hosted-text","prompt":"hello","reasoning_effort":"low","extra_headers":{{"Authorization":"Bearer caller-credential"}},{hint}}}"#
    );
    let answer = answered(
        state_for(&config(&source)),
        listener,
        "/v1/completions",
        &request_body,
        (200, HOSTED_TEXT_REPLY),
    )
    .await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.raw);
    let (headers, body) = answer.sent.split_once("\r\n\r\n").unwrap();
    assert!(
        headers
            .to_ascii_lowercase()
            .contains("authorization: bearer caller-credential")
    );
    assert!(body.contains(r#""model":"custom""#));
    assert!(!body.contains("caller-credential"));
    assert!(!body.contains("base_model"));
}

pub(super) async fn exchange(
    app: Router,
    request: Request<Body>,
    upstream: Serving,
) -> Result<Captured, String> {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let sent = capture(upstream).await;
    if status == StatusCode::BAD_REQUEST {
        assert!(matches!(sent, Err(FixtureError::NoRequest)));
        return Err(String::from_utf8(body.to_vec()).unwrap());
    }
    assert_eq!(status, StatusCode::OK, "{body:?}");
    Ok(sent.unwrap())
}

#[tokio::test]
async fn chat_bridge_keeps_text_credentials_in_headers() {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_TEXT_REPLY,
    );
    let upstream = serve_http(response, Duration::ZERO).unwrap();
    let (app, _state, _test) = routed_app(
        "text-completion-openai/gpt-3.5-turbo-instruct",
        upstream.address,
        "",
    )
    .await;
    let request = posted(
        "/v1/chat/completions",
        r#"{"model":"routed","messages":[{"role":"user","content":"hello"}],"extra_headers":{"Authorization":"Bearer bridge-credential"}}"#,
    );
    let sent = exchange(app, request, upstream).await.unwrap();
    assert!(sent.line.starts_with("POST /v1/completions "));
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer bridge-credential")
    );
    assert!(sent.body.contains(r#""prompt":"hello""#));
    assert!(!sent.body.contains("bridge-credential"));
}

#[tokio::test]
async fn hooked_gateway_rejects_forbidden_text_affinity() {
    let response = reply("200 OK", &[], HOSTED_TEXT_REPLY);
    let upstream = serve_http(response, Duration::ZERO).unwrap();
    let (app, _state, _test) =
        routed_app("openai/gpt-3.5-turbo-instruct", upstream.address, "").await;
    let request = posted(
        "/v1/completions",
        r#"{"model":"routed","prompt":"hello","provider_affinity_header":"Authorization","session_id":"stable"}"#,
    );
    let Err(body) = exchange(app, request, upstream).await else {
        panic!("forbidden affinity header reached the provider")
    };
    assert!(body.contains("provider_affinity_header cannot be"));
}

#[rstest]
#[case::default_routes("")]
#[case::public("general_settings:\n  public_routes: ['/v1/completions']\n")]
#[tokio::test]
async fn hooked_gateway_forwards_scoped_headers_and_text_affinity(#[case] settings: &str) {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_TEXT_REPLY,
    );
    let upstream = serve_http(response, Duration::ZERO).unwrap();
    let (app, _state, _test) =
        routed_app("openai/gpt-3.5-turbo-instruct", upstream.address, settings).await;
    let request = posted(
        "/v1/completions",
        r#"{"model":"routed","prompt":"hello","provider_affinity_header":"x-session","session_id":"stable","extra_headers":{"x-scope":"extra"},"provider_specific_header":[{"custom_llm_provider":"text-completion-openai","extra_headers":{"x-scope":"scoped"}},{"custom_llm_provider":"fireworks_ai","extra_headers":{"x-scope":"wrong"}}]}"#,
    );
    let sent = exchange(app, request, upstream).await.unwrap();
    let headers = sent.head.to_ascii_lowercase();
    assert!(headers.contains("x-session: stable"));
    assert!(headers.contains("x-scope: scoped"));
    assert!(!headers.contains("x-scope: extra"));
    assert!(!headers.contains("x-scope: wrong"));
    assert!(!sent.body.contains("provider_specific_header"));
}

#[rstest]
#[case::default_routes("")]
#[case::public("general_settings:\n  public_routes: ['/v1/completions']\n")]
#[tokio::test]
async fn routed_text_ignores_model_info(#[case] settings: &str) {
    let response = reply("200 OK", &[], HOSTED_TEXT_REPLY);
    let upstream = serve_http(response, Duration::ZERO).unwrap();
    let (app, _state, _test) = routed_app("together_ai/other", upstream.address, settings).await;
    let request = posted(
        "/v1/completions",
        r#"{"model":"routed","prompt":"hello","model_info":{"base_model":"openai/gpt-oss-20b"},"reasoning_effort":"low"}"#,
    );
    let Err(answer) = exchange(app, request, upstream).await else {
        panic!("caller model_info enabled unsupported reasoning")
    };
    let body: JsonValue = serde_json::from_str(&answer).unwrap();
    assert_eq!(body["error"]["type"], "None");
    assert_eq!(body["error"]["code"], "400");
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("reasoning_effort")
    );
}

#[rstest]
#[case::deployment("openai/gpt-oss-20b", r#""model_info":{"base_model":"other"}"#)]
#[case::caller("other", r#""base_model":"openai/gpt-oss-20b""#)]
#[tokio::test]
async fn hooked_gateway_base_model_precedence(#[case] configured: &str, #[case] supplied: &str) {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_TEXT_REPLY,
    );
    let upstream = serve_http(response, Duration::ZERO).unwrap();
    let extra = format!("    model_info: {{base_model: '{configured}'}}\n");
    let (app, _state, _test) = routed_app("together_ai/other", upstream.address, &extra).await;
    let body =
        format!(r#"{{"model":"routed","prompt":"hello","reasoning_effort":"low",{supplied}}}"#);
    let answer = exchange(app, posted("/v1/completions", &body), upstream)
        .await
        .unwrap();
    let sent: JsonValue = serde_json::from_str(&answer.body).unwrap();
    assert_eq!(sent["model"], "other");
    assert!(sent.get("model_info").is_none());
    assert!(sent.get("base_model").is_none());
}

#[tokio::test]
async fn hooked_gateway_accepts_fireworks_text_options() {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_TEXT_REPLY,
    );
    let upstream = serve_http(response, Duration::ZERO).unwrap();
    let model = "fireworks_ai/accounts/fireworks/models/deepseek-v3p1";
    let (app, _state, _test) = routed_app(model, upstream.address, "").await;
    let request = posted(
        "/v1/completions",
        r#"{"model":"routed","prompt":"hello","drop_params":false,"chat_template_kwargs":{"enable_thinking":false},"reasoning_history":"preserve"}"#,
    );
    let answer = exchange(app, request, upstream).await.unwrap();
    let payload: JsonValue = serde_json::from_str(&answer.body).unwrap();
    assert_eq!(payload["reasoning_effort"], "none");
    assert_eq!(payload["reasoning_history"], "preserve");
    assert!(payload.get("chat_template_kwargs").is_none());
}

#[rstest]
#[case::groq("groq", "groq/llama-3.1-8b-instant")]
#[case::perplexity("perplexity", "perplexity/sonar")]
#[tokio::test]
async fn bridged_text_completions(#[case] name: &str, #[case] model: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: {model}, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let answered = answered(
        state_for(&config(&source)),
        listener,
        "/v1/completions",
        r#"{"model":"hosted-text","prompt":"hello","extra_headers":{"x-tenant-token":"hosted-credential"}}"#,
        (200, HOSTED_CHAT_REPLY),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK, "{name}: {}", answered.raw);
    assert_eq!(answered.body.object.as_deref(), Some("text_completion"));
    assert_eq!(
        answered
            .body
            .choices
            .first()
            .and_then(|choice| choice.text.as_deref()),
        Some("answer"),
        "{name}"
    );
    assert!(answered.sent.contains("/chat/completions"), "{name}");
    assert_hosted_credential(&answered.sent);
    assert!(
        !answered.sent.contains("\"stream\""),
        "{name}: {}",
        answered.sent
    );
}

#[rstest]
#[case::groq("groq", "groq/llama-3.1-8b-instant", Some(false))]
#[case::perplexity("perplexity", "perplexity/sonar", None)]
#[tokio::test]
async fn named_text_streams_keep_their_rule(
    #[case] name: &str,
    #[case] model: &str,
    #[case] named: Option<bool>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: {model}, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let answered = answered(
        state_for(&config(&source)),
        listener,
        "/v1/completions",
        r#"{"model":"hosted-text","prompt":"hello","stream":false}"#,
        (200, HOSTED_CHAT_REPLY),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK, "{name}: {}", answered.raw);
    match named {
        Some(value) => assert!(
            answered.sent.contains(&format!("\"stream\":{value}")),
            "{name}: {}",
            answered.sent
        ),
        None => assert!(
            !answered.sent.contains("\"stream\""),
            "{name}: {}",
            answered.sent
        ),
    }
}

#[rstest]
#[case::fireworks(
    "fireworks_ai",
    "fireworks_ai/accounts/fireworks/models/llama-v3p1-8b-instruct",
    "\"model\":\"accounts/fireworks/models/llama-v3p1-8b-instruct\"",
    "\"response_format\":{"
)]
#[case::together(
    "together_ai",
    "together_ai/meta-llama/Llama-3.3-70B-Instruct-Turbo",
    "\"model\":\"meta-llama/Llama-3.3-70B-Instruct-Turbo\"",
    "\"guided_json\":{\"type\":\"object\"}"
)]
#[tokio::test]
async fn text_endpoint_platforms_reach_the_text_endpoint(
    #[case] name: &str,
    #[case] model: &str,
    #[case] sent_model: &str,
    #[case] guided: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: {model}, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let answered = answered(
        state_for(&config(&source)),
        listener,
        "/v1/completions",
        r#"{"model":"hosted-text","prompt":"hello","guided_json":{"type":"object"}}"#,
        (200, HOSTED_TEXT_REPLY),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK, "{name}: {}", answered.raw);
    assert_eq!(answered.body.object.as_deref(), Some("text_completion"));
    assert_eq!(
        answered
            .body
            .choices
            .first()
            .and_then(|choice| choice.text.as_deref()),
        Some("answer"),
        "{name}"
    );
    assert!(
        answered.sent.starts_with("POST /v1/completions "),
        "{name}: {}",
        answered.sent
    );
    assert!(
        answered.sent.contains(sent_model),
        "{name}: {}",
        answered.sent
    );
    assert!(
        answered.sent.contains("\"prompt\":\"hello\""),
        "{name}: {}",
        answered.sent
    );
    // the SDK spreads extra_body into the JSON body, so the guided param or its Fireworks translation sits at the top level
    assert!(answered.sent.contains(guided), "{name}: {}", answered.sent);
    assert!(
        !answered.sent.contains("extra_body"),
        "{name}: {}",
        answered.sent
    );
}

#[rstest]
#[case::groq("groq", "groq/llama-3.1-8b-instant")]
#[case::perplexity("perplexity", "perplexity/sonar")]
#[case::nvidia_nim("nvidia_nim", "nvidia_nim/nvidia/nemotron-4-340b-instruct")]
#[case::cloudflare("cloudflare", "cloudflare/@cf/meta/llama-3.1-8b-instruct")]
#[tokio::test]
async fn hosted_text_completion_streams_use_the_gateway_runtime(
    #[case] name: &str,
    #[case] model: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: {model}, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let loaded = ConfigLoader {
        lookup: BTreeMap::from([(String::from("CLOUDFLARE_ACCOUNT_ID"), String::from("acct"))]),
    }
    .load(&source)
    .expect("hosted config");
    let state = state_for(&loaded);
    let answered = answered(
        state,
        listener,
        "/v1/completions",
        r#"{"model":"hosted-text","prompt":"hello","stream":true,"extra_headers":{"x-tenant-token":"hosted-credential"}}"#,
        (200, HOSTED_CHAT_STREAM),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK, "{name}: {}", answered.raw);
    assert!(answered.raw.contains("answer"), "{name}: {}", answered.raw);
    assert_hosted_credential(&answered.sent);
    assert!(
        answered.sent.contains("/chat/completions"),
        "{name}: {}",
        answered.sent
    );
    assert!(
        answered.sent.contains("\"stream\":true"),
        "{name}: {}",
        answered.sent
    );
}

#[rstest]
#[case::perplexity("perplexity", "perplexity/sonar")]
#[case::nvidia_nim("nvidia_nim", "nvidia_nim/nvidia/nemotron-4-340b-instruct")]
#[tokio::test]
async fn hosted_text_completion_streams_carry_usage_when_asked(
    #[case] name: &str,
    #[case] model: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-text\n    litellm_params: {{model: {model}, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let answered = answered(
        state_for(&config(&source)),
        listener,
        "/v1/completions",
        r#"{"model":"hosted-text","prompt":"hello","stream":true,"stream_options":{"include_usage":true}}"#,
        (200, HOSTED_CHAT_STREAM_WITH_USAGE),
    )
    .await;
    assert_eq!(answered.status, StatusCode::OK, "{name}: {}", answered.raw);
    assert!(
        answered.raw.contains("\"usage\":{"),
        "{name}: {}",
        answered.raw
    );
}

// main.py's inception branch moves the OpenAI text call to the /fim base with the deployment's own key
#[rstest]
#[case::v1(
    "/v1/completions",
    r#"{"model":"hosted-fim","prompt":"def f(","suffix":"return 1"}"#
)]
#[case::streamed(
    "/completions",
    r#"{"model":"hosted-fim","prompt":"def f(","suffix":"return 1","stream":true}"#
)]
#[tokio::test]
async fn inception_fim_reaches_the_fim_endpoint(#[case] path: &str, #[case] body: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("listener");
    let address = listener.local_addr().expect("address");
    let source = format!(
        "model_list:\n  - model_name: hosted-fim\n    litellm_params: {{model: text-completion-inception/mercury-coder, api_base: 'http://{address}/v1', api_key: oracle-key}}\n"
    );
    let answered = answered(
        state_for(&config(&source)),
        listener,
        path,
        body,
        (200, HOSTED_TEXT_REPLY),
    )
    .await;
    assert!(
        answered.sent.starts_with("POST /v1/fim/completions "),
        "{path}: {}",
        answered.sent
    );
    assert!(
        answered
            .sent
            .to_ascii_lowercase()
            .contains("authorization: bearer oracle-key"),
        "{path}: {}",
        answered.sent
    );
    assert!(
        answered.sent.contains("\"model\":\"mercury-coder\""),
        "{path}: {}",
        answered.sent
    );
    assert!(
        answered.sent.contains("\"suffix\":\"return 1\""),
        "{path}: {}",
        answered.sent
    );
}

#[rstest]
#[case::unmatched("fireworks_ai", 255, 1, true)]
#[case::too_many_unmatched("fireworks_ai", 256, 1, false)]
#[case::unmatched_bytes("fireworks_ai", 1, 65495, true)]
#[case::too_large_unmatched("fireworks_ai", 1, 65496, false)]
#[case::overrides("text-completion-openai", 255, 1, true)]
#[case::too_many_overrides("text-completion-openai", 256, 1, false)]
#[case::override_bytes("text-completion-openai", 1, 65475, true)]
#[case::too_large_overrides("text-completion-openai", 1, 65476, false)]
#[tokio::test]
async fn gateway_text_scope_limits(
    #[case] provider: &str,
    #[case] repeats: usize,
    #[case] size: usize,
    #[case] accepted: bool,
) {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        HOSTED_TEXT_REPLY,
    );
    let upstream = serve_http(response, Duration::ZERO).unwrap();
    let (app, _state, _test) =
        routed_app("openai/gpt-3.5-turbo-instruct", upstream.address, "").await;
    let scope = |value: &str| {
        format!(r#"{{"custom_llm_provider":"{provider}","extra_headers":{{"x-scope":"{value}"}}}}"#)
    };
    let mut scopes = vec![scope(&"x".repeat(size)); repeats];
    scopes.push(scope("end"));
    let entries = scopes.join(",");
    let body =
        format!(r#"{{"model":"routed","prompt":"hello","provider_specific_header":[{entries}]}}"#);
    let result = exchange(app, posted("/v1/completions", &body), upstream).await;
    if accepted {
        let headers = result.unwrap().head.to_ascii_lowercase();
        assert_eq!(
            headers.contains("x-scope: end"),
            provider == "text-completion-openai"
        );
    } else {
        let Err(message) = result else {
            panic!("oversized scoped headers reached the provider")
        };
        assert!(message.contains("provider_specific_header"));
    }
}

pub(super) const TEXT_OPENAI: &str = "text-completion-openai/gpt-3.5-turbo-instruct";

// the stepped app runs the proxy hooks and the bare router skips them, over the same deployment
async fn text_exchange(
    route: &str,
    model: &str,
    extra: &str,
    body: &str,
    upstream: &str,
) -> (Result<Captured, String>, TestProxyLogging) {
    let kind = if upstream.starts_with("data:") {
        "text/event-stream"
    } else {
        "application/json"
    };
    let response = reply("200 OK", &[("content-type", kind)], upstream);
    let served = serve_http(response, Duration::ZERO).unwrap();
    let (app, state, test) = routed_app(model, served.address, extra).await;
    let router = match route {
        "bare" => routes(&state),
        _ => app,
    };
    let result = exchange(router, posted("/v1/completions", body), served).await;
    (result, test)
}

pub(super) fn sent_json(result: Result<Captured, String>) -> JsonValue {
    serde_json::from_str(&result.unwrap().body).unwrap()
}

#[rstest]
#[case::deployment("", 2)]
#[case::caller(r#","best_of":3"#, 3)]
#[tokio::test]
async fn deployment_best_of(
    #[values("bare", "stepped")] route: &str,
    #[case] supplied: &str,
    #[case] expected: i64,
) {
    let body = format!(r#"{{"model":"routed","prompt":"hello"{supplied}}}"#);
    let extra = "      best_of: 2\n";
    let (result, _test) = text_exchange(route, TEXT_OPENAI, extra, &body, HOSTED_TEXT_REPLY).await;
    assert_eq!(sent_json(result)["best_of"], expected);
}

#[rstest]
#[case::deployment("", true)]
#[case::caller(r#","echo":false"#, false)]
#[tokio::test]
async fn deployment_echo(#[case] supplied: &str, #[case] expected: bool) {
    let body = format!(r#"{{"model":"routed","prompt":"hello","stream":true{supplied}}}"#);
    let extra = "      echo: true\n";
    let (result, _test) = text_exchange("stepped", TEXT_OPENAI, extra, &body, STREAM).await;
    let payload = sent_json(result);
    assert_eq!(payload["echo"], expected);
    assert_eq!(payload["stream"], JsonValue::Bool(true));
}

#[rstest]
#[case::deployment("")]
#[case::caller_restores_the_check(r#","allowed_openai_params":[]"#)]
#[tokio::test]
async fn deployment_allowlist(#[case] supplied: &str) {
    let body = format!(
        r#"{{"model":"routed","prompt":"def f(","temperature":0.5,"drop_params":false{supplied}}}"#
    );
    let model = "text-completion-inception/mercury-coder";
    let extra = "      allowed_openai_params: [temperature]\n";
    let (result, _test) = text_exchange("stepped", model, extra, &body, HOSTED_TEXT_REPLY).await;
    match result {
        Ok(sent) => {
            assert!(
                supplied.is_empty(),
                "the caller's [] still sent {}",
                sent.body
            );
            assert!(sent.line.starts_with("POST /v1/fim/completions "));
            assert!(sent.body.contains(r#""temperature":0.5"#), "{}", sent.body);
            assert!(!sent.body.contains("allowed_openai_params"));
        }
        Err(answer) => {
            assert!(
                !supplied.is_empty(),
                "the deployment allowlist was ignored: {answer}"
            );
            assert!(answer.contains("temperature"), "{answer}");
        }
    }
}

#[rstest]
#[case::named(r#"["echo"]"#, r#"{"hidden":3,"kept":4}"#)]
#[case::nested(r#"["echo","extra_body.details.hidden"]"#, r#"{"kept":4}"#)]
#[tokio::test]
async fn named_text_drops(#[case] drops: &str, #[case] details: &str) {
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","additional_drop_params":{drops},"extra_body":{{"details":{{"hidden":3,"kept":4}}}}}}"#
    );
    let extra = "      best_of: 2\n      echo: true\n";
    let (result, _test) =
        text_exchange("stepped", TEXT_OPENAI, extra, &body, HOSTED_TEXT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["best_of"], 2_i64);
    assert!(payload.get("echo").is_none(), "{payload}");
    assert!(payload.get("additional_drop_params").is_none(), "{payload}");
    let expected: JsonValue = serde_json::from_str(details).unwrap();
    assert_eq!(payload["details"], expected, "{payload}");
}

// text_completion hands the deployment's best_of and echo to a chat model's call, where the caller's echo or drop names still apply
#[rstest]
#[case::buffered("", HOSTED_CHAT_REPLY)]
#[case::streamed(r#","stream":true"#, HOSTED_CHAT_STREAM)]
#[tokio::test]
async fn chat_bridge_named_drops(
    #[values(
        ("", Some(true)),
        (r#","additional_drop_params":["echo"]"#, None),
        (r#","echo":false"#, Some(false))
    )]
    caller: (&str, Option<bool>),
    #[case] stream: &str,
    #[case] upstream: &str,
) {
    let (supplied, echo) = caller;
    let body = format!(r#"{{"model":"routed","prompt":"hello"{stream}{supplied}}}"#);
    let extra = "      best_of: 2\n      echo: true\n";
    let (result, _test) = text_exchange("stepped", "openai/gpt-4o", extra, &body, upstream).await;
    let sent = result.unwrap();
    assert!(
        sent.line.starts_with("POST /v1/chat/completions "),
        "{}",
        sent.line
    );
    let payload: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(payload["best_of"], JsonValue::from(2_i64), "{payload}");
    let expected = echo.map(JsonValue::Bool);
    assert_eq!(payload.get("echo"), expected.as_ref(), "{payload}");
    assert!(payload.get("additional_drop_params").is_none(), "{payload}");
}

const AZURE_SETTINGS: &str = "litellm_settings:\n  api_version: '2024-06-01'\n";

#[rstest]
#[case::buffered("", HOSTED_CHAT_REPLY)]
#[case::streamed(r#","stream":true"#, HOSTED_CHAT_STREAM)]
#[case::with_overrides(r#","extra_body":{"temperature":0.5}"#, HOSTED_CHAT_REPLY)]
#[tokio::test]
async fn chat_bridge_keeps_only_the_prompt_cache_key(
    #[case] options: &str,
    #[case] response: &str,
) {
    let extra = "      allowed_openai_params: [prompt_cache_retention]\n      prompt_cache_retention: 24h\n      metadata: {trace: private}\n";
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","prompt_cache_key":"cache-key","prompt_cache_retention":"24h"{options}}}"#
    );
    let (result, _test) = text_exchange("stepped", "openai/gpt-4o", extra, &body, response).await;
    let payload = sent_json(result);
    assert_eq!(payload["prompt_cache_key"], "cache-key");
    assert!(payload.get("prompt_cache_retention").is_none());
    assert!(payload.get("metadata").is_none());
    assert!(payload.get("allowed_openai_params").is_none());
}

// the deployment's allowlist lets a chat model take a param its config refuses, and a caller's [] restores the check
#[rstest]
#[case::response_format("openai/gpt-4", "response_format", r#"{"type":"json_object"}"#)]
#[case::verbosity("openai/gpt-4o", "verbosity", r#""low""#)]
#[case::azure("azure/chat-up", "verbosity", r#""low""#)]
#[case::azure_o_series("azure/o3-mini", "top_p", "0.5")]
#[case::azure_gpt5("azure/gpt-5", "stop", r#"["END"]"#)]
#[case::nvidia_nim("nvidia_nim/meta/llama3-8b-instruct", "verbosity", r#""low""#)]
#[tokio::test]
async fn chat_bridge_allowlist(
    #[values("", r#","allowed_openai_params":[]"#)] supplied: &str,
    #[case] model: &str,
    #[case] param: &str,
    #[case] value: &str,
) {
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","{param}":{value},"drop_params":false{supplied}}}"#
    );
    let (settings, path) = if model.starts_with("azure/") {
        (AZURE_SETTINGS, "/chat/completions?api-version=2024-06-01 ")
    } else {
        ("", "POST /v1/chat/completions ")
    };
    let extra = format!("      allowed_openai_params: [{param}]\n{settings}");
    let (result, _test) = text_exchange("stepped", model, &extra, &body, HOSTED_CHAT_REPLY).await;
    if supplied.is_empty() {
        let sent = result.unwrap();
        assert!(sent.line.contains(path), "{}", sent.line);
        let payload: JsonValue = serde_json::from_str(&sent.body).unwrap();
        let expected: JsonValue = serde_json::from_str(value).unwrap();
        assert_eq!(payload[param], expected, "{payload}");
        assert!(payload.get("allowed_openai_params").is_none(), "{payload}");
    } else {
        // exchange answers Err only for a 400 that never reached the provider
        let Err(answer) = result else {
            panic!("the caller's [] still reached the provider");
        };
        let refused: JsonValue = serde_json::from_str(&answer).unwrap();
        let error = &refused["error"];
        assert!(
            error["message"].as_str().unwrap().contains(param),
            "{answer}"
        );
        assert_eq!(error["type"], "None", "{answer}");
        assert_eq!(error.get("param"), Some(&JsonValue::Null), "{answer}");
        assert_eq!(error["code"], "400", "{answer}");
    }
}

#[rstest]
#[case::azure("azure/chat-up", AZURE_SETTINGS)]
#[case::nvidia_nim("nvidia_nim/meta/llama3-8b-instruct", "")]
#[tokio::test]
async fn chat_bridge_named_drop_precedes_validation_and_restoration(
    #[case] model: &str,
    #[case] settings: &str,
    #[values("", r#","allowed_openai_params":[]"#)] supplied: &str,
) {
    let extra = format!("      allowed_openai_params: [verbosity]\n{settings}");
    let body = format!(
        r#"{{"model":"routed","prompt":"hello","verbosity":"low","drop_params":false,"additional_drop_params":["verbosity"]{supplied}}}"#
    );
    let (result, _test) = text_exchange("stepped", model, &extra, &body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert!(payload.get("verbosity").is_none(), "{payload}");
    assert!(payload.get("allowed_openai_params").is_none(), "{payload}");
    assert!(payload.get("additional_drop_params").is_none(), "{payload}");
}

#[tokio::test]
async fn groq_consumes_allowlisted_search_options() {
    let extra = "      allowed_openai_params: [web_search_options, verbosity]\n";
    let body = r#"{"model":"routed","prompt":"hello","web_search_options":{"search_context_size":"high"},"verbosity":"low"}"#;
    let model = "groq/llama-3.1-8b-instant";
    let (result, _test) = text_exchange("stepped", model, extra, body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["tools"][0_usize]["type"], "browser_search");
    assert_eq!(payload["verbosity"], "low");
    assert!(payload.get("web_search_options").is_none(), "{payload}");
    assert!(payload.get("allowed_openai_params").is_none(), "{payload}");
}

#[tokio::test]
async fn groq_base_model_admits_search_with_empty_allowlist() {
    let body = r#"{
        "model":"routed","prompt":"hello","allowed_openai_params":[],
        "base_model":"compound","web_search_options":{"search_context_size":"high"},
        "extra_body":{"service_class":"interactive"}
    }"#;
    let model = "groq/llama-3.1-8b-instant";
    let (result, _test) = text_exchange("stepped", model, "", body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["model"], "llama-3.1-8b-instant");
    assert_eq!(payload["tools"][0_usize]["type"], "browser_search");
    assert_eq!(payload["service_class"], "interactive");
    assert!(payload.get("web_search_options").is_none());
    assert!(payload.get("allowed_openai_params").is_none());
    assert!(payload.get("base_model").is_none());
    assert!(payload.get("text_completion_stream_absent").is_none());
}

#[tokio::test]
async fn empty_hosted_hint_does_not_add_default_model_capabilities() {
    let body = r#"{"model":"routed","prompt":"hello","base_model":"","presence_penalty":0.5,"drop_params":false}"#;
    let model = "nvidia_nim/google/gemma-2-9b-it";
    let (result, _test) = text_exchange("stepped", model, "", body, HOSTED_CHAT_REPLY).await;
    let Err(answer) = result else {
        panic!("an empty base model enabled the default NVIDIA parameter list");
    };
    let refused: JsonValue = serde_json::from_str(&answer).unwrap();
    assert_eq!(refused["error"]["code"], "400");
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("presence_penalty")
    );
}

#[tokio::test]
async fn nvidia_preserves_mapped_values_and_omits_unsupplied_names() {
    let model = "nvidia_nim/meta/llama3-8b-instruct";
    let extra = "      allowed_openai_params: [max_tokens, verbosity]\n";
    let body = r#"{"model":"routed","prompt":"hello","max_tokens":5,"max_completion_tokens":9}"#;
    let (result, _test) = text_exchange("stepped", model, extra, body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    assert_eq!(payload["max_tokens"], 9_i64, "{payload}");
    assert!(payload.get("max_completion_tokens").is_none(), "{payload}");
    assert!(payload.get("verbosity").is_none(), "{payload}");
}

#[tokio::test]
async fn nvidia_restores_allowed_response_format_before_nested_drops() {
    let model = "nvidia_nim/nvidia/nemotron-4-340b-instruct";
    let extra = "      allowed_openai_params: [response_format]\n";
    let body = r#"{
        "model":"routed","prompt":"hello",
        "response_format":{"type":"json_schema","json_schema":{"name":"answer","description":"remove","schema":{"type":"object"}}},
        "additional_drop_params":["response_format.json_schema.description"]
    }"#;
    let (result, _test) = text_exchange("stepped", model, extra, body, HOSTED_CHAT_REPLY).await;
    let payload = sent_json(result);
    let schema = &payload["response_format"]["json_schema"];
    assert_eq!(schema["name"], "answer", "{payload}");
    assert!(schema.get("description").is_none(), "{payload}");
}

// count items of width bytes, or for a provider count scopes of one header closed by x-scope: end
fn raw_collection(provider: &str, count: usize, width: usize) -> String {
    let item = "x".repeat(width);
    let items = if provider.is_empty() {
        vec![format!(r#""{item}""#); count]
    } else {
        let scope = |value: &str| {
            format!(
                r#"{{"custom_llm_provider":"{provider}","extra_headers":{{"x-scope":"{value}"}}}}"#
            )
        };
        let mut scopes = vec![scope(&item); count];
        scopes.push(scope("end"));
        scopes
    };
    format!("[{}]", items.join(","))
}

fn assert_refused(answer: &str, field: &str) {
    let refused: JsonValue = serde_json::from_str(answer).unwrap();
    let error = &refused["error"];
    assert_eq!(
        error["message"],
        format!("{field} exceeds 256 entries or 64 KiB")
    );
    assert_eq!(error["type"], "invalid_request_error");
    assert_eq!(error.get("param"), Some(&JsonValue::Null), "{answer}");
    assert_eq!(error["code"], "400");
}

#[rstest]
#[case::drops_at_count("additional_drop_params", "", (256, 1), true)]
#[case::drops_over_count("additional_drop_params", "", (257, 1), false)]
#[case::drops_at_bytes("additional_drop_params", "", (1, 0x0001_0000), true)]
#[case::drops_over_bytes("additional_drop_params", "", (1, 0x0001_0001), false)]
#[case::allowed_at_count("allowed_openai_params", "", (256, 1), true)]
#[case::allowed_over_count("allowed_openai_params", "", (257, 1), false)]
#[case::allowed_at_bytes("allowed_openai_params", "", (1, 0x0001_0000), true)]
#[case::allowed_over_bytes("allowed_openai_params", "", (1, 0x0001_0001), false)]
#[case::unmatched_at_count("provider_specific_header", "fireworks_ai", (255, 1), true)]
#[case::unmatched_over_count("provider_specific_header", "fireworks_ai", (256, 1), false)]
#[case::unmatched_at_bytes("provider_specific_header", "fireworks_ai", (1, 65_495), true)]
#[case::unmatched_over_bytes("provider_specific_header", "fireworks_ai", (1, 65_496), false)]
#[case::overwrites_at_count("provider_specific_header", "text-completion-openai", (255, 1), true)]
#[case::overwrites_over_count("provider_specific_header", "text-completion-openai", (256, 1), false)]
#[case::overwrites_at_bytes("provider_specific_header", "text-completion-openai", (1, 65_475), true)]
#[case::overwrites_over_bytes(
    "provider_specific_header",
    "text-completion-openai",
    (1, 65_476),
    false
)]
#[tokio::test]
async fn raw_gateway_collections(
    #[values("bare", "stepped")] route: &str,
    #[case] field: &str,
    #[case] provider: &str,
    #[case] shape: (usize, usize),
    #[case] accepted: bool,
) {
    let (count, width) = shape;
    let collection = raw_collection(provider, count, width);
    // a later field of the wrong type proves the limit is read before the typed request
    let tail = if accepted { "" } else { r#","stream":"yes""# };
    let body = format!(r#"{{"model":"routed","prompt":"hello","{field}":{collection}{tail}}}"#);
    let (result, test) = text_exchange(route, TEXT_OPENAI, "", &body, HOSTED_TEXT_REPLY).await;
    let hooked = test.hooks.pre_call_data().len();
    match result {
        Ok(sent) => {
            assert!(accepted, "{field} over its limit reached the provider");
            let headers = sent.head.to_ascii_lowercase();
            assert_eq!(
                headers.contains("x-scope: end"),
                provider == "text-completion-openai"
            );
            assert_eq!(hooked == 0, route == "bare");
        }
        Err(answer) => {
            assert!(!accepted, "{field} at its limit was refused: {answer}");
            assert_refused(&answer, field);
            assert_eq!(hooked, 0);
        }
    }
}
