use crate::api::image_routes::operations::tests::STABILITY_REPLY;
use crate::routes::tests::executor_and_shared;
use crate::state::ServerState;
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_models::decisions::Json;
use futures_util::FutureExt as _;
use std::collections::BTreeMap;
use std::mem;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::time::timeout;

use axum::Extension;
use axum::body::Body;
use axum::http::Request;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use rstest::rstest;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use self::Setup::{Provider, Routing};
use super::{
    ANSWER, Answer, Captured, Fixture, answer, assert_envelope, caller, edit_request, error_field,
    executor, field_text, form_of, generation_request, header_of, load, lock, mount, state_for,
    uploads_of,
};
use crate::api::image_routes::provider::EDIT;
use crate::api::image_routes::transport::RecordingClient;
use crate::api::llm_api_exception::logged_model_id;
use crate::app::inference::router_calls::router_calls;
use betterlite_core::api::bfl::generation_call::submit::{SubmitRequest, SubmitTransport as _};
use betterlite_core::api::bfl::poll::PollTransport as _;
use http::HeaderMap;
use indexmap::IndexMap;
use url::Url;

const HEADERS: [(&str, &str); 3] = [
    ("content-type", "application/json"),
    ("x-request-id", "upstream-id"),
    ("x-ratelimit-remaining-requests", "7"),
];
const FAILED: &str = r#"{"error":{"message":"provider failed","type":"server_error"}}"#;

pub(super) enum Setup<'config> {
    Routing(&'config str),
    Provider(&'config str, &'config str),
}

pub(super) fn fixture(address: SocketAddr, setup: Setup<'_>) -> Fixture {
    let source = match setup {
        Routing(settings) => format!(
            "model_list:
  - model_name: pictures
    model_info: {{id: picked}}
    litellm_params: {{model: openai/dall-e-3, api_base: 'http://{address}/v1', api_key: sk-upstream}}
  - model_name: art
    model_info: {{id: edited}}
    litellm_params: {{model: openai/gpt-image-1, api_base: 'http://{address}/v1', api_key: sk-upstream}}
router_settings:
  retry_after: 0
  {settings}"
        ),
        Provider(model, extra) => format!(
            "model_list:
  - model_name: art
    model_info: {{id: edited}}
    litellm_params:
      model: {model}
      api_base: http://{address}
      api_key: sk-test-key
      {extra}
router_settings: {{num_retries: 0}}"
        ),
    };
    let config = load(&source);
    Fixture::new(&config, executor(&config))
}

pub(super) fn generate() -> Request<Body> {
    generation_request(
        "/images/generations",
        r#"{"model":"pictures","prompt":"paint","size":"1024x1024","quality":"standard","n":1}"#,
    )
}

fn edit() -> Request<Body> {
    edit_request(
        "/images/edits",
        &[
            ("model", None, "art"),
            ("prompt", None, "paint"),
            ("image", Some("new.png"), "original\0image"),
            ("mask", Some("edge.png"), "mask data"),
        ],
    )
}

pub(super) async fn send(fixture: &Fixture, request: Request<Body>) -> Answer {
    answer(fixture.router.clone().oneshot(request).await.unwrap()).await
}

fn assert_success(answered: &Answer, model_id: &str) {
    let headers = &answered.headers;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    assert_eq!(headers["x-litellm-model-id"], model_id);
    let duration = header_of(headers, "x-litellm-response-duration-ms").unwrap();
    assert!(duration.parse::<f64>().unwrap() >= 0.0_f64);
    assert!(!headers.contains_key("x-litellm-overhead-duration-ms"));
    let expected: JsonValue = serde_json::from_str(r#"{
        "created":1,"data":[{"b64_json":"YQ==","url":null,"revised_prompt":null,"provider_specific_fields":null}],
        "usage":{"input_tokens":0,"input_tokens_details":{"image_tokens":0,"text_tokens":0},"output_tokens":0,"total_tokens":0},
        "background":null,"quality":null,"output_format":null,"size":null
    }"#).unwrap();
    assert_eq!(answered.body.as_ref(), Some(&expected));
}

pub(super) fn replies() -> Vec<Vec<u8>> {
    vec![
        reply("500 Failed", &HEADERS, FAILED),
        reply("200 OK", &HEADERS, ANSWER),
    ]
}

#[tokio::test]
async fn generation_retries_without_request_state() {
    let upstream = serve_each(replies()).unwrap();
    let fixture = fixture(upstream.address, Routing("num_retries: 1"));
    let result = send(&fixture, generate()).await;
    assert_success(&result, "picked");
    assert!(!result.headers.contains_key("x-litellm-attempted-retries"));
    assert!(!result.headers.contains_key("llm_provider-x-request-id"));
    assert!(
        !result
            .headers
            .contains_key("x-ratelimit-remaining-requests")
    );
    let cost = header_of(&result.headers, "x-litellm-response-cost").unwrap();
    assert!(cost.parse::<Decimal>().unwrap() >= Decimal::ZERO);
    assert!(lock(&fixture.hooks.logging).is_none());
    let sent = upstream.finish().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].body, sent[1].body);
    assert!(!sent[0].body.contains("sk-upstream"));
}

