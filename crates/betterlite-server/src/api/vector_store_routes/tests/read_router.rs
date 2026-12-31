#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Extension;
use axum::http::{Method, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_server_base::auth_context::testing::{caller_through_key_stage, master_caller};
use rstest::rstest;
use tower::ServiceExt as _;

use super::{DELETED, PAGE, STORE, assert_error, finish, request, send};
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_search_routes::routes;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const GROUP: &str = "completion_model: vs-group";
const ITEM: &str = "/v1/vector_stores/vs_a";
const LIST: &str = "/vector_stores?limit=5";

fn gateway(
    settings: &str,
    launch: Option<&str>,
    status: &str,
    body: &str,
) -> (Router, Serving, Serving) {
    let answer = reply(
        status,
        &[("content-type", "application/json"), ("retry-after", "7")],
        body,
    );
    let deployed = serve(answer.clone(), Duration::ZERO).unwrap();
    let direct = serve(answer, Duration::ZERO).unwrap();
    let source = format!(
        "general_settings: {{{settings}}}
model_list:
  - model_name: vs-group
    litellm_params: {{model: openai/text-embedding-3-small, api_key: sk-deployment, api_base: 'http://{}/v1'}}
router_settings: {{num_retries: 0}}
litellm_settings: {{api_base: 'http://{}/v1'}}
credential_list:
  - credential_name: defaults
    credential_info: {{}}
    credential_values: {{api_key: sk-named, api_base: 'http://{}/named'}}
vector_store_registry:
  - vector_store_name: named
    litellm_params: {{vector_store_id: named, custom_llm_provider: openai, litellm_credential_name: defaults}}
  - vector_store_name: managed
    litellm_params: {{vector_store_id: registered, custom_llm_provider: openai, api_key: sk-registered, litellm_credential_name: defaults}}
  - vector_store_name: gated
    litellm_params: {{vector_store_id: gated, custom_llm_provider: openai, mock_delay: 1}}
  - vector_store_name: alternate
    litellm_params: {{vector_store_id: alternate, custom_llm_provider: openai, api_base: 'http://{}/registered', litellm_credential_name: defaults}}",
        deployed.address, direct.address, direct.address, direct.address,
    );
    let (service, _) = mounted(&source, launch);
    let app = service.layer(Extension(master_caller()));
    (app, deployed, direct)
}

fn mounted(source: &str, launch: Option<&str>) -> (Router, Arc<ServerState>) {
    let lookup = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "sk-direct".to_owned())]);
    let config = ConfigLoader { lookup }.load(source).unwrap();
    let state = state_for(&config);
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    let options = ProcessorSettings {
        user_model: launch.map(str::to_owned),
        user_temperature: None,
        user_request_timeout: None,
        user_max_tokens: None,
        user_api_base: None,
        version: None,
    };
    (routes(&state, options), state)
}

async fn assert_target(used: Serving, unused: Serving, target: &str, key: &str) {
    let sent = finish(used).await.unwrap();
    assert_eq!(sent.line, format!("{target} HTTP/1.1"));
    assert!(sent.body.is_empty());
    let auth = format!("authorization: Bearer {key}");
    assert!(
        sent.head
            .lines()
            .any(|line| line.eq_ignore_ascii_case(&auth))
    );
    assert!(matches!(finish(unused).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::retrieve(Method::GET, ITEM, STORE, "GET /v1/vector_stores/vs_a")]
#[case::list(Method::GET, LIST, PAGE, "GET /v1/vector_stores?limit=5&order=desc")]
#[case::delete(Method::DELETE, ITEM, DELETED, "DELETE /v1/vector_stores/vs_a")]
#[tokio::test]
async fn completion_model_deployment(
    #[case] method: Method,
    #[case] path: &str,
    #[case] answer: &str,
    #[case] target: &str,
) {
    let (app, deployed, direct) = gateway(GROUP, None, "200 OK", answer);
    let (headers, body) = send(app, request(method, path, ""), StatusCode::OK).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(answer).unwrap());
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "stores-call");
    assert!(headers.contains_key("x-litellm-response-duration-ms"));
    assert_target(deployed, direct, target, "sk-deployment").await;
}

