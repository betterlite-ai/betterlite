#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Extension;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_core::operation::embedding::{
    EmbeddingCall, EmbeddingCallInput, EmbeddingFailure, EmbeddingResult,
};
use betterlite_http_fixture::{
    error::FixtureError,
    reply::reply,
    server::{Serving, serve},
};
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest};
use betterlite_openai::request::EmbeddingRow;
use betterlite_provider::openai_dispatch::OpenAi;
use betterlite_provider::operation::OperationRequest;
use betterlite_provider::prepared::PreparedRequest;
use betterlite_provider::prepared::deployment::Deployment;
use betterlite_provider::provider::Provider;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::ExposeSecret;
use serde::Deserialize;
use serde::de::IgnoredAny;
use tower::ServiceExt as _;

use crate::proxy_router::tests::router_over;
use crate::routes::embeddings::embedding_routes;
use crate::routes::tests::{executor_and_shared, state_for, state_in};
use crate::server::chat_setup::chat_executor;
use crate::state::ServerState;

use super::{CallError, RowSource, embedding_operation, studio_embedding_settings};

const GEMINI_EMBEDDING: &str =
    "model_list:\n  - model_name: g\n    litellm_params:\n      model: gemini/text-embedding-004\n";

fn loaded(environment: &BTreeMap<String, String>, source: &str) -> (ChatExecutor, Deployment) {
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(source)
    .unwrap();
    let executor = chat_executor(&config, environment, StdRng::seed_from_u64(3)).unwrap();
    let inputs = Deployment::from_chat(&executor.deployments[0]);
    (executor, inputs)
}

fn gemini_embedding(
    environment: &BTreeMap<String, String>,
    litellm_settings: Option<&str>,
    params: &str,
) -> (ChatExecutor, Deployment) {
    let settings =
        litellm_settings.map_or_else(String::new, |text| format!("litellm_settings:\n{text}"));
    loaded(
        environment,
        &format!("{settings}{GEMINI_EMBEDDING}{params}"),
    )
}

// main.py's gemini embedding key: the explicit key, GOOGLE_API_KEY or GEMINI_API_KEY, litellm.api_key
#[test]
fn a_gemini_embedding_takes_the_google_key_before_the_gemini_key_and_the_environment_base() {
    let environment = BTreeMap::from([
        (String::from("GOOGLE_API_KEY"), String::from("google-key")),
        (String::from("GEMINI_API_KEY"), String::from("gemini-key")),
        (
            String::from("GEMINI_API_BASE"),
            String::from("https://env.example"),
        ),
    ]);
    let (executor, mut inputs) = gemini_embedding(&environment, None, "");
    assert!(inputs.api_key.is_none());
    assert!(inputs.api_base.is_empty());
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(
        inputs.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("google-key")
    );
    assert_eq!(inputs.api_base, "https://env.example");
}

#[test]
fn a_gemini_embedding_falls_back_to_the_gemini_key() {
    let environment =
        BTreeMap::from([(String::from("GEMINI_API_KEY"), String::from("gemini-key"))]);
    let (executor, mut inputs) = gemini_embedding(&environment, None, "");
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(
        inputs.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("gemini-key")
    );
}

// litellm_settings.api_key is litellm.api_key, the last key before the Studio call fails
#[test]
fn a_gemini_embedding_takes_litellm_settings_api_key_without_an_environment_key() {
    let environment = BTreeMap::new();
    let (executor, mut inputs) =
        gemini_embedding(&environment, Some("  api_key: settings-key\n"), "");
    assert!(inputs.api_key.is_none());
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(
        inputs.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("settings-key")
    );
}

// the deployment's own api_base is first in main.py's chain, so the environment base never overwrites it
#[test]
fn an_explicit_deployment_base_beats_the_environment_base() {
    let environment = BTreeMap::from([
        (String::from("GEMINI_API_KEY"), String::from("gemini-key")),
        (
            String::from("GEMINI_API_BASE"),
            String::from("https://env.example"),
        ),
    ]);
    let (executor, mut inputs) = gemini_embedding(
        &environment,
        None,
        "      api_base: https://deployment.example\n",
    );
    assert_eq!(inputs.api_base, "https://deployment.example");
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(inputs.api_base, "https://deployment.example");
}

#[test]
fn studio_embeddings_ignore_palm_and_empty_environment_keys() {
    let environment = BTreeMap::from([
        (String::from("GOOGLE_API_KEY"), String::new()),
        (String::from("GEMINI_API_KEY"), String::new()),
        (String::from("PALM_API_KEY"), String::from("palm-key")),
    ]);
    let (executor, mut inputs) = gemini_embedding(&environment, None, "");
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert!(inputs.api_key.is_none());
}

const OPENAI_EMBEDDING: &str =
    "model_list:\n  - model_name: e\n    litellm_params:\n      api_key: sk-test\n";