#[tokio::test]
async fn edit_reuses_the_uploads_and_stamps_the_request() {
    let upstream = serve_each(replies()).unwrap();
    let fixture = fixture(upstream.address, Routing("num_retries: 1"));
    let result = send(&fixture, edit()).await;
    assert_success(&result, "edited");
    assert_eq!(result.headers["x-litellm-attempted-retries"], "1");
    assert_eq!(result.headers["llm_provider-x-request-id"], "upstream-id");
    assert_eq!(result.headers["x-litellm-model-name"], "openai/gpt-image-1");
    assert_eq!(result.headers["x-litellm-model-group"], "art");
    let logging = lock(&fixture.hooks.logging)
        .as_ref()
        .map(Arc::clone)
        .unwrap();
    assert_eq!(logged_model_id(&lock(&logging)).as_deref(), Some("edited"));
    let calls = router_calls(&fixture.server).unwrap();
    assert!(lock(&calls.images.uploads.files).is_empty());
    let sent = upstream.finish().unwrap();
    let files: Vec<_> = sent
        .into_iter()
        .map(|request| {
            let captured = Captured {
                head: request.head.to_lowercase(),
                body: request.body.into_bytes(),
            };
            uploads_of(&form_of(&captured))
        })
        .collect();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0], files[1]);
    assert_eq!(files[0][0].2.as_slice(), b"original\0image");
    assert_eq!(files[0][1].2.as_slice(), b"mask data");
}

#[tokio::test]
async fn edit_error_releases_files_and_projects_provider_headers() {
    let invalid =
        r#"{"error":{"message":"unsupported size","type":"invalid_request_error","param":"size"}}"#;
    let upstream = serve_each(vec![reply("400 Bad Request", &HEADERS, invalid)]).unwrap();
    let fixture = fixture(upstream.address, Routing("num_retries: 0"));
    let result = send(&fixture, edit()).await;
    assert_envelope(&result, (400, "invalid_request_error"));
    assert_eq!(
        result.body.as_ref().unwrap()["error"].get("param"),
        Some(&JsonValue::Null)
    );
    assert!(
        error_field(&result, "message")
            .as_str()
            .unwrap()
            .contains("unsupported size")
    );
    assert_eq!(result.headers["llm_provider-x-request-id"], "upstream-id");
    assert_eq!(result.headers["x-ratelimit-remaining-requests"], "7");
    let calls = router_calls(&fixture.server).unwrap();
    assert!(lock(&calls.images.uploads.files).is_empty());
    upstream.finish().unwrap();
}

#[tokio::test]
async fn generation_falls_back_to_another_group() {
    let upstream = serve_each(replies()).unwrap();
    let fixture = fixture(
        upstream.address,
        Routing("num_retries: 0\n  fallbacks: [{pictures: [art]}]"),
    );
    let result = send(&fixture, generate()).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    assert!(!result.headers.contains_key("x-litellm-attempted-fallbacks"));
    assert_eq!(result.headers["x-litellm-model-id"], "edited");
    let requests = upstream.finish().unwrap();
    assert!(requests[0].body.contains("dall-e-3"));
    assert!(requests[1].body.contains("gpt-image-1"));
}

#[tokio::test]
async fn only_the_edit_exposes_retry_after_for_a_cooled_group() {
    let fixture = fixture("127.0.0.1:1".parse().unwrap(), Routing("num_retries: 0"));
    let runtime = fixture.server.token_limits.as_ref().unwrap();
    let cache = &runtime.cooldowns.cooldowns;
    cache
        .add("picked", "busy", 429, Some(90.0_f64))
        .await
        .unwrap();
    cache
        .add("edited", "busy", 429, Some(90.0_f64))
        .await
        .unwrap();
    let generation = send(&fixture, generate()).await;
    assert_envelope(&generation, (429, "all_deployments_in_cooldown"));
    assert!(generation.headers.contains_key("x-litellm-call-id"));
    assert!(!generation.headers.contains_key("retry-after"));
    let edited = send(&fixture, edit()).await;
    assert_envelope(&edited, (429, "all_deployments_in_cooldown"));
    let after = header_of(&edited.headers, "retry-after").unwrap();
    assert!(after.parse::<u64>().unwrap() > 0);
}

#[tokio::test]
async fn openrouter_generation_uses_the_deployment_mock_without_connecting() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = "https://example.test/mock.png";
    let extra = format!("mock_response: '{url}'");
    let setup = Provider("openrouter/google/gemini-2.5-flash-image", &extra);
    let fixture = fixture(listener.local_addr().unwrap(), setup);
    let result = timeout(Duration::from_secs(5), send(&fixture, art_generation()))
        .await
        .unwrap();
    assert!(listener.accept().now_or_never().is_none());
    assert_eq!(result.status, 200, "{:?}", result.body);
    assert_eq!(result.body.unwrap()["data"][0]["url"], url);
}

#[tokio::test]
async fn generation_rejects_disabled_mock_parameters() {
    let fixture = fixture("127.0.0.1:1".parse().unwrap(), Routing("num_retries: 0"));
    let request = generation_request(
        "/images/generations",
        r#"{"model":"pictures","prompt":"paint","mock_delay":0}"#,
    );
    assert_envelope(
        &send(&fixture, request).await,
        (400, "invalid_request_error"),
    );
}

#[tokio::test]
async fn generation_targets_a_specific_deployment() {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let fixture = fixture(upstream.address, Routing("num_retries: 0"));
    let request = generation_request(
        "/images/generations",
        r#"{"model":"openai/dall-e-3","prompt":"paint"}"#,
    );
    let result = send(&fixture, request).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    assert_eq!(result.headers["x-litellm-model-id"], "picked");
    assert!(upstream.finish().unwrap()[0].body.contains("paint"));
}

