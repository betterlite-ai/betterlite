use rstest::rstest;

use super::*;
use crate::app::inference::evals::tests::capture;
use crate::routes::chat::call_hooks::tests::{hooked_app, posted};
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

const HOSTED_CHAT_STREAM: &str = concat!(
    "data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"upstream\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);
const HOSTED_CHAT_REPLY: &str = r#"{"id":"chat-reply","object":"chat.completion","created":1,"model":"upstream","choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const HOSTED_CHAT_STREAM_WITH_USAGE: &str = concat!(
    "data: {\"id\":\"chunk-1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"upstream\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"answer\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}\n\n",
    "data: [DONE]\n\n",
);
const HOSTED_TEXT_REPLY: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1,"model":"upstream","choices":[{"text":"answer","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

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

async fn exchange(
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
    let (app, _state, _test) = hooked_app(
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
        hooked_app("openai/gpt-3.5-turbo-instruct", upstream.address, "").await;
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
        hooked_app("openai/gpt-3.5-turbo-instruct", upstream.address, settings).await;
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
    let (app, _state, _test) = hooked_app("together_ai/other", upstream.address, settings).await;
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
    let (app, _state, _test) = hooked_app("together_ai/other", upstream.address, &extra).await;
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
    let (app, _state, _test) = hooked_app(model, upstream.address, "").await;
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
        hooked_app("openai/gpt-3.5-turbo-instruct", upstream.address, "").await;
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
