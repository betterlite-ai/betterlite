use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::request::Request as CapturedRequest;
use betterlite_http_fixture::server::{Serving, serve_each};
use rstest::rstest;
use tokio::task::spawn_blocking;
use tower::ServiceExt as _;

use super::{CREATE, RESULT, finish, master_caller, post, reply, routes, serve, state_for};
use crate::api::batch_create_route::tests::vertex_account;
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::auth_context::testing::caller_through_key_stage;

const SEARCH_PATH: &str = "/v1/vector_stores/vs_a/search";
const USER_ROW: &str = r#"{"model_list":[{"model_name":"vs-group","litellm_params":{"model":"openai/text-embedding-3-small","api_key":"sk-user"}}]}"#;
const JSON_HEADERS: [(&str, &str); 1] = [("content-type", "application/json")];

fn user_upstream() -> Serving<Vec<CapturedRequest>> {
    serve_each(vec![
        reply("200 OK", &JSON_HEADERS, RESULT),
        reply("200 OK", &JSON_HEADERS, CREATE),
    ])
    .unwrap()
}

// an upstream that answers one search, so finish reports the first request it got
fn one_answer() -> Serving {
    serve(reply("200 OK", &JSON_HEADERS, RESULT), Duration::ZERO).unwrap()
}

async fn untouched(upstream: Serving) {
    let answered = spawn_blocking(move || upstream.finish()).await.unwrap();
    assert!(matches!(answered, Err(FixtureError::NoRequest)));
}

// config.yaml's rows under the router startup installs, with OPENAI_API_BASE at the user's upstream for a row that names no base
fn routes_for(model_list: &str, user: SocketAddr, settings: ProcessorSettings) -> Router {
    let base = format!("http://{user}/v1");
    let lookup = BTreeMap::from([("OPENAI_API_BASE".to_owned(), base)]);
    let config = ConfigLoader { lookup }
        .load(&format!("model_list:{model_list}"))
        .unwrap();
    let state = state_for(&config);
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    routes(&state, settings)
}

fn proxy_rows(proxy: &Serving) -> String {
    format!(
        "\n  - model_name: vs-group\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{}/v1\n      api_key: sk-config\n",
        proxy.address
    )
}