fn agent_request(model: &str, is_edit: bool) -> Request<Body> {
    let mut request = if is_edit {
        edit_request(
            "/images/edits",
            &[
                ("model", None, model),
                ("prompt", None, "paint"),
                ("image", Some("image.png"), "original"),
            ],
        )
    } else {
        let body = format!(r#"{{"model":"{model}","prompt":"paint"}}"#);
        generation_request("/images/generations", &body)
    };
    let grants = r#"{"user_id":"alice","object_permission":{"object_permission_id":"perm","agents":["allowed"]}}"#;
    let fields = serde_json::from_str(grants).unwrap();
    let mut auth = caller();
    auth.principal.source_key = SourceKey(Some(
        UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap(),
    ));
    request.extensions_mut().insert(auth);
    request
}

#[rstest]
#[case::missing_generation(false, "a2a/missing", 400, "invalid_request_error")]
#[case::missing_edit(true, "a2a/missing", 400, "invalid_request_error")]
#[case::denied_generation(false, "a2a/artist", 403, "permission_error")]
#[case::denied_edit(true, "a2a/artist", 403, "permission_error")]
#[case::no_url_generation(false, "a2a/allowed", 400, "invalid_request_error")]
#[case::no_url_edit(true, "a2a/allowed", 400, "invalid_request_error")]
#[tokio::test]
async fn image_agent_errors_use_the_registry_and_caller_grants(
    #[case] is_edit: bool,
    #[case] model: &str,
    #[case] status: u16,
    #[case] kind: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = fixture(address, Routing("num_retries: 0"));
    let registry = &fixture.server.shared.agents.registry;
    let denied = format!(
        r#"{{"agent_id":"denied","agent_name":"artist","agent_card_params":{{"url":"http://{address}/a2a"}}}}"#
    );
    let no_url =
        r#"{"agent_id":"allowed","agent_name":"silent","agent_card_params":{"name":"silent"}}"#;
    registry.register_agent(serde_json::from_str::<AgentResponse>(&denied).unwrap());
    registry.register_agent(serde_json::from_str::<AgentResponse>(no_url).unwrap());
    let request = agent_request(model, is_edit);
    let answer = timeout(Duration::from_secs(5), send(&fixture, request))
        .await
        .unwrap();
    assert_envelope(&answer, (status, kind));
    assert!(listener.accept().now_or_never().is_none());
    let calls = router_calls(&fixture.server).unwrap();
    assert!(lock(&calls.images.uploads.files).is_empty());
}

#[tokio::test]
async fn agent_generation_reports_the_base_without_deployment_or_provider_timing() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let fixture = fixture(address, Routing("num_retries: 0"));
    let base = format!("http://{address}/a2a");
    let wire = format!(
        r#"{{"agent_id":"allowed","agent_name":"artist","agent_card_params":{{"url":"{base}"}}}}"#
    );
    let agent: AgentResponse = serde_json::from_str(&wire).unwrap();
    fixture.server.shared.agents.registry.register_agent(agent);
    let request = agent_request("a2a/artist", false);
    let result = timeout(Duration::from_secs(5), send(&fixture, request))
        .await
        .unwrap();
    assert_eq!(result.status, 200, "{:?}", result.body);
    assert!(result.body.unwrap()["data"].as_array().unwrap().is_empty());
    let headers = result.headers;
    assert_eq!(headers["x-litellm-model-api-base"], base);
    assert!(headers.contains_key("x-litellm-response-duration-ms"));
    assert!(!headers.contains_key("x-litellm-model-id"));
    assert!(!headers.contains_key("x-litellm-overhead-duration-ms"));
    assert!(listener.accept().now_or_never().is_none());
}

#[tokio::test]
async fn explicit_credentials_run_direct_without_a_router() {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let mut fixture = fixture(upstream.address, Routing("num_retries: 0"));
    let server = state_for(&fixture.server.config);
    assert!(server.shared.router.get().is_none());
    fixture.router = mount(Arc::clone(&fixture.state)).layer(Extension(server));
    let address = upstream.address;
    let data = format!(
        r#"{{"model":"openai/dall-e-3","prompt":"paint","api_key":"direct","api_base":"http://{address}/v1"}}"#
    );
    let request = generation_request("/images/generations", &data);
    let result = send(&fixture, request).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    let sent = upstream.finish().unwrap();
    assert!(sent[0].head.to_lowercase().contains("bearer direct"));
}

#[rstest]
#[case::success("200 OK", ANSWER, 200)]
#[case::failure(
    "400 Bad Request",
    r#"{"error":{"message":"bad image","type":"invalid_request_error"}}"#,
    400
)]
#[tokio::test]
async fn direct_edit_keeps_provider_headers_and_releases_the_upload(
    #[case] status: &str,
    #[case] body: &str,
    #[case] expected: u16,
) {
    let upstream = serve_each(vec![reply(status, &HEADERS, body)]).unwrap();
    let mut fixture = fixture(upstream.address, Routing("num_retries: 1"));
    let server = state_for(&fixture.server.config);
    assert!(server.shared.router.get().is_none());
    fixture.router = mount(Arc::clone(&fixture.state)).layer(Extension(Arc::clone(&server)));
    let request = edit_request(
        "/images/edits",
        &[
            ("model", None, "openai/gpt-image-1"),
            ("api_key", None, "direct"),
            ("api_base", None, &format!("http://{}/v1", upstream.address)),
            ("prompt", None, "paint"),
            ("image", Some("new.png"), "original"),
        ],
    );
    let result = send(&fixture, request).await;
    assert_eq!(result.status, expected, "{:?}", result.body);
    assert!(!result.headers.contains_key("x-litellm-model-name"));
    assert!(!result.headers.contains_key("x-litellm-model-group"));
    assert_eq!(result.headers["llm_provider-x-request-id"], "upstream-id");
    assert_eq!(result.headers["x-ratelimit-remaining-requests"], "7");
    let calls = router_calls(&server).unwrap();
    assert!(lock(&calls.images.uploads.files).is_empty());
    let sent = upstream.finish().unwrap();
    let head = sent[0].head.to_lowercase();
    assert!(head.contains("authorization: bearer direct"));
}