fn operation(
    executor: &ChatExecutor,
    inputs: &Deployment,
    body: &str,
) -> Result<OperationRequest, CallError<EmbeddingError>> {
    let request: EmbeddingRequest = serde_json::from_str(body).unwrap();
    let row = EmbeddingRow::default();
    let slug = Provider::slug(&executor.deployments[0]);
    embedding_operation(slug, inputs, &request, row, false)
        .map(|(sent, _)| OperationRequest::Embedding(Box::new(sent)))
}

fn sent(result: Result<OperationRequest, CallError<EmbeddingError>>) -> EmbeddingRequest {
    let Ok(OperationRequest::Embedding(operation)) = result else {
        panic!("the request passes the parameter check");
    };
    operation.request
}

const OLDER: &str = "      model: openai/text-embedding-ada-002\n";
const NEWER: &str = "      model: openai/text-embedding-3-small\n";

#[test]
fn an_older_openai_model_refuses_dimensions_before_any_provider_call() {
    let (executor, inputs) = loaded(&BTreeMap::new(), &format!("{OPENAI_EMBEDDING}{OLDER}"));
    let refused = operation(&executor, &inputs, r#"{"input":"a","dimensions":8}"#);
    let Err(CallError::Route(EmbeddingError::Unsupported { name })) = refused else {
        panic!("dimensions is refused as a 400");
    };
    assert_eq!(name, "dimensions");
}

#[rstest]
#[case::global_flag(
    "litellm_settings:\n  drop_params: true\n",
    "",
    r#"{"input":"a","dimensions":8}"#
)]
#[case::deployment_flag("", "      drop_params: true\n", r#"{"input":"a","dimensions":8}"#)]
#[case::call_flag("", "", r#"{"input":"a","dimensions":8,"drop_params":true}"#)]
fn either_drop_flag_drops_dimensions_on_an_older_model(
    #[case] settings: &str,
    #[case] params: &str,
    #[case] body: &str,
) {
    let (executor, inputs) = loaded(
        &BTreeMap::new(),
        &format!("{settings}{OPENAI_EMBEDDING}{OLDER}{params}"),
    );
    let request = sent(operation(&executor, &inputs, body));
    assert_eq!(request.dimensions, None);
    assert!(!request.passthrough.contains_key("drop_params"));
}

#[rstest]
#[case::allowed(
    OLDER,
    r#"{"input":"a","dimensions":8,"allowed_openai_params":["dimensions"]}"#
)]
#[case::newer_model(NEWER, r#"{"input":"a","dimensions":8}"#)]
fn dimensions_stay_when_allowed_or_supported(#[case] params: &str, #[case] body: &str) {
    let (executor, inputs) = loaded(&BTreeMap::new(), &format!("{OPENAI_EMBEDDING}{params}"));
    let request = sent(operation(&executor, &inputs, body));
    assert_eq!(request.dimensions, Some(8));
}

#[test]
fn additional_drop_params_removes_user_and_keeps_dimensions() {
    let (executor, inputs) = loaded(&BTreeMap::new(), &format!("{OPENAI_EMBEDDING}{NEWER}"));
    let body = r#"{"input":"a","dimensions":8,"user":"u1","additional_drop_params":["user"]}"#;
    let request = sent(operation(&executor, &inputs, body));
    assert_eq!(request.user, None);
    assert_eq!(request.dimensions, Some(8));
}

// the Studio adapter maps its own options, so the gateway hands it the request as the caller sent it
#[test]
fn a_provider_outside_the_check_gets_the_request_unchanged() {
    let (executor, inputs) = gemini_embedding(&BTreeMap::new(), None, "");
    let body = r#"{"input":"a","dimensions":8,"drop_params":true}"#;
    let request = sent(operation(&executor, &inputs, body));
    assert_eq!(request.dimensions, Some(8));
    assert!(request.passthrough.contains_key("drop_params"));
}

#[test]
fn the_openai_gateway_sends_the_merged_headers_and_keeps_the_maps_out_of_the_body() {
    let (executor, inputs) = loaded(&BTreeMap::new(), &format!("{OPENAI_EMBEDDING}{NEWER}"));
    let body = r#"{"input":"a","headers":{"x-shared":"base","x-base":"1"},"extra_headers":{"x-shared":"extra","authorization":"Bearer caller-secret"},"default_headers":{"x-default":"1"}}"#;
    let request: EmbeddingRequest = serde_json::from_str(body).unwrap();
    let slug = Provider::slug(&executor.deployments[0]);
    let Ok((checked, transport)) =
        embedding_operation(slug, &inputs, &request, EmbeddingRow::default(), false)
    else {
        panic!("the request passes the parameter check");
    };
    let printed = format!("{checked:?}");
    assert!(printed.contains("text-embedding-3-small"), "{printed}");
    assert!(!printed.contains("caller-secret"), "{printed}");
    let prepared = Provider::OpenAi(OpenAi)
        .prepare(
            &OperationRequest::Embedding(Box::new(checked)),
            &inputs,
            &executor.catalog,
        )
        .and_then(|sent| transport.apply(sent))
        .unwrap();
    let PreparedRequest::Embedding(embedding) = prepared else {
        panic!("an embedding prepares the embedding request");
    };
    let headers = &embedding.http.headers;
    assert_eq!(headers.get("x-shared").unwrap(), "extra");
    assert_eq!(headers.get("x-base").unwrap(), "1");
    assert_eq!(headers.get("x-default"), None);
    assert_eq!(
        headers.get("authorization").unwrap(),
        "Bearer caller-secret"
    );
    assert!(!format!("{embedding:?}").contains("caller-secret"));
    let sent_body: BTreeMap<String, IgnoredAny> =
        serde_json::from_slice(&embedding.http.body).unwrap();
    assert_eq!(
        sent_body.keys().map(String::as_str).collect::<Vec<_>>(),
        ["input", "model"]
    );
}