#[rstest]
#[case::retrieve(Method::GET, ITEM, STORE, "GET /v1/vector_stores/vs_a")]
#[case::list(
    Method::GET,
    "/v1/vector_stores",
    PAGE,
    "GET /v1/vector_stores?limit=20&order=desc"
)]
#[case::delete(Method::DELETE, ITEM, DELETED, "DELETE /v1/vector_stores/vs_a")]
#[tokio::test]
async fn no_model_uses_sdk_credentials(
    #[case] method: Method,
    #[case] path: &str,
    #[case] answer: &str,
    #[case] target: &str,
) {
    let (app, deployed, direct) = gateway("", None, "200 OK", answer);
    let (headers, body) = send(app, request(method, path, ""), StatusCode::OK).await;
    assert!(headers.contains_key("x-litellm-response-duration-ms"));
    assert_eq!(body, serde_json::from_str::<JsonValue>(answer).unwrap());
    assert_target(direct, deployed, target, "sk-direct").await;
}

#[rstest]
#[case::retrieve(Method::GET, ITEM)]
#[case::list(Method::GET, LIST)]
#[case::delete(Method::DELETE, ITEM)]
#[case::registered(Method::DELETE, "/vector_stores/registered")]
#[tokio::test]
async fn unknown_group_stops_at_router(#[case] method: Method, #[case] path: &str) {
    let (app, deployed, direct) = gateway("completion_model: no-such-group", None, "200 OK", STORE);
    let (_, body) = send(app, request(method, path, ""), StatusCode::BAD_REQUEST).await;
    assert_error(&body, "invalid_request_error", "400", &JsonValue::Null);
    assert!(body.to_string().contains("no-such-group"));
    assert!(matches!(
        finish(deployed).await,
        Err(FixtureError::NoRequest)
    ));
    assert!(matches!(finish(direct).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::retrieve(Method::GET, STORE)]
#[case::delete(Method::DELETE, DELETED)]
#[tokio::test]
async fn registered_key_wins(#[case] method: Method, #[case] answer: &str) {
    let (app, deployed, direct) = gateway(GROUP, None, "200 OK", answer);
    let target = format!("{method} /v1/vector_stores/registered");
    let call = request(method, "/vector_stores/registered", "");
    send(app, call, StatusCode::OK).await;
    assert_target(deployed, direct, &target, "sk-registered").await;
}

#[tokio::test]
async fn delete_uses_configured_deadline() {
    let answer = reply("200 OK", &[("content-type", "application/json")], DELETED);
    let upstream = serve(answer, Duration::from_millis(50)).unwrap();
    let source = format!(
        "model_list: []
litellm_settings: {{api_base: 'http://{}', request_timeout: 10}}
credential_list:
  - credential_name: timed
    credential_info: {{}}
    credential_values: {{request_timeout: 0.001, extra_headers: {{X-API-Key: sk-header}}}}
vector_store_registry:
  - vector_store_name: timed
    litellm_params: {{vector_store_id: timed, custom_llm_provider: openai, litellm_credential_name: timed}}",
        upstream.address
    );
    let (service, _) = mounted(&source, None);
    let app = service.layer(Extension(master_caller()));
    let call = request(Method::DELETE, "/vector_stores/timed", "");
    send(app, call, StatusCode::OK).await;
    let sent = finish(upstream).await.unwrap();
    assert_eq!(sent.line, "DELETE /vector_stores/timed HTTP/1.1");
    assert!(
        sent.head
            .lines()
            .any(|line| line.eq_ignore_ascii_case("X-API-Key: sk-header"))
    );
}

#[tokio::test]
async fn registered_base_wins() {
    let (app, deployed, direct) = gateway(GROUP, None, "200 OK", STORE);
    let call = request(Method::GET, "/vector_stores/alternate", "");
    send(app, call, StatusCode::OK).await;
    let target = "GET /registered/vector_stores/alternate";
    assert_target(direct, deployed, target, "sk-deployment").await;
}

#[rstest]
#[case::deployment(GROUP, "/v1", "sk-deployment")]
#[case::defaults("", "/named", "sk-named")]
#[tokio::test]
async fn named_credentials_fill_gaps(
    #[case] settings: &str,
    #[case] base: &str,
    #[case] key: &str,
) {
    let (app, deployed, direct) = gateway(settings, None, "200 OK", STORE);
    let call = request(Method::GET, "/vector_stores/named", "");
    send(app, call, StatusCode::OK).await;
    let (used, unused) = if settings.is_empty() {
        (direct, deployed)
    } else {
        (deployed, direct)
    };
    let target = format!("GET {base}/vector_stores/named");
    assert_target(used, unused, &target, key).await;
}

#[rstest]
#[case::defaults("", "after=vs_a&before=vs_z&limit=20&order=desc")]
#[case::query(
    "?after=vs_b&before=vs_y&limit=5&order=asc",
    "after=vs_b&before=vs_y&limit=5&order=asc"
)]
#[tokio::test]
async fn live_list_credentials(#[case] query: &str, #[case] expected: &str) {
    let answer = reply("200 OK", &[("content-type", "application/json")], PAGE);
    let upstream = serve(answer, Duration::ZERO).unwrap();
    let source = format!(
        "general_settings: {{{GROUP}}}
model_list:
  - model_name: vs-group
    litellm_params: {{model: openai/text-embedding-3-small, api_base: 'http://{}', litellm_credential_name: live}}
credential_list:
  - credential_name: live
    credential_info: {{}}
    credential_values: {{api_key: sk-stale}}",
        upstream.address
    );
    let (service, state) = mounted(&source, None);
    let app = service.layer(Extension(master_caller()));
    let updated = serde_json::from_str(
        r#"{"credential_name":"live","credential_info":{},"credential_values":{
        "api_key":"sk-rotated","after":"vs_a","before":"vs_z","limit":3,"order":"asc"}}"#,
    )
    .unwrap();
    state.shared.credentials.upsert_credentials(vec![updated]);
    let call = request(Method::GET, &format!("/vector_stores{query}"), "");
    send(app, call, StatusCode::OK).await;
    let sent = finish(upstream).await.unwrap();
    assert!(sent.head.contains("Bearer sk-rotated"));
    assert_eq!(sent.line, format!("GET /vector_stores?{expected} HTTP/1.1"));
}