#[tokio::test]
async fn azure_edit_keeps_http_headers_and_ignores_forged_metadata() {
    let forged = r#"{"created":1,"data":[{"b64_json":"YQ=="}],"_hidden_params":{"response_cost":12345,"additional_headers":{"x-litellm-fake":"spoof"}}}"#;
    let upstream = serve_each(vec![
        reply("200 OK", &HEADERS, forged),
        reply("400 Bad Request", &HEADERS, FAILED),
    ])
    .unwrap();
    let fixture = fixture(
        upstream.address,
        Provider("azure/my-edits", "api_version: '2024-02-01'"),
    );
    let success = send(&fixture, edit()).await;
    assert_success(&success, "edited");
    assert!(!success.headers.contains_key("x-litellm-fake"));
    assert_ne!(
        header_of(&success.headers, "x-litellm-response-cost").as_deref(),
        Some("12345")
    );
    let failure = send(&fixture, edit()).await;
    assert_eq!(failure.status, 400, "{:?}", failure.body);
    assert_eq!(success.headers["llm_provider-x-request-id"], "upstream-id");
    assert_eq!(success.headers["x-ratelimit-remaining-requests"], "7");
    assert_eq!(failure.headers["llm_provider-x-request-id"], "upstream-id");
    assert_eq!(failure.headers["x-ratelimit-remaining-requests"], "7");
    assert_eq!(upstream.finish().unwrap().len(), 2);
}

#[tokio::test]
async fn priced_edit_merges_the_adapter_cost_and_http_headers() {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, STABILITY_REPLY)]).unwrap();
    let fixture = fixture(upstream.address, Provider("stability/inpaint", ""));
    let result = send(&fixture, edit()).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    assert_eq!(
        result.headers["llm_provider-x-litellm-response-cost"],
        "0.005"
    );
    assert_eq!(result.headers["llm_provider-x-request-id"], "upstream-id");
    upstream.finish().unwrap();
}

#[tokio::test]
async fn edit_sends_deployment_headers_and_multipart_body_fields() {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let fixture = fixture(
        upstream.address,
        Provider(
            "openai/gpt-image-1",
            "extra_headers: {x-vendor-id: tenant, Authorization: Custom tenant-key}\n      extra_body: {vendor: custom}\n      extra_query: {omit: ignored}",
        ),
    );
    let result = send(&fixture, edit()).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    let mut requests = upstream.finish().unwrap();
    let request = requests.pop().unwrap();
    let captured = Captured {
        head: request.head.to_lowercase(),
        body: request.body.into_bytes(),
    };
    assert!(captured.head.contains("x-vendor-id: tenant"));
    assert!(captured.head.contains("authorization: custom tenant-key"));
    assert!(!captured.head.contains("bearer sk-test-key"));
    let form = form_of(&captured);
    assert_eq!(field_text(&form, "vendor").as_deref(), Some("custom"));
    assert_eq!(field_text(&form, "extra_headers"), None);
    assert_eq!(field_text(&form, "extra_body"), None);
    assert!(!captured.head.contains("omit="));
    assert_eq!(field_text(&form, "extra_query[omit]"), None);
}

#[rstest]
#[case::path_and_body(
    "/openai/deployments/path/images/generations",
    r#""model":"openai/dall-e-2","#
)]
#[case::no_model("/images/generations", "")]
#[tokio::test]
async fn generation_selects_the_cli_model_before_pre_call(
    #[case] path: &str,
    #[case] model_field: &str,
) {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let mut fixture = fixture(upstream.address, Routing("num_retries: 0"));
    let config = &fixture.server.config;
    let (client, mut shared) = executor_and_shared(config, BTreeMap::new(), None);
    shared.cli.user_model = Some("openai/dall-e-3".to_owned());
    let server = Arc::new(ServerState::new(config, Arc::new(client), Arc::new(shared)));
    fixture.router = mount(Arc::clone(&fixture.state)).layer(Extension(server));
    let body = format!(
        r#"{{{model_field}"prompt":"paint","api_key":"direct","api_base":"http://{}/v1"}}"#,
        upstream.address
    );
    let response = send(&fixture, generation_request(path, &body)).await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    let records = fixture.generation.records();
    assert_eq!(records.last().unwrap().data["model"], "openai/dall-e-3");
    let requests = upstream.finish().unwrap();
    let payload: JsonValue = serde_json::from_str(&requests[0].body).unwrap();
    assert_eq!(payload["model"], "dall-e-3");
}

