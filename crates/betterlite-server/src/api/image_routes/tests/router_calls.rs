use std::net::SocketAddr;
use std::sync::Arc;

use axum::Extension;
use axum::body::Body;
use axum::http::Request;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use super::{
    ANSWER, Answer, Captured, Fixture, answer, assert_envelope, edit_request, executor, form_of,
    generation_request, header_of, load, lock, mount, state_for, uploads_of,
};
use crate::api::llm_api_exception::logged_model_id;
use crate::app::inference::router_calls::router_calls;

const HEADERS: [(&str, &str); 2] = [
    ("content-type", "application/json"),
    ("x-request-id", "upstream-id"),
];
const FAILED: &str = r#"{"error":{"message":"provider failed","type":"server_error"}}"#;

fn fixture(address: SocketAddr, settings: &str) -> Fixture {
    let source = format!(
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
    );
    let config = load(&source);
    Fixture::new(&config, executor(&config))
}

fn generate() -> Request<Body> {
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

async fn send(fixture: &Fixture, request: Request<Body>) -> Answer {
    answer(fixture.router.clone().oneshot(request).await.unwrap()).await
}

fn assert_retry(answered: &Answer, model_id: &str) {
    let headers = &answered.headers;
    assert_eq!(answered.status, 200, "{:?}", answered.body);
    assert_eq!(headers["x-litellm-attempted-retries"], "1");
    assert_eq!(headers["x-litellm-model-id"], model_id);
    assert_eq!(headers["llm_provider-x-request-id"], "upstream-id");
    assert!(headers.contains_key("x-litellm-response-duration-ms"));
    let body = answered.body.as_ref().unwrap();
    assert!(body.get("_hidden_params").is_none());
}

fn replies() -> Vec<Vec<u8>> {
    vec![
        reply("500 Failed", &HEADERS, FAILED),
        reply("200 OK", &HEADERS, ANSWER),
    ]
}

#[tokio::test]
async fn generation_retries_without_request_state() {
    let upstream = serve_each(replies()).unwrap();
    let fixture = fixture(upstream.address, "num_retries: 1");
    let result = send(&fixture, generate()).await;
    assert_retry(&result, "picked");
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
    let fixture = fixture(upstream.address, "num_retries: 1");
    let result = send(&fixture, edit()).await;
    assert_retry(&result, "edited");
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
    let headers = [
        HEADERS[0],
        HEADERS[1],
        ("x-ratelimit-remaining-requests", "7"),
    ];
    let upstream = serve_each(vec![reply("400 Bad Request", &headers, FAILED)]).unwrap();
    let fixture = fixture(upstream.address, "num_retries: 0");
    let result = send(&fixture, edit()).await;
    assert_envelope(&result, (400, "invalid_request_error"));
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
        "num_retries: 0\n  fallbacks: [{pictures: [art]}]",
    );
    let result = send(&fixture, generate()).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    assert_eq!(result.headers["x-litellm-attempted-fallbacks"], "1");
    assert_eq!(result.headers["x-litellm-model-id"], "edited");
    let requests = upstream.finish().unwrap();
    assert!(requests[0].body.contains("dall-e-3"));
    assert!(requests[1].body.contains("gpt-image-1"));
}

#[tokio::test]
async fn only_the_edit_exposes_retry_after_for_a_cooled_group() {
    let fixture = fixture("127.0.0.1:1".parse().unwrap(), "num_retries: 0");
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
async fn generation_rejects_disabled_mock_parameters() {
    let fixture = fixture("127.0.0.1:1".parse().unwrap(), "num_retries: 0");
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
    let fixture = fixture(upstream.address, "num_retries: 0");
    let request = generation_request(
        "/images/generations",
        r#"{"model":"openai/dall-e-3","prompt":"paint"}"#,
    );
    let result = send(&fixture, request).await;
    assert_eq!(result.status, 200, "{:?}", result.body);
    assert_eq!(result.headers["x-litellm-model-id"], "picked");
    assert!(upstream.finish().unwrap()[0].body.contains("paint"));
}

#[tokio::test]
async fn explicit_credentials_run_direct_without_a_router() {
    let upstream = serve_each(vec![reply("200 OK", &HEADERS, ANSWER)]).unwrap();
    let mut fixture = fixture(upstream.address, "num_retries: 0");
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