#[rstest]
#[case::launch("", Some("vs-group"))]
#[case::config_first(GROUP, Some("ignored"))]
#[case::deployment("completion_model: openai/text-embedding-3-small", None)]
#[tokio::test]
async fn uses_pre_call_model(#[case] settings: &str, #[case] launch: Option<&str>) {
    let (app, deployed, direct) = gateway(settings, launch, "200 OK", STORE);
    send(app, request(Method::GET, ITEM, ""), StatusCode::OK).await;
    let target = "GET /v1/vector_stores/vs_a";
    assert_target(deployed, direct, target, "sk-deployment").await;
}

#[rstest]
#[case::retrieve(Method::GET, "[]")]
#[case::delete(Method::DELETE, r#"{"error":{"message":"slow down"}}"#)]
#[tokio::test]
async fn router_keeps_provider_error(#[case] method: Method, #[case] answer: &str) {
    let (app, deployed, direct) = gateway("", None, "429 Too Many Requests", answer);
    let (headers, body) = send(
        app,
        request(method, ITEM, ""),
        StatusCode::TOO_MANY_REQUESTS,
    )
    .await;
    assert_error(&body, "throttling_error", "429", &JsonValue::Null);
    assert_eq!(headers.get("retry-after").unwrap(), "7");
    assert_eq!(headers.get("llm_provider-retry-after").unwrap(), "7");
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "stores-call");
    finish(direct).await.unwrap();
    assert!(matches!(
        finish(deployed).await,
        Err(FixtureError::NoRequest)
    ));
}