#[rstest]
#[case::standard("invalid_request_error")]
#[case::custom("image_generation_user_error")]
#[tokio::test]
async fn generation_preserves_provider_error_fields(#[case] kind: &str) {
    let body = format!(
        r#"{{"error":{{"message":"unsupported size","type":"{kind}","param":"size","code":null}}}}"#
    );
    let upstream = serve_each(vec![reply("400 Bad Request", &HEADERS, &body)]).unwrap();
    let fixture = fixture(upstream.address, Routing("num_retries: 0"));
    let result = send(&fixture, generate()).await;
    assert_eq!(result.status, 400);
    assert_eq!(error_field(&result, "type"), kind);
    assert_eq!(error_field(&result, "param"), "size");
    assert_eq!(error_field(&result, "code"), "400");
    assert_eq!(
        error_field(&result, "message"),
        "OpenAIException - unsupported size"
    );
    upstream.finish().unwrap();
}

fn media_edit() -> Request<Body> {
    let image = ("image", Some("new.gif"), "GIF89a");
    let parts = [("model", None, "art"), ("prompt", None, "paint"), image];
    edit_request("/images/edits", &parts)
}

fn art_generation() -> Request<Body> {
    generation_request("/images/generations", r#"{"model":"art","prompt":"paint"}"#)
}

const SAFETY: &str = r#"{"error":{"message":"Your request was rejected as a result of the safety system","type":"invalid_request_error"}}"#;
const BLOCKED: &str = r#"{"error":{"message":"The response was blocked."}}"#;
const PROXY_POLICY: &str =
    r#"{"error":{"message":"litellm.ContentPolicyViolationError: blocked"}}"#;

#[rstest]
#[case::generation(art_generation(), "openai/dall-e-3", SAFETY)]
#[case::edit(edit(), "openai/gpt-image-1", SAFETY)]
#[case::vertex_generation(art_generation(), "vertex_ai/gemini-2.5-flash-image", BLOCKED)]
#[case::vertex_edit(media_edit(), "vertex_ai/gemini-2.5-flash-image", BLOCKED)]
#[case::proxy_generation(art_generation(), "litellm_proxy/dall-e-3", PROXY_POLICY)]
#[tokio::test]
async fn content_policy_rejection_uses_the_policy_fallback(
    #[case] request: Request<Body>,
    #[case] model: &str,
    #[case] policy: &str,
) {
    let upstream = serve_each(vec![
        reply("400 Bad Request", &HEADERS, policy),
        reply("200 OK", &HEADERS, ANSWER),
    ])
    .unwrap();
    let address = upstream.address;
    let source = format!(
        "model_list:
  - model_name: art
    litellm_params: {{model: {model}, api_base: 'http://{address}', api_key: sk-primary}}
  - model_name: backup
    model_info: {{id: fallback}}
    litellm_params: {{model: openai/gpt-image-1, api_base: 'http://{address}/v1', api_key: sk-backup}}
router_settings: {{num_retries: 0, content_policy_fallbacks: [{{art: [backup]}}]}}"
    );
    let config = load(&source);
    let fixture = Fixture::new(&config, executor(&config));
    let result = send(&fixture, request).await;
    assert_success(&result, "fallback");
    let requests = upstream.finish().unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].head.to_lowercase().contains("bearer sk-backup"));
}

#[rstest]
#[case::generation(generate(), "pictures", "art")]
#[case::edit(edit(), "art", "pictures")]
#[tokio::test]
async fn fallback_never_contacts_a_target_outside_the_key_grants(
    #[case] request: Request<Body>,
    #[case] group: &str,
    #[case] target: &str,
) {
    let primary = serve_each(vec![reply("500 Failed", &HEADERS, FAILED)]).unwrap();
    let denied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = format!(
        "general_settings: {{enforce_fallback_model_access: true}}
model_list:
  - model_name: {group}
    litellm_params: {{model: openai/gpt-image-1, api_base: 'http://{}', api_key: primary}}
  - model_name: {target}
    litellm_params: {{model: openai/gpt-image-1, api_base: 'http://{}', api_key: denied}}
router_settings: {{num_retries: 0, fallbacks: [{{{group}: [{target}]}}]}}",
        primary.address,
        denied.local_addr().unwrap()
    );
    let config = load(&source);
    let fixture = Fixture::new(&config, executor(&config));
    let fields =
        serde_json::from_str(&format!(r#"{{"token":"sk-narrow","models":["{group}"]}}"#)).unwrap();
    let mut auth = caller();
    auth.principal.source_key = SourceKey(Some(
        UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap(),
    ));
    let mut restricted = request;
    restricted.extensions_mut().insert(auth);
    let result = timeout(Duration::from_secs(5), send(&fixture, restricted))
        .await
        .unwrap();
    assert_eq!(result.status, 500, "{:?}", result.body);
    assert!(denied.accept().now_or_never().is_none());
    assert_eq!(primary.finish().unwrap().len(), 1);
}

#[tokio::test]
async fn generation_uses_the_edenai_cost_without_trusting_hidden_json() {
    let reply_body = r#"{"created":1,"data":[{"b64_json":"YQ=="}],"cost":0.25,"_hidden_params":{"response_cost":12345}}"#;
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, reply_body)]).unwrap();
    let fixture = fixture(upstream.address, Provider("edenai/openai/dall-e-3", ""));
    fixture
        .generation
        .set_mutation(super::Mutation::GuardrailCharge);
    let response = send(&fixture, art_generation()).await;
    assert_success(&response, "edited");
    assert_eq!(response.headers["x-litellm-response-cost"], "0.25");
    assert!(
        !response
            .headers
            .contains_key("llm_provider-x-litellm-response-cost")
    );
    upstream.finish().unwrap();
}