const AZURE_ANSWER: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.1],"index":0}],"model":"embed-up","usage":{"prompt_tokens":1,"total_tokens":1}}"#;

fn json_server(body: &str) -> Serving {
    serve(
        reply("200 OK", &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap()
}

async fn posted(list: &str, routed: bool, body: &str) -> Response {
    posted_with("", list, routed, body).await
}

// the row is served from the startup config, or from the router catalog the way a database row is
async fn posted_with(settings: &str, list: &str, routed: bool, body: &str) -> Response {
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let startup = if routed { "  []" } else { list };
    let config = loader
        .load(&format!("{settings}model_list:\n{startup}"))
        .unwrap();
    let state = if routed {
        let (chat, shared) = executor_and_shared(&config, BTreeMap::new(), None);
        let entries = serde_saphyr::from_str(list).unwrap();
        assert!(shared.router.install(router_over(&config, entries)));
        Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(shared)))
    } else {
        state_for(&config)
    };
    post_to(state, None, body).await
}

async fn post_to(
    state: Arc<ServerState>,
    vertex: Option<Arc<dyn EmbeddingCall>>,
    body: &str,
) -> Response {
    let chat = Arc::clone(&state.executor);
    let routes =
        embedding_routes(chat, vertex, None, state.embedding_runtimes()).layer(Extension(state));
    let request = Request::post("/v1/embeddings")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    routes.oneshot(request).await.unwrap()
}

// main.py's Azure embedding branch reads api_version, azure_ad_token and both header maps from the deployment the router spread in
#[rstest]
#[tokio::test]
async fn a_token_only_azure_row_embeds_with_its_own_version_token_and_headers(
    #[values(false, true)] routed: bool,
) {
    let upstream = json_server(AZURE_ANSWER);
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: azure/embed-up, api_base: 'http://{}', api_version: '2024-02-01', azure_ad_token: row-token, default_headers: {{x-default: '1', x-base: default}}, headers: {{x-base: '1', x-shared: base}}, extra_headers: {{x-row: '1', x-shared: extra}}}}\n",
        upstream.address
    );
    let body = r#"{"model":"emb","input":"hello"}"#;
    let response = posted(&list, routed, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    let head = sent.head.to_lowercase();
    assert!(
        head.starts_with("post /openai/deployments/embed-up/embeddings?api-version=2024-02-01 "),
        "{head}"
    );
    assert!(head.contains("x-default: 1"), "{head}");
    assert!(head.contains("authorization: bearer row-token"), "{head}");
    assert!(head.contains("x-row: 1"), "{head}");
    assert!(head.contains("x-base: 1"), "{head}");
    assert!(head.contains("x-shared: extra"), "{head}");
    assert!(!head.contains("api-key"), "{head}");
    assert!(!sent.body.contains("headers"), "{}", sent.body);
    assert!(!sent.body.contains("row-token"), "{}", sent.body);
}

const BASE64_ANSWER: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":"AAAAAA==","index":0}],"model":"text-embedding-3-small","usage":{"prompt_tokens":1,"total_tokens":1}}"#;