#[tokio::test]
async fn no_model_stamps_attempt_time() {
    let answer = r#"{"object":"list","data":[],"_hidden_params":{}}"#;
    let (app, deployed, direct) = gateway("", None, "200 OK", answer);
    let (headers, page) = send(app, request(Method::GET, LIST, ""), StatusCode::OK).await;
    assert!(page.get("_hidden_params").is_none());
    assert!(headers.contains_key("x-litellm-response-duration-ms"));
    let target = "GET /v1/vector_stores?limit=5&order=desc";
    assert_target(direct, deployed, target, "sk-direct").await;
}

fn fallback_gateway() -> (Router, Serving, Serving) {
    let headers = [("content-type", "application/json")];
    let primary = serve(reply("500 Error", &headers, "{}"), Duration::ZERO).unwrap();
    let backup = serve(reply("200 OK", &headers, DELETED), Duration::ZERO).unwrap();
    let source = format!(
        "general_settings: {{completion_model: vs-group, enforce_fallback_model_access: true, enforce_fallback_budget: true}}
litellm_settings: {{api_base: 'http://127.0.0.1:9'}}
model_list:
  - model_name: vs-group
    litellm_params: {{model: openai/text-embedding-3-small, api_key: sk-primary, api_base: 'http://{}'}}
  - model_name: backup
    litellm_params: {{model: openai/text-embedding-3-small, api_key: sk-backup, api_base: 'http://{}'}}
router_settings:
  num_retries: 0
  fallbacks: [{{vs-group: [backup]}}]",
        primary.address, backup.address
    );
    let (service, _) = mounted(&source, None);
    (service, primary, backup)
}

#[tokio::test]
async fn delete_follows_group_fallback() {
    let (service, primary, backup) = fallback_gateway();
    let allowed =
        caller_through_key_stage(r#"{"api_key":"hashed-key","models":["vs-group","backup"]}"#);
    let app = service.layer(Extension(allowed));
    let (_, body) = send(app, request(Method::DELETE, ITEM, ""), StatusCode::OK).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(DELETED).unwrap());
    let primary_call = finish(primary).await.unwrap();
    assert!(primary_call.head.contains("Bearer sk-primary"));
    let backup_call = finish(backup).await.unwrap();
    assert!(backup_call.head.contains("Bearer sk-backup"));
}

#[rstest]
#[case::restricted(r#"{"api_key":"hashed-key","models":["vs-group"]}"#)]
#[case::spent(
    r#"{"api_key":"hashed-key","models":["vs-group","backup"],"spend":10,"max_budget":5}"#
)]
#[tokio::test]
async fn delete_fallback_checks_caller(#[case] key: &str) {
    let (service, primary, backup) = fallback_gateway();
    let app = service.layer(Extension(caller_through_key_stage(key)));
    let call = request(Method::DELETE, ITEM, "");
    let response = app.oneshot(call).await.unwrap();
    assert!(response.status().is_server_error());
    let primary_call = finish(primary).await.unwrap();
    assert!(primary_call.head.contains("Bearer sk-primary"));
    assert!(matches!(finish(backup).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn mock_check_precedes_routing() {
    let (app, deployed, direct) = gateway(GROUP, None, "200 OK", STORE);
    let call = request(Method::GET, "/vector_stores/gated", "");
    let (_, body) = send(app, call, StatusCode::BAD_REQUEST).await;
    assert!(body.to_string().contains("mock_delay"));
    assert!(matches!(
        finish(deployed).await,
        Err(FixtureError::NoRequest)
    ));
    assert!(matches!(finish(direct).await, Err(FixtureError::NoRequest)));
}