const GOOGLE_REPLY: &str =
    r#"{"candidates":[{"content":{"parts":[{"inlineData":{"data":"YQ=="}}]}}]}"#;

#[rstest]
#[case::openai("openai/gpt-image-1", "", edit(), ANSWER)]
#[case::azure("azure/my-edits", "api_version: '2024-02-01'\n      ", edit(), ANSWER)]
#[case::generation("openai/dall-e-3", "", art_generation(), ANSWER)]
#[case::vertex("vertex_ai/gemini-2.5-flash-image", "", media_edit(), GOOGLE_REPLY)]
#[case::studio("gemini/gemini-2.5-flash-image", "", media_edit(), GOOGLE_REPLY)]
#[tokio::test]
async fn images_strip_credential_headers_when_redirected_to_another_origin(
    #[case] model: &str,
    #[case] version: &str,
    #[case] request: Request<Body>,
    #[case] body: &str,
) {
    let target = serve_each(vec![reply("200 OK", &HEADERS, body)]).unwrap();
    let location = format!("http://{}/destination", target.address);
    let redirect = reply("307 Temporary Redirect", &[("location", &location)], "");
    let start = serve_each(vec![redirect]).unwrap();
    let extra = format!(
        "{version}extra_headers: {{Authorization: Custom edit-auth, X-Access-Token: edit-token, Ocp-Apim-Subscription-Key: edit-key, x-vendor-id: tenant}}"
    );
    let fixture = fixture(start.address, Provider(model, &extra));
    let response = send(&fixture, request).await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    assert_eq!(response.headers["x-litellm-model-id"], "edited");
    let original = start.finish().unwrap()[0].head.to_lowercase();
    let redirected = target.finish().unwrap()[0].head.to_lowercase();
    assert!(original.contains("authorization: custom edit-auth"));
    assert!(original.contains("x-access-token: edit-token"));
    assert!(original.contains("ocp-apim-subscription-key: edit-key"));
    assert!(!redirected.contains("authorization:"));
    assert!(!redirected.contains("x-access-token:"));
    assert!(!redirected.contains("x-goog-api-key:"));
    assert!(!redirected.contains("ocp-apim-subscription-key:"));
    assert!(original.contains("x-vendor-id: tenant"));
    assert!(redirected.contains("x-vendor-id: tenant"));
}

#[tokio::test]
async fn edit_keeps_image_usage_without_chat_token_aliases() {
    let raw = include_str!("../../../../fuzz/corpus/image_routes/edit-usage.json");
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, raw)]).unwrap();
    let fixture = fixture(upstream.address, Routing("num_retries: 0"));
    let result = send(&fixture, edit()).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    let expected: JsonValue = serde_json::from_str(r#"{
        "created":2,"data":[{"b64_json":"YQ==","url":null,"revised_prompt":null,"provider_specific_fields":null}],
        "usage":{"input_tokens":5,"input_tokens_details":{"image_tokens":2,"text_tokens":3},
            "output_tokens":7,"output_tokens_details":{"image_tokens":7,"text_tokens":0},"total_tokens":12},
        "background":null,"quality":null,"output_format":null,"size":null
    }"#).unwrap();
    assert_eq!(result.body, Some(expected));
    upstream.finish().unwrap();
}

#[tokio::test]
async fn vertex_generation_preserves_the_public_gemini_usage() {
    let raw = r#"{
        "candidates":[{"content":{"parts":[{"inlineData":{"data":"YQ=="},"thoughtSignature":"signature"}]}}],
        "usageMetadata":{"promptTokenCount":5,"candidatesTokenCount":7,"totalTokenCount":12,
            "promptTokensDetails":[{"modality":"IMAGE","tokenCount":2},{"modality":"TEXT","tokenCount":3}]}
    }"#;
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, raw)]).unwrap();
    let fixture = fixture(
        upstream.address,
        Provider("vertex_ai/gemini-2.5-flash-image", ""),
    );
    let result = send(&fixture, art_generation()).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    let body = result.body.unwrap();
    let mut expected: JsonValue = serde_json::from_str(r#"{
        "data":[{"b64_json":"YQ==","url":null,"revised_prompt":null,"provider_specific_fields":{"thought_signature":"signature"}}],
        "usage":{"input_tokens":5,"input_tokens_details":{"image_tokens":2,"text_tokens":3},"output_tokens":7,"total_tokens":12},
        "background":null,"quality":null,"output_format":null,"size":null
    }"#).unwrap();
    let created = body["created"].as_i64().unwrap();
    assert!(created > 0);
    expected["created"] = JsonValue::from(created);
    assert_eq!(body, expected);
    upstream.finish().unwrap();
}