// router.py spreads the row's litellm_params under the call before main.py builds the OpenAI request
#[rstest]
#[tokio::test]
async fn an_openai_row_sends_its_own_dimensions_format_and_headers(
    #[values(false, true)] routed: bool,
) {
    let upstream = json_server(BASE64_ANSWER);
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: openai/text-embedding-3-small, api_base: 'http://{}/v1', api_key: sk-test, dimensions: 8, encoding_format: base64, user: row-user, extra_body: {{custom: 1}}, headers: {{x-base: '1', x-shared: base}}, extra_headers: {{x-row: '1', x-shared: extra}}}}\n",
        upstream.address
    );
    let response = posted(&list, routed, r#"{"model":"emb","input":"hello"}"#).await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    let head = sent.head.to_lowercase();
    assert!(head.contains("x-base: 1"), "{head}");
    assert!(head.contains("x-row: 1"), "{head}");
    assert!(head.contains("x-shared: extra"), "{head}");
    let body: BTreeMap<String, IgnoredAny> = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(
        body.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "custom",
            "dimensions",
            "encoding_format",
            "input",
            "model",
            "user"
        ]
    );
    assert!(sent.body.contains(r#""dimensions":8"#), "{}", sent.body);
    assert!(sent.body.contains(r#""user":"row-user""#), "{}", sent.body);
    assert!(sent.body.contains(r#""custom":1"#), "{}", sent.body);
    assert!(
        sent.body.contains(r#""encoding_format":"base64""#),
        "{}",
        sent.body
    );
}

// main.py checks the row's dimensions before it sends, and before it answers with a configured mock
#[rstest]
#[tokio::test]
async fn an_older_openai_row_with_dimensions_is_refused_before_any_answer(
    #[values(false, true)] routed: bool,
    #[values("", ", mock_response: [0.1]")] mock: &str,
) {
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: openai/text-embedding-ada-002, api_base: 'http://127.0.0.1:9/v1', api_key: sk-test, dimensions: 8{mock}}}\n"
    );
    let response = posted(&list, routed, r#"{"model":"emb","input":"hello"}"#).await;
    assert_refused(response, "dimensions").await;
}

#[derive(Deserialize)]
struct Refusal {
    error: Refused,
}

#[derive(Deserialize)]
struct Refused {
    #[serde(rename = "type")]
    kind: String,
    param: Option<String>,
    code: String,
    message: String,
}

async fn assert_refused(response: Response, field: &str) {
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = to_bytes(response.into_body(), 4096).await.unwrap();
    let refusal: Refusal = serde_json::from_slice(&text).unwrap();
    assert_eq!(refusal.error.kind, "invalid_request_error");
    assert_eq!(refusal.error.param, None);
    assert_eq!(refusal.error.code, "400");
    assert!(refusal.error.message.contains(field));
}

fn older_row(address: SocketAddr, extra: &str) -> String {
    format!(
        "- model_name: emb\n  litellm_params: {{model: openai/text-embedding-ada-002, api_base: 'http://{address}/v1', api_key: sk-test{extra}}}\n"
    )
}

// UnsupportedParamsError is a 400 invalid_request_error, raised before any request leaves
#[rstest]
#[tokio::test]
async fn a_call_with_dimensions_on_an_older_model_gets_the_full_refusal(
    #[values(false, true)] routed: bool,
) {
    let upstream = json_server(AZURE_ANSWER);
    let list = older_row(upstream.address, "");
    let body = r#"{"model":"emb","input":"hello","dimensions":8}"#;
    let response = posted(&list, routed, body).await;
    assert_refused(response, "dimensions").await;
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[tokio::test]
async fn malformed_extra_body_names_the_field_before_dispatch(#[values(false, true)] routed: bool) {
    let upstream = serve(reply("200 OK", &[], AZURE_ANSWER), Duration::ZERO).unwrap();
    let list = older_row(upstream.address, "");
    let body = r#"{"model":"emb","input":"hello","extra_body":[1]}"#;
    let response = posted(&list, routed, body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let text = to_bytes(response.into_body(), 4096).await.unwrap();
    let message = str::from_utf8(&text).unwrap();
    assert!(message.contains("extra_body"), "{message}");
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::allowed(
    "",
    r#"{"model":"emb","input":"hello","dimensions":8,"allowed_openai_params":["dimensions"]}"#,
    true
)]
#[case::call_drop_flag(
    "",
    r#"{"model":"emb","input":"hello","dimensions":8,"drop_params":true}"#,
    false
)]
#[case::row_drop_flag(
    ", drop_params: true",
    r#"{"model":"emb","input":"hello","dimensions":8}"#,
    false
)]
#[tokio::test]
async fn allowed_or_dropped_dimensions_reach_the_provider_as_the_policy_says(
    #[case] extra: &str,
    #[case] body: &str,
    #[case] kept: bool,
    #[values(false, true)] routed: bool,
) {
    let upstream = json_server(AZURE_ANSWER);
    let list = older_row(upstream.address, extra);
    let response = posted(&list, routed, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap().body;
    assert_eq!(sent.contains(r#""dimensions":8"#), kept, "{sent}");
    assert!(!sent.contains("drop_params"), "{sent}");
    assert!(!sent.contains("allowed_openai_params"), "{sent}");
}

// litellm.drop_params alone drops the dimensions an older model refuses, with no flag on the row or the call
#[rstest]
#[tokio::test]
async fn the_global_drop_flag_drops_dimensions_before_the_provider_call(
    #[values(false, true)] routed: bool,
) {
    let upstream = json_server(AZURE_ANSWER);
    let list = older_row(upstream.address, "");
    let settings = "litellm_settings:\n  drop_params: true\n";
    let body = r#"{"model":"emb","input":"hello","dimensions":8}"#;
    let response = posted_with(settings, &list, routed, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap().body;
    assert!(!sent.contains("dimensions"), "{sent}");
}

// the row's map and the call's map are capped together, and an oversized pair is the caller's 400
#[rstest]
#[case::count(1024, 1)]
#[case::bytes(1, 0xEFFD)]
#[tokio::test]
async fn azure_header_maps_over_the_caps_together_answer_400(
    #[case] count: usize,
    #[case] width: usize,
) {
    let list = "- model_name: emb\n  litellm_params: {model: azure/embed-up, api_base: 'http://127.0.0.1:9', api_key: k, headers: {x-row: '1'}}\n";
    let value = "v".repeat(width);
    let entries: Vec<String> = (0..count)
        .map(|index| format!(r#""x-{index}":"{value}""#))
        .collect();
    let body = format!(
        r#"{{"model":"emb","input":"a","extra_headers":{{{}}}}}"#,
        entries.join(",")
    );
    let response = posted(list, false, &body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

#[test]
fn malformed_startup_allowlist_names_the_field() {
    let source = format!("{OPENAI_EMBEDDING}{OLDER}      allowed_openai_params: dimensions\n");
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let Err(ConfigError::InvalidScalar { path, .. }) = loader.load(&source) else {
        panic!("a scalar cannot supply the deployment allowlist");
    };
    assert_eq!(path, "model_list.0.litellm_params.allowed_openai_params");
}

#[test]
fn selected_startup_row_reads_client_settings_from_its_loaded_parameters() {
    let source = format!(
        "{OPENAI_EMBEDDING}{OLDER}      max_retries: 3\n      default_headers: {{x-default: '1'}}\n      allowed_openai_params: [dimensions]\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let settings = RowSource::startup(&config, 0).unwrap();
    let defaults = &config.sections.deployment_request_params.embeddings[0];
    let Ok(row) = settings.options(defaults) else {
        panic!("the loaded client settings convert");
    };
    assert_eq!(row.allowed_openai_params.unwrap(), ["dimensions"]);
    assert_eq!(&row.default_headers.unwrap()["x-default"], "1");
    assert_eq!(row.max_retries, Some(3));
    assert!(!row.passthrough.contains_key("api_key"));
}

#[test]
fn row_source_carries_the_rows_embedding_options() {
    let source = "model_list:\n  - model_name: o\n    litellm_params:\n      model: azure/embed-up\n      api_base: https://azure.test\n      api_version: '2024-02-01'\n      azure_ad_token: row-token\n      dimensions: 8\n      encoding_format: base64\n      user: row-user\n      extra_body: {custom: 1}\n      headers: {x-base: '1'}\n      extra_headers: {x-row: '1'}\n";
    let loader = ConfigLoader {
        lookup: BTreeMap::new(),
    };
    let config = loader.load(source).unwrap();
    let defaults = &config.sections.deployment_request_params.embeddings[0];
    let row_source = RowSource::startup(&config, 0).unwrap();
    let Ok(row) = row_source.options(defaults) else {
        panic!("the row converts");
    };
    assert_eq!(row.dimensions, Some(8));
    assert_eq!(row.encoding_format.as_deref(), Some("base64"));
    assert_eq!(row.user.as_deref(), Some("row-user"));
    assert!(row.extra_body.is_some());
    let headers = row.headers.unwrap();
    assert_eq!(headers.get("x-base").map(String::as_str), Some("1"));
    let extra = row.extra_headers.unwrap();
    assert_eq!(extra.get("x-row").map(String::as_str), Some("1"));
    assert_eq!(row.api_version.as_deref(), Some("2024-02-01"));
    assert_eq!(
        row.azure_ad_token.as_ref().map(ExposeSecret::expose_secret),
        Some("row-token")
    );
}

#[test]
fn studio_embeddings_keep_the_explicit_key_and_prefer_the_settings_base() {
    let environment = BTreeMap::from([
        (String::from("GOOGLE_API_KEY"), String::from("google-key")),
        (
            String::from("GEMINI_API_BASE"),
            String::from("https://env.example"),
        ),
    ]);
    let (executor, mut inputs) = gemini_embedding(
        &environment,
        Some("  api_base: https://settings.example\n"),
        "      api_key: deployed-key\n",
    );
    studio_embedding_settings(&mut inputs, &executor.vertex_dispatch_settings);
    assert_eq!(
        inputs.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("deployed-key")
    );
    assert_eq!(inputs.api_base, "https://settings.example");
}

#[rstest]
#[tokio::test]
async fn deployment_dimensions_permission_yields_to_an_explicit_empty_call_list(
    #[values(false, true)] routed: bool,
) {
    let upstream = serve(reply("200 OK", &[], AZURE_ANSWER), Duration::ZERO).unwrap();
    let list = older_row(upstream.address, ", allowed_openai_params: [dimensions]");
    let denied = r#"{"model":"emb","input":"hello","dimensions":8,"allowed_openai_params":[]}"#;
    assert_refused(posted(&list, routed, denied).await, "dimensions").await;
    let allowed = r#"{"model":"emb","input":"hello","dimensions":8}"#;
    let response = posted(&list, routed, allowed).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = upstream.finish().unwrap().body;
    assert!(body.contains(r#""dimensions":8"#), "{body}");
    assert!(!body.contains("allowed_openai_params"), "{body}");
}

const COHERE_ANSWER: &str =
    r#"{"embeddings":{"float":[[0.1,0.2]]},"meta":{"billed_units":{"input_tokens":2}}}"#;

async fn assert_mock_response(response: Response, expected: StatusCode, field: &str) {
    if expected == StatusCode::BAD_REQUEST {
        assert_refused(response, field).await;
    } else {
        assert_eq!(response.status(), expected);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        let text = str::from_utf8(&bytes).unwrap();
        assert!(text.contains(r#""embedding":[0.1]"#), "{text}");
    }
}

#[rstest]
#[case::mistral("mistral-embed", StatusCode::OK)]
#[case::before_catalog("amazon.titan-embed-text-v1", StatusCode::OK)]
#[case::after_prefix("watsonx/mistral-embed", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn mock_uses_the_api_base_before_the_model_catalog(
    #[case] model: &str,
    #[case] expected: StatusCode,
    #[values(false, true)] routed: bool,
    #[values(false, true)] inherited: bool,
) {
    let explicit = r#"{"model":"emb","input":"a","encoding_format":"float"}"#;
    let (options, body) = if inherited {
        (", encoding_format: float", r#"{"model":"emb","input":"a"}"#)
    } else {
        ("", explicit)
    };
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: {model}, api_base: 'https://api.mistral.ai/v1', mock_response: [0.1]{options}}}\n"
    );
    let response = posted(&list, routed, body).await;
    assert_mock_response(response, expected, "encoding_format").await;
}

#[rstest]
#[case::bedrock("cohere.embed-english-v3", StatusCode::OK)]
#[case::cohere("embed-english-v3.0", StatusCode::OK)]
#[case::titan_v1("amazon.titan-embed-text-v1", StatusCode::BAD_REQUEST)]
#[case::declared("watsonx/cohere.embed-english-v3", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn mock_checks_dimensions_against_the_inferred_provider(
    #[case] model: &str,
    #[case] expected: StatusCode,
    #[values(false, true)] routed: bool,
) {
    let list =
        format!("- model_name: emb\n  litellm_params: {{model: {model}, mock_response: [0.1]}}\n");
    let body = r#"{"model":"emb","input":"a","dimensions":8}"#;
    let response = posted(&list, routed, body).await;
    assert_mock_response(response, expected, "dimensions").await;
}

#[rstest]
#[case::unsupported("", StatusCode::BAD_REQUEST)]
#[case::drop(r#","drop_params":true"#, StatusCode::OK)]
#[case::named(
    r#","additional_drop_params":["user","encoding_format"]"#,
    StatusCode::OK
)]
#[tokio::test]
async fn mock_checks_named_parameters_before_returning_a_response(
    #[case] policy: &str,
    #[case] expected: StatusCode,
    #[values("gemini/text-embedding-004", "lm_studio/embed", "watsonx/embed")] model: &str,
    #[values("user", "encoding_format")] name: &str,
    #[values(false, true)] routed: bool,
) {
    let list =
        format!("- model_name: emb\n  litellm_params: {{model: {model}, mock_response: [0.1]}}\n");
    let body = format!(r#"{{"model":"emb","input":"a","{name}":"int8"{policy}}}"#);
    let response = posted(&list, routed, &body).await;
    assert_mock_response(response, expected, name).await;
}

#[rstest]
#[case::unsupported("", StatusCode::BAD_REQUEST)]
#[case::drop(", drop_params: true", StatusCode::OK)]
#[case::remove(", additional_drop_params: [user]", StatusCode::OK)]
#[tokio::test]
async fn deployment_options_are_checked_before_answering_a_mock(
    #[case] policy: &str,
    #[case] expected: StatusCode,
    #[values("mistral/mistral-embed", "gemini/text-embedding-004", "watsonx/embed")] model: &str,
    #[values(false, true)] routed: bool,
) {
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: {model}, mock_response: [0.1], user: row{policy}}}\n"
    );
    let body = r#"{"model":"emb","input":"hello"}"#;
    let response = posted(&list, routed, body).await;
    assert_mock_response(response, expected, "user").await;
}

#[rstest]
#[case::row_drops_format(
    r#"{"model":"emb","input":"hello","user":"u","drop_params":true}"#,
    false
)]
#[case::call_replaces_list(
    r#"{"model":"emb","input":"hello","user":"u","additional_drop_params":["user"]}"#,
    true
)]
#[tokio::test]
async fn mistral_applies_the_effective_drop_list_once(
    #[case] body: &str,
    #[case] kept: bool,
    #[values(false, true)] routed: bool,
) {
    let upstream = serve(reply("200 OK", &[], AZURE_ANSWER), Duration::ZERO).unwrap();
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: mistral/mistral-embed, api_base: 'http://{}/v1', api_key: own, encoding_format: float, additional_drop_params: [encoding_format]}}\n",
        upstream.address
    );
    assert_eq!(posted(&list, routed, body).await.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap().body;
    assert!(sent.contains(r#""model":"mistral-embed""#), "{sent}");
    assert_eq!(
        sent.contains(r#""encoding_format":"float""#),
        kept,
        "{sent}"
    );
    assert!(!sent.contains("user"), "{sent}");
    assert!(!sent.contains("drop_params"), "{sent}");
}

fn cohere_row(address: SocketAddr, extra: &str) -> String {
    format!(
        "- model_name: emb\n  litellm_params: {{model: cohere/embed-v4.0, api_base: 'http://{address}', api_key: own{extra}}}\n"
    )
}

#[rstest]
#[case::row(r#"{"model":"emb","input":"hi"}"#, "int8", "search_query", "END")]
#[case::call(
    r#"{"model":"emb","input":"hi","api_type":"custom","encoding_format":"uint8","input_type":"classification","truncate":"START"}"#,
    "uint8", "classification", "START"
)]
#[case::drop(
    r#"{"model":"emb","input":"hi","input_type":"clustering","additional_drop_params":["encoding_format"]}"#,
    "",
    "clustering",
    "END"
)]
#[tokio::test]
async fn cohere_receives_merged_headers_and_maps_the_retained_format(
    #[case] body: &str,
    #[case] format: &str,
    #[case] input_type: &str,
    #[case] truncate: &str,
    #[values(false, true)] routed: bool,
) {
    let upstream = serve(reply("200 OK", &[], COHERE_ANSWER), Duration::ZERO).unwrap();
    let list = cohere_row(
        upstream.address,
        ", input_type: search_query, truncate: END, encoding_format: int8, headers: {x-row: base, x-shared: base}, extra_headers: {x-shared: extra}",
    );
    assert_eq!(posted(&list, routed, body).await.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    let head = sent.head.to_lowercase();
    assert!(head.contains("x-row: base"), "{head}");
    assert!(head.contains("x-shared: extra"), "{head}");
    assert!(head.contains("authorization: bearer own"), "{head}");
    let data = sent.body;
    assert!(
        data.contains(&format!(r#""input_type":"{input_type}""#)),
        "{data}"
    );
    assert!(
        data.contains(&format!(r#""truncate":"{truncate}""#)),
        "{data}"
    );
    assert!(!data.contains("headers"), "{data}");
    assert!(!data.contains("api_type"), "{data}");
    assert!(!data.contains("encoding_format"), "{data}");
    if format.is_empty() {
        assert!(!data.contains("embedding_types"), "{data}");
    } else {
        assert!(
            data.contains(&format!(r#""embedding_types":["{format}"]"#)),
            "{data}"
        );
    }
}

#[rstest]
#[case::defaults(r#"{"model":"emb","input":"hi"}"#, "passage", "END")]
#[case::call_overrides(
    r#"{"model":"emb","input":"hi","input_type":"query","truncate":"START"}"#,
    "query",
    "START"
)]
#[tokio::test]
async fn nvidia_supplies_input_type_and_truncate_under_the_call(
    #[case] body: &str,
    #[case] input_type: &str,
    #[case] truncate: &str,
    #[values(false, true)] routed: bool,
) {
    let upstream = serve(reply("200 OK", &[], AZURE_ANSWER), Duration::ZERO).unwrap();
    let list = format!(
        "- model_name: emb\n  litellm_params: {{model: nvidia_nim/embed-up, api_base: 'http://{}/v1', api_key: own, input_type: passage, truncate: END}}\n",
        upstream.address
    );
    assert_eq!(posted(&list, routed, body).await.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap().body;
    let fields: BTreeMap<String, String> = serde_json::from_str(&sent).unwrap();
    assert_eq!(&fields["input_type"], input_type);
    assert_eq!(&fields["truncate"], truncate);
    assert!(!fields.contains_key("extra_body"));
}

#[rstest]
#[case::live("")]
#[case::mock(", mock_response: [0.1]")]
#[tokio::test]
async fn cohere_refuses_user_before_sending_or_returning_a_mock(
    #[case] mock: &str,
    #[values(false, true)] routed: bool,
) {
    let upstream = serve(reply("200 OK", &[], COHERE_ANSWER), Duration::ZERO).unwrap();
    let list = cohere_row(upstream.address, mock);
    let body = r#"{"model":"emb","input":"hello","user":"u"}"#;
    assert_refused(posted(&list, routed, body).await, "user").await;
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::drop_unsupported(r#""drop_params":true"#, true)]
#[case::remove_user(r#""additional_drop_params":["user"]"#, true)]
#[case::remove_both(r#""additional_drop_params":["user","dimensions"]"#, false)]
#[tokio::test]
async fn cohere_maps_only_the_remaining_params(
    #[case] policy: &str,
    #[case] kept: bool,
    #[values(false, true)] routed: bool,
) {
    let upstream = json_server(COHERE_ANSWER);
    let list = cohere_row(upstream.address, "");
    let body = format!(r#"{{"model":"emb","input":"hello","user":"u","dimensions":8,{policy}}}"#);
    assert_eq!(posted(&list, routed, &body).await.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap().body;
    assert_eq!(sent.contains(r#""output_dimension":8"#), kept, "{sent}");
    assert!(!sent.contains("user"), "{sent}");
    assert!(!sent.contains("drop_params"), "{sent}");
}

#[rstest]
#[case::together("together_ai")]
#[case::nvidia("nvidia_nim")]
#[case::proxy("litellm_proxy")]
#[tokio::test]
async fn compatible_embeddings_share_the_header_and_format_policy(#[case] slug: &str) {
    let params =
        format!("model: {slug}/embed-up, api_key: own, headers: {{x-row: row, x-shared: row}}");
    let body = r#"{"model":"emb","input":"hello","input_type":"query","extra_headers":{"x-call":"call","x-shared":"extra"}}"#;
    let (head, sent) = sent_under_a_base64_default(&params, body).await;
    assert!(head.contains("x-call: call"), "{head}");
    assert!(head.contains("x-row: row"), "{head}");
    assert!(head.contains("x-shared: extra"), "{head}");
    assert!(!sent.contains("headers"), "{sent}");
    let fields: BTreeMap<String, String> = serde_json::from_str(&sent).unwrap();
    assert_eq!(
        fields.get("encoding_format").map(String::as_str),
        Some("base64")
    );
    assert_eq!(fields.get("input_type").map(String::as_str), Some("query"));
}

// main.py takes the call's format text before the configured default, and a trimmed none in any case drops the field
#[rstest]
#[case::none("none", None)]
#[case::padded_upper_none(" NONE ", None)]
#[case::other_text("uint8", Some("uint8"))]
#[case::empty_takes_the_default("", Some("base64"))]
#[case::typed("float", Some("float"))]
#[tokio::test]
async fn a_client_format_text_reaches_the_openai_format_resolution(
    #[case] format: &str,
    #[case] expected: Option<&str>,
) {
    let params = "model: openai/text-embedding-3-small, api_key: own";
    let body = format!(r#"{{"model":"emb","input":"hello","encoding_format":"{format}"}}"#);
    let (_head, sent) = sent_under_a_base64_default(params, &body).await;
    let fields: BTreeMap<String, String> = serde_json::from_str(&sent).unwrap();
    assert_eq!(fields.get("encoding_format").map(String::as_str), expected);
}

// one row served under LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT=base64; answers the lowercased head and the body the upstream received
async fn sent_under_a_base64_default(params: &str, body: &str) -> (String, String) {
    let upstream = json_server(BASE64_ANSWER);
    let source = format!(
        "model_list:\n- model_name: emb\n  litellm_params: {{{params}, api_base: 'http://{}/v1'}}\n",
        upstream.address
    );
    let env = BTreeMap::from([(
        String::from("LITELLM_DEFAULT_EMBEDDING_ENCODING_FORMAT"),
        String::from("base64"),
    )]);
    let config = ConfigLoader {
        lookup: env.clone(),
    }
    .load(&source)
    .unwrap();
    let response = post_to(state_in(&config, env), None, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = upstream.finish().unwrap();
    (sent.head.to_lowercase(), sent.body)
}

struct InspectVertex;

#[async_trait]
impl EmbeddingCall for InspectVertex {
    async fn embed(
        &self,
        call: EmbeddingCallInput<'_>,
    ) -> Result<EmbeddingResult, EmbeddingFailure> {
        assert_eq!(call.request.user, None);
        assert_eq!(call.request.dimensions, None);
        assert!(!call.request.passthrough.contains_key("drop_params"));
        Ok(EmbeddingResult {
            response: serde_json::from_str(AZURE_ANSWER).unwrap(),
            upstream_headers: HeaderMap::new(),
            upstream_time: Duration::ZERO,
        })
    }
}

#[rstest]
#[case::reject(false, StatusCode::BAD_REQUEST)]
#[case::drop(true, StatusCode::OK)]
#[tokio::test]
async fn installed_vertex_receives_the_checked_parameters(
    #[case] drop_user: bool,
    #[case] expected: StatusCode,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(
        "model_list:\n- model_name: emb\n  litellm_params: {model: vertex_ai/text-embedding-004}\n",
    )
    .unwrap();
    let body = format!(
        r#"{{"model":"emb","input":"hello","user":"u","dimensions":8,"drop_params":{drop_user},"additional_drop_params":["dimensions"]}}"#
    );
    let response = post_to(state_for(&config), Some(Arc::new(InspectVertex)), &body).await;
    assert_eq!(response.status(), expected);
}