async fn called(app: &Router, path: &str, body: &str) -> (StatusCode, JsonValue) {
    let request = Request::post(path)
        .header("host", "proxy.local")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app
        .clone()
        .layer(Extension(master_caller()))
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn search_and_create(app: &Router, fields: &str) {
    let search = format!(r#"{{"query":"hello","model":"vs-group"{fields}}}"#);
    let (searched, search_body) = called(app, SEARCH_PATH, &search).await;
    assert_eq!(searched, StatusCode::OK, "{search_body}");
    let create = format!(r#"{{"name":"notes","model":"vs-group"{fields}}}"#);
    let (created, create_body) = called(app, "/v1/vector_stores", &create).await;
    assert_eq!(created, StatusCode::OK, "{create_body}");
}

async fn assert_user_calls(user: Serving<Vec<CapturedRequest>>) {
    let calls = spawn_blocking(move || user.finish())
        .await
        .unwrap()
        .unwrap();
    let [search, create] = calls.as_slice() else {
        panic!("the user's upstream got {} calls", calls.len());
    };
    assert!(
        search
            .line
            .starts_with("POST /v1/vector_stores/vs_a/search "),
        "{}",
        search.line
    );
    assert!(
        create.line.starts_with("POST /v1/vector_stores "),
        "{}",
        create.line
    );
    for sent in [search, create] {
        let head = sent.head.to_ascii_lowercase();
        assert!(head.contains("authorization: bearer sk-user"), "{head}");
        assert!(!sent.body.contains("user_config"), "{}", sent.body);
    }
}

// route_request's api_key and api_base branch comes before its user_config branch, so the proxy's router serves the call
async fn assert_proxy_search(proxy: Serving, user: Serving) {
    let sent = spawn_blocking(move || proxy.finish())
        .await
        .unwrap()
        .unwrap();
    assert!(
        sent.line.starts_with("POST /v1/vector_stores/vs_a/search "),
        "{}",
        sent.line
    );
    untouched(user).await;
}

#[tokio::test]
async fn user_config_search_and_create_reach_the_users_row() {
    let user = user_upstream();
    let proxy = one_answer();
    let settings = ProcessorSettings::default();
    let app = routes_for(&proxy_rows(&proxy), user.address, settings);
    search_and_create(&app, &format!(r#","user_config":{USER_ROW}"#)).await;
    assert_user_calls(user).await;
    untouched(proxy).await;
}

#[tokio::test]
async fn user_config_runs_with_no_startup_rows() {
    let user = user_upstream();
    let app = routes_for(" []\n", user.address, ProcessorSettings::default());
    search_and_create(&app, &format!(r#","user_config":{USER_ROW}"#)).await;
    assert_user_calls(user).await;
}

#[tokio::test]
async fn user_config_environment_reference_is_refused() {
    let user = one_answer();
    let proxy = one_answer();
    let settings = ProcessorSettings::default();
    let app = routes_for(&proxy_rows(&proxy), user.address, settings);
    let config = r#"{"model_list":[{"model_name":"vs-group","litellm_params":{"model":"openai/text-embedding-3-small","api_key":"os.environ/OPENAI_API_KEY"}}]}"#;
    let body = format!(r#"{{"query":"hello","model":"vs-group","user_config":{config}}}"#);
    let (status, answer) = called(&app, SEARCH_PATH, &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let kind = answer.pointer("/error/type").and_then(JsonValue::as_str);
    assert_eq!(kind, Some("invalid_request_error"), "{answer}");
    untouched(user).await;
    untouched(proxy).await;
}

// the vector endpoints raise every route_request failure through _handle_llm_api_exception, so the refusal keeps its param
#[rstest]
#[case::list("[]", "user_config")]
#[case::deployment_account(
    r#"{"model_list":[{"model_name":"vs-group","litellm_params":{"model":"vertex_ai/text-embedding-005","vertex_credentials":"account.json"}}]}"#,
    "vertex_credentials"
)]
#[case::default_account(
    r#"{"default_litellm_params":{"vertex_ai_credentials":"account.json"}}"#,
    "vertex_ai_credentials"
)]
#[case::fallback_account(
    r#"{"context_window_fallbacks":[{"vs-group":[{"model":"backup","vertex_credentials":"account.json"}]}]}"#,
    "vertex_credentials"
)]
#[case::auth_url(
    r#"{"default_fallbacks":[{"model":"backup","gigachat_auth_url":"https://example.invalid"}]}"#,
    "gigachat_auth_url"
)]
#[case::destination(
    r#"{"model_list":[{"model_name":"vs-group","litellm_params":{"model":"openai/text-embedding-3-small","api_base":"http://127.0.0.1:1/v1"}}]}"#,
    "api_base"
)]
#[tokio::test]
async fn user_config_refusal_names_its_field(
    #[case] config: &str,
    #[case] param: &str,
    #[values(SEARCH_PATH, "/v1/vector_stores")] path: &str,
) {
    let user = one_answer();
    let proxy = one_answer();
    let settings = ProcessorSettings::default();
    let app = routes_for(&proxy_rows(&proxy), user.address, settings);
    let body =
        format!(r#"{{"name":"notes","query":"hello","model":"vs-group","user_config":{config}}}"#);
    let (status, answer) = called(&app, path, &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let named = answer.pointer("/error/param").and_then(JsonValue::as_str);
    assert_eq!(named, Some(param), "{answer}");
    let code = answer.pointer("/error/code").and_then(JsonValue::as_str);
    assert_eq!(code, Some("400"), "{answer}");
    untouched(user).await;
    untouched(proxy).await;
}

#[tokio::test]
async fn user_config_loses_to_a_caller_api_key() {
    let user = one_answer();
    let proxy = one_answer();
    let settings = ProcessorSettings::default();
    let app = routes_for(&proxy_rows(&proxy), user.address, settings);
    let body = format!(
        r#"{{"query":"hello","model":"vs-group","api_key":"sk-caller","user_config":{USER_ROW}}}"#
    );
    let (status, answer) = called(&app, SEARCH_PATH, &body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_proxy_search(proxy, user).await;
}

// the proxy's api_base override lands in the data, so a user_config the user router would refuse is never read
#[tokio::test]
async fn user_config_loses_to_an_api_base() {
    let user = one_answer();
    let proxy = one_answer();
    let settings = ProcessorSettings {
        user_model: None,
        user_temperature: None,
        user_request_timeout: None,
        user_max_tokens: None,
        user_api_base: Some(format!("http://{}/v1", proxy.address)),
        version: None,
    };
    let app = routes_for(&proxy_rows(&proxy), user.address, settings);
    let body = r#"{"query":"hello","model":"vs-group","user_config":[]}"#;
    let (status, answer) = called(&app, SEARCH_PATH, body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_proxy_search(proxy, user).await;
}

// The primary provider has no vector search implementation. Only a permitted fallback can call OpenAI.
#[rstest]
#[case::denied(r#"{"api_key":"fixture","models":["primary"]}"#, false)]
#[case::spent(
    r#"{"api_key":"fixture","models":["primary","backup"],"max_budget":1,"spend":2}"#,
    false
)]
#[case::allowed(r#"{"api_key":"fixture","models":["primary","backup"]}"#, true)]
#[tokio::test]
async fn search_checks_fallback_caller(#[case] key: &str, #[case] allowed: bool) {
    let backup = one_answer();
    let config = " []\ngeneral_settings: {enforce_fallback_model_access: true, enforce_fallback_budget: true}\n";
    let app = routes_for(config, backup.address, ProcessorSettings::default());
    let caller = caller_through_key_stage(key);
    let body = r#"{"query":"hello","model":"primary","user_config":{
        "num_retries":0,"fallbacks":[{"primary":["backup"]}],"model_list":[
            {"model_name":"primary","litellm_params":{"model":"hosted_vllm/first"}},
            {"model_name":"backup","litellm_params":{"model":"openai/text-embedding-3-small","api_key":"fixture"}}
        ]}}"#;
    let response = app
        .layer(Extension(caller))
        .oneshot(post(SEARCH_PATH, body))
        .await
        .unwrap();
    if allowed {
        assert_eq!(response.status(), StatusCode::OK);
        assert!(finish(backup).await.unwrap().line.contains("/vs_a/search"));
    } else {
        assert_ne!(response.status(), StatusCode::OK);
        untouched(backup).await;
    }
}

#[rstest]
#[case::object("vertex_credentials", &vertex_account("inline"))]
#[case::text("vertex_ai_credentials", &serde_json::to_string(&vertex_account("inline")).unwrap())]
#[tokio::test]
async fn accepts_inline_accounts(#[case] field: &str, #[case] account: &str) {
    let user = one_answer();
    let app = routes_for(" []\n", user.address, ProcessorSettings::default());
    let body = format!(
        r#"{{
        "query":"hello","model":"vs-group","user_config":{{
            "default_litellm_params":{{"{field}":{account}}},
            "fallbacks":[{{"{field}":["vs-group"]}}],
            "model_list":[{{"model_name":"vs-group","litellm_params":{{"model":"openai/text-embedding-3-small","api_key":"fixture"}}}}]
        }}
    }}"#
    );
    let (status, _) = called(&app, SEARCH_PATH, &body).await;
    assert_eq!(status, StatusCode::OK);
    let sent = finish(user).await.unwrap();
    assert!(!sent.body.contains("private_key"));
}