#[tokio::test]
async fn bedrock_edit_only_exposes_adapter_headers_on_success() {
    let upstream = serve_each(vec![
        reply("200 OK", &HEADERS, r#"{"images":["c3RhYg=="]}"#),
        reply("400 Bad Request", &HEADERS, FAILED),
    ])
    .unwrap();
    let fixture = fixture(
        upstream.address,
        Provider("bedrock/stability.stable-image-inpaint-v1:0", ""),
    );
    let success = send(&fixture, edit()).await;
    assert_eq!(success.status, 200, "{:?}", success.body);
    assert_eq!(
        success.headers["llm_provider-x-litellm-response-cost"],
        "0.07"
    );
    assert!(!success.headers.contains_key("llm_provider-x-request-id"));
    assert!(
        !success
            .headers
            .contains_key("x-ratelimit-remaining-requests")
    );
    let failure = send(&fixture, edit()).await;
    assert_eq!(failure.status, 400, "{:?}", failure.body);
    assert_eq!(failure.headers["llm_provider-x-request-id"], "upstream-id");
    assert_eq!(failure.headers["x-ratelimit-remaining-requests"], "7");
    upstream.finish().unwrap();
}

fn poll_replies() -> Vec<Vec<u8>> {
    let ready = r#"{"status":"Ready","result":{"sample":"https://example.com/image.png"}}"#;
    let submit = r#"{"polling_url":"https://api.bfl.ai/poll"}"#;
    let first = [
        ("x-request-id", "submission"),
        ("x-ratelimit-remaining-requests", "8"),
    ];
    vec![
        reply("200 OK", &first, submit),
        reply("200 OK", &HEADERS, ready),
    ]
}

// The production poller only accepts provider-owned HTTPS URLs. Exercise its transport on loopback.
#[tokio::test]
async fn black_forest_labs_ready_poll_keeps_raw_headers_for_failures_only() {
    let upstream = serve_each(poll_replies()).unwrap();
    let model = "black_forest_labs/flux-pro-1.0-fill";
    let fixture = fixture(upstream.address, Provider(model, ""));
    let client = RecordingClient::from(fixture.state.calls.as_ref());
    let request = SubmitRequest {
        url: Url::parse(&format!("http://{}/submit", upstream.address)).unwrap(),
        headers: HeaderMap::new(),
        body: Json::Object(IndexMap::new()),
        timeout: None,
    };
    let submitted = client.post(request).await.unwrap();
    assert_eq!(submitted.status, 200);
    let initial = lock(&client.record).headers.clone().unwrap();
    assert_eq!(initial.get("x-request-id"), Some("submission"));
    assert_eq!(initial.get("x-ratelimit-remaining-requests"), Some("8"));
    let url = Url::parse(&format!("http://{}/poll", upstream.address)).unwrap();
    let response = client.get(url, HeaderMap::new()).await.unwrap();
    assert_eq!(response.status, 200);
    let record = mem::take(&mut *lock(&client.record));
    let raw = record.headers.as_ref().unwrap();
    assert_eq!(raw.get("x-request-id"), Some("upstream-id"));
    assert_eq!(raw.get("x-ratelimit-remaining-requests"), Some("7"));
    let calls = router_calls(&fixture.server).unwrap();
    let row = fixture.server.executor.deployments.first().unwrap();
    let hidden = record
        .image_metadata(&calls.images.provider, row, &Json::Null, EDIT)
        .await;
    let Json::Object(success) = &hidden["additional_headers"] else {
        panic!("no edit headers")
    };
    assert!(!success.contains_key("llm_provider-x-request-id"));
    assert!(!success.contains_key("x-ratelimit-remaining-requests"));
    upstream.finish().unwrap();
}

#[rstest]
#[case::vertex_generation("vertex_ai/gemini-2.5-flash-image", art_generation(), false)]
#[case::gemini_generation("gemini/gemini-2.5-flash-image", art_generation(), false)]
#[case::vertex_edit("vertex_ai/gemini-2.5-flash-image", media_edit(), true)]
#[case::gemini_edit("gemini/gemini-2.5-flash-image", media_edit(), true)]
#[tokio::test]
async fn google_image_headers_follow_the_operation(
    #[case] model: &str,
    #[case] request: Request<Body>,
    #[case] is_edit: bool,
) {
    let extra = "headers: {x-vendor-id: base-only, x-overlay: old}
      extra_headers: {x-probe: forwarded, x-overlay: new, X-Goog-Api-Key: custom, Content-Type: application/custom}";
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, GOOGLE_REPLY)]).unwrap();
    let fixture = fixture(upstream.address, Provider(model, extra));
    let response = send(&fixture, request).await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    let sent = upstream.finish().unwrap();
    let head = sent[0].head.to_lowercase();
    assert_eq!(head.contains("x-vendor-id: base-only"), is_edit);
    assert!(head.contains("x-overlay: new"));
    assert!(!head.contains("x-overlay: old"));
    assert!(head.contains("x-probe: forwarded"));
    if model.starts_with("gemini/") && !is_edit {
        assert!(head.contains("x-goog-api-key: sk-test-key"));
        assert!(head.contains("content-type: application/json"));
        assert!(!head.contains("x-goog-api-key: custom"));
        assert!(!head.contains("content-type: application/custom"));
    } else {
        assert!(head.contains("x-goog-api-key: custom"));
        assert!(head.contains("content-type: application/custom"));
        assert!(!head.contains("x-goog-api-key: sk-test-key"));
    }
}

#[rstest]
#[case::exact("x-goog-api-key: custom, Content-Type: application/custom")]
#[case::mixed_case("X-Goog-Api-Key: custom, content-type: application/custom")]
#[case::newline_in_content_type(r#"Content-Type: "application/custom\n""#)]
#[case::newline_in_key(r#"x-goog-api-key: "custom\n""#)]
#[case::multiple_spellings(r#"x-goog-api-key: custom, X-Goog-Api-Key: "other\n", Content-Type: application/custom, content-type: "other\n""#)]
#[tokio::test]
async fn gemini_generation_replaces_protected_headers_before_http_conversion(
    #[case] supplied: &str,
) {
    let extra = format!("extra_headers: {{x-probe: forwarded, {supplied}}}");
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, GOOGLE_REPLY)]).unwrap();
    let fixture = fixture(
        upstream.address,
        Provider("gemini/gemini-2.5-flash-image", &extra),
    );
    let response = send(&fixture, art_generation()).await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    let head = upstream.finish().unwrap()[0].head.to_ascii_lowercase();
    assert_eq!(head.matches("\r\nx-goog-api-key:").count(), 1);
    assert!(head.contains("\r\nx-goog-api-key: sk-test-key\r\n"));
    assert_eq!(head.matches("\r\ncontent-type:").count(), 1);
    assert!(head.contains("\r\ncontent-type: application/json\r\n"));
    assert!(head.contains("\r\nx-probe: forwarded\r\n"));
}

#[rstest]
#[case::gemini("gemini/gemini-2.5-flash-image", "extra_headers", false)]
#[case::vertex("vertex_ai/gemini-2.5-flash-image", "extra_headers", false)]
#[case::other_option("gemini/gemini-2.5-flash-image", "size", true)]
#[tokio::test]
async fn google_generation_omits_dropped_extra_headers(
    #[case] model: &str,
    #[case] dropped: &str,
    #[case] forwarded: bool,
) {
    let extra =
        format!("extra_headers: {{x-probe: expected}}\n      additional_drop_params: [{dropped}]");
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, GOOGLE_REPLY)]).unwrap();
    let fixture = fixture(upstream.address, Provider(model, &extra));
    let result = send(&fixture, art_generation()).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    let sent = upstream.finish().unwrap();
    assert_eq!(
        sent[0].head.to_lowercase().contains("x-probe: expected"),
        forwarded
    );
}

fn counted_headers(count: usize) -> BTreeMap<String, String> {
    (0..count)
        .map(|id| (format!("x-field-{id}"), "v".to_owned()))
        .collect()
}

fn byte_headers(bytes: usize) -> BTreeMap<String, String> {
    let second = bytes.checked_sub(0x8002).unwrap();
    BTreeMap::from([
        ("x-one".to_owned(), "a".repeat(0x7FF8)),
        ("x-two".to_owned(), "b".repeat(second)),
    ])
}

fn with_headers(fields: &BTreeMap<String, String>) -> Request<Body> {
    let encoded = serde_json::to_string(fields).unwrap();
    let body = format!(r#"{{"model":"art","prompt":"paint","extra_headers":{encoded}}}"#);
    generation_request("/images/generations", &body)
}

#[rstest]
#[case::below_count(counted_headers(255))]
#[case::at_count(counted_headers(256))]
#[case::below_bytes(byte_headers(0xFFFF))]
#[case::at_bytes(byte_headers(0x0001_0000))]
#[tokio::test]
async fn google_generation_accepts_bounded_headers(#[case] fields: BTreeMap<String, String>) {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, GOOGLE_REPLY)]).unwrap();
    let fixture = fixture(
        upstream.address,
        Provider("gemini/gemini-2.5-flash-image", ""),
    );
    let response = send(&fixture, with_headers(&fields)).await;
    assert_eq!(response.status, 200, "{:?}", response.body);
    let sent = upstream.finish().unwrap();
    let head = &sent[0].head;
    assert!(
        fields
            .iter()
            .all(|(name, value)| head.contains(&format!("{name}: {value}\r\n")))
    );
}

fn full_base_headers() -> String {
    let base = serde_json::to_string(&counted_headers(256)).unwrap();
    format!("headers: {base}\n      extra_headers: {{x-other: one}}")
}

#[rstest]
#[case::above_count("gemini/gemini-2.5-flash-image", with_headers(&counted_headers(257)), String::new())]
#[case::above_bytes("gemini/gemini-2.5-flash-image", with_headers(&byte_headers(0x0001_0001)), String::new())]
#[case::protected_header_above_bytes(
    "gemini/gemini-2.5-flash-image",
    with_headers(&BTreeMap::from([("Content-Type".to_owned(), "x".repeat(0xFFF5))])),
    String::new()
)]
#[case::above_http_capacity("vertex_ai/gemini-2.5-flash-image", with_headers(&counted_headers(0x8001)), String::new())]
#[case::openai_generation("openai/gpt-image-1", with_headers(&counted_headers(257)), String::new())]
#[case::merged_edit("gemini/gemini-2.5-flash-image", media_edit(), full_base_headers())]
#[case::vertex_edit("vertex_ai/gemini-2.5-flash-image", media_edit(), full_base_headers())]
#[case::openai_edit("openai/gpt-image-1", edit(), full_base_headers())]
#[tokio::test]
async fn excessive_image_headers_fail_before_connecting(
    #[case] model: &str,
    #[case] request: Request<Body>,
    #[case] extra: String,
) {
    let denied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fixture = fixture(denied.local_addr().unwrap(), Provider(model, &extra));
    let response = timeout(Duration::from_secs(5), send(&fixture, request))
        .await
        .unwrap();
    assert_envelope(&response, (400, "invalid_request_error"));
    assert!(
        error_field(&response, "message")
            .as_str()
            .unwrap()
            .contains("extra_headers")
    );
    assert!(denied.accept().now_or_never().is_none());
}
