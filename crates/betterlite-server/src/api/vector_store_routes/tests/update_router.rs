use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Extension;
use axum::http::{Method, StatusCode};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_server_base::auth_context::testing::{caller_through_key_stage, master_caller};
use rstest::rstest;
use tower::ServiceExt as _;

use super::{PATH, STORE, assert_error, finish, loaded, request, send};
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_search_routes::router_port::dispatch::take_user_config;
use crate::api::vector_search_routes::routes;
use crate::auth::auth_identity::AuthContext;
use crate::routes::tests::state_for;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const USER_CONFIG: &str = r#"{"model_list":[{"model_name":"vs-group","litellm_params":{"model":"openai/text-embedding-3-small","api_key":"sk-user"}}]}"#;
const RENAME: &str = r#"{"name":"renamed","model":"vs-group"}"#;

fn upstream() -> Serving {
    serve(
        reply("200 OK", &[("content-type", "application/json")], STORE),
        Duration::ZERO,
    )
    .unwrap()
}

async fn installed(source: &str, environment: &Serving, caller: AuthContext) -> Router {
    let lookup = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "sk-direct".to_owned()),
        (
            "OPENAI_API_BASE".to_owned(),
            format!("http://{}/v1///", environment.address),
        ),
    ]);
    let config = loaded(source.to_owned(), lookup).await;
    let state = state_for(&config);
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    routes(&state, ProcessorSettings::default()).layer(Extension(caller))
}

async fn proxy(deployed: &Serving, direct: &Serving, user: &Serving) -> Router {
    let source = format!(
        "model_list:
  - model_name: vs-group
    litellm_params: {{model: openai/text-embedding-3-small, api_base: 'http://{}/v1', api_key: sk-deployment}}
router_settings: {{num_retries: 0}}
litellm_settings: {{api_base: 'http://{}/v1'}}
credential_list:
  - credential_name: user-base
    credential_info: {{}}
    credential_values: {{api_base: 'http://{}/v1'}}",
        deployed.address, direct.address, user.address
    );
    installed(&source, user, master_caller()).await
}

async fn renamed(app: Router, body: &str, target: Serving, key: &str) {
    let (headers, answer) = send(app, request(Method::POST, PATH, body), StatusCode::OK).await;
    assert_eq!(answer, serde_json::from_str::<JsonValue>(STORE).unwrap());
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "stores-call");
    let wire = finish(target).await.unwrap();
    assert_eq!(wire.line, "POST /v1/vector_stores/vs_path HTTP/1.1");
    assert!(
        wire.head
            .to_ascii_lowercase()
            .lines()
            .any(|line| line == format!("authorization: bearer {key}"))
    );
    let sent: JsonValue = serde_json::from_str(&wire.body).unwrap();
    assert_eq!(sent.get("name"), Some(&JsonValue::from("renamed")));
    assert!(!wire.body.contains("user_config"));
    assert!(!wire.body.contains(key));
}

async fn untouched(mock: Serving) {
    let result = finish(mock).await;
    assert!(matches!(result, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn model_picks_deployment() {
    let deployed = upstream();
    let direct = upstream();
    let app = proxy(&deployed, &direct, &direct).await;
    renamed(app, RENAME, deployed, "sk-deployment").await;
    untouched(direct).await;
}

#[rstest]
#[case::absent(r#"{"name":"renamed"}"#)]
#[case::null(r#"{"name":"renamed","model":null}"#)]
#[tokio::test]
async fn no_model_uses_sdk(#[case] body: &str) {
    let deployed = upstream();
    let direct = upstream();
    let user = upstream();
    let app = proxy(&deployed, &direct, &user).await;
    renamed(app, body, direct, "sk-direct").await;
    untouched(deployed).await;
    untouched(user).await;
}

#[tokio::test]
async fn user_row_overrides_proxy() {
    let deployed = upstream();
    let direct = upstream();
    let user = upstream();
    let app = proxy(&deployed, &direct, &user).await;
    // The checked user router refuses a client URL, so the proxy's named credential supplies only the base.
    let body = format!(
        r#"{{"name":"renamed","model":"vs-group","litellm_credential_name":"user-base","user_config":{USER_CONFIG}}}"#
    );
    renamed(app, &body, user, "sk-user").await;
    untouched(deployed).await;
    untouched(direct).await;
}

#[tokio::test]
async fn user_row_without_startup_rows() {
    let user = upstream();
    let app = installed("model_list: []", &user, master_caller()).await;
    let body = format!(
        r#"{{"name":"renamed","model":"vs-group","user_config":{USER_CONFIG},"router_settings_override":{{"timeout":"invalid"}}}}"#
    );
    renamed(app, &body, user, "sk-user").await;
}

#[tokio::test]
async fn caller_key_precedes_config() {
    let deployed = upstream();
    let direct = upstream();
    let app = proxy(&deployed, &direct, &direct).await;
    let body = r#"{"name":"renamed","api_key":"sk-caller","user_config":[]}"#;
    renamed(app, body, direct, "sk-caller").await;
    untouched(deployed).await;
}

#[tokio::test]
async fn managed_base_precedes_config() {
    let direct = upstream();
    let source = format!(
        "model_list: []
vector_store_registry:
  - vector_store_name: managed
    litellm_params: {{vector_store_id: vs_path, custom_llm_provider: openai, api_base: 'http://{}/v1'}}",
        direct.address
    );
    let app = installed(&source, &direct, master_caller()).await;
    let body = r#"{"name":"renamed","vector_store_id":"another","user_config":[]}"#;
    renamed(app, body, direct, "sk-direct").await;
}

#[rstest]
#[case::environment(
    r#"{"model_list":[{"model_name":"vs-group","litellm_params":{"model":"openai/text-embedding-3-small","api_key":"os.environ/OPENAI_API_KEY"}}]}"#,
    "Environment variable references are not permitted in request parameters."
)]
#[case::vertex(
    r#"{"default_litellm_params":{"vertex_credentials":"key.json"}}"#,
    "user_config cannot set vertex_credentials to this value"
)]
#[case::auth_url(
    r#"{"default_fallbacks":[{"model":"backup","gigachat_auth_url":"https://example.invalid"}]}"#,
    "user_config cannot set gigachat_auth_url to this value"
)]
#[case::destination(
    r#"{"default_litellm_params":{"api_base":"http://127.0.0.1:9"}}"#,
    "user_config cannot set a destination through api_base"
)]
#[tokio::test]
async fn invalid_config_stops_update(#[case] config: &str, #[case] detail: &str) {
    let deployed = upstream();
    let direct = upstream();
    let app = proxy(&deployed, &direct, &direct).await;
    let body = format!(r#"{{"model":"vs-group","user_config":{config}}}"#);
    let call = request(Method::POST, PATH, &body);
    let (_, answer) = send(app, call, StatusCode::BAD_REQUEST).await;
    assert_eq!(answer.get("detail"), Some(&JsonValue::from(detail)));
    untouched(deployed).await;
    untouched(direct).await;
}

#[tokio::test]
async fn mock_controls_are_rejected() {
    let deployed = upstream();
    let direct = upstream();
    let app = proxy(&deployed, &direct, &direct).await;
    let body = r#"{"model":"vs-group","mock_testing_fallbacks":true,"user_config":[]}"#;
    let call = request(Method::POST, PATH, body);
    let (_, answer) = send(app, call, StatusCode::BAD_REQUEST).await;
    assert_error(&answer, "invalid_request_error", "400", &JsonValue::Null);
    let message = answer.pointer("/error/message").unwrap();
    assert!(message.as_str().unwrap().contains("mock_testing_fallbacks"));
    assert_eq!(
        answer.pointer("/error/provider_specific_fields/error"),
        Some(message)
    );
    untouched(deployed).await;
    untouched(direct).await;
}

#[tokio::test]
async fn mock_controls_allow_opt_in() {
    let direct = upstream();
    let source =
        "model_list: []\ngeneral_settings: {dangerously_allow_mock_testing_request_params: true}";
    let app = installed(source, &direct, master_caller()).await;
    let body = r#"{"name":"renamed","mock_testing_fallbacks":false}"#;
    renamed(app, body, direct, "sk-direct").await;
}

#[rstest]
#[case::ordinary(r#"{"enable_tag_filtering":true}"#, None)]
#[case::key_policy(
    r#"{"enable_tag_filtering":false,"router_settings_override":{"enable_tag_filtering":true}}"#,
    Some(true)
)]
#[case::api_key(r#"{"enable_tag_filtering":true,"api_key":"sk-caller"}"#, None)]
#[case::user(
    r#"{"enable_tag_filtering":true,"user_config":{"model_list":[]}}"#,
    None
)]
fn tag_policy_precedes_caller(#[case] body: &str, #[case] expected: Option<bool>) {
    let mut fields = serde_json::from_str(body).unwrap();
    let _config = take_user_config(&mut fields);
    assert_eq!(
        fields.get("enable_tag_filtering"),
        expected.map(JsonValue::Bool).as_ref()
    );
}

#[tokio::test]
async fn caller_cannot_force_tag_filter() {
    let deployed = upstream();
    let direct = upstream();
    let source = format!(
        "router_settings: {{enable_tag_filtering: false, num_retries: 0}}
model_list:
  - model_name: vs-group
    litellm_params:
      model: openai/text-embedding-3-small
      api_base: 'http://{}/v1'
      api_key: sk-deployment
      tags: [blue]",
        deployed.address
    );
    let app = installed(&source, &direct, master_caller()).await;
    let body = r#"{"name":"renamed","model":"vs-group","enable_tag_filtering":true,"metadata":{"tags":["red"]}}"#;
    renamed(app, body, deployed, "sk-deployment").await;
    untouched(direct).await;
}

#[rstest]
#[case::timeout(r#"{"router_settings_override":{"timeout":"invalid"}}"#, "timeout")]
#[case::invalid_id(r#"{"vector_store_id":null}"#, "vector_store_id")]
#[case::credential(r#"{"litellm_credential_name":false}"#, "litellm_credential_name")]
#[tokio::test]
async fn invalid_field_stops_update(#[case] body: &str, #[case] field: &str) {
    let deployed = upstream();
    let direct = upstream();
    let app = proxy(&deployed, &direct, &direct).await;
    let call = request(Method::POST, PATH, body);
    let (_, answer) = send(app, call, StatusCode::BAD_REQUEST).await;
    assert!(answer.to_string().contains(field), "{answer}");
    untouched(deployed).await;
    untouched(direct).await;
}

#[tokio::test]
async fn routed_failure_keeps_headers() {
    let limited = reply(
        "429 Too Many Requests",
        &[("content-type", "application/json"), ("retry-after", "17")],
        r#"{"error":{"message":"slow down"}}"#,
    );
    let direct = serve(limited, Duration::ZERO).unwrap();
    let deployed = upstream();
    let app = proxy(&deployed, &direct, &direct).await;
    let call = request(Method::POST, PATH, "{}");
    let (headers, answer) = send(app, call, StatusCode::TOO_MANY_REQUESTS).await;
    assert_error(&answer, "throttling_error", "429", &JsonValue::Null);
    assert_eq!(headers.get("retry-after").unwrap(), "17");
    assert_eq!(headers.get("llm_provider-retry-after").unwrap(), "17");
    assert!(finish(direct).await.unwrap().line.contains("vs_path"));
    untouched(deployed).await;
}

#[tokio::test]
async fn caller_key_keeps_proxy_model() {
    let deployed = upstream();
    let direct = upstream();
    let app = proxy(&deployed, &direct, &direct).await;
    let body = r#"{"name":"renamed","model":"vs-group","api_key":"sk-caller","user_config":[]}"#;
    renamed(app, body, deployed, "sk-caller").await;
    untouched(direct).await;
}

#[tokio::test]
async fn attempt_stamps_hidden_timing() {
    let record = r#"{"id":"vs_a","object":"vector_store","_hidden_params":{}}"#;
    let direct = serve(
        reply("200 OK", &[("content-type", "application/json")], record),
        Duration::ZERO,
    )
    .unwrap();
    let app = installed("model_list: []", &direct, master_caller()).await;
    let call = request(Method::POST, PATH, "{}");
    let (headers, answer) = send(app, call, StatusCode::OK).await;
    assert!(headers.contains_key("x-litellm-response-duration-ms"));
    assert_eq!(answer, serde_json::from_str::<JsonValue>(STORE).unwrap());
    assert!(finish(direct).await.unwrap().line.contains("vs_path"));
}

#[tokio::test]
async fn custom_provider_is_preserved() {
    let direct = upstream();
    let app = installed("model_list: []", &direct, master_caller()).await;
    let call = request(Method::POST, PATH, r#"{"custom_llm_provider":"azure"}"#);
    let (_, answer) = send(app, call, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert_error(&answer, "internal_server_error", "500", &JsonValue::Null);
    untouched(direct).await;
}

#[tokio::test]
async fn user_router_is_request_local() {
    let deployed = upstream();
    let user = upstream();
    let app = proxy(&deployed, &user, &user).await;
    let first = format!(r#"{{"name":"renamed","model":"vs-group","user_config":{USER_CONFIG}}}"#);
    renamed(app.clone(), &first, user, "sk-user").await;
    renamed(app, RENAME, deployed, "sk-deployment").await;
}

async fn fallback_proxy(
    primary: &Serving,
    backup: &Serving,
    direct: &Serving,
    identity: &str,
) -> Router {
    let source = format!(
        "general_settings: {{enforce_fallback_model_access: true, enforce_fallback_budget: true}}
model_list:
  - model_name: vs-group
    litellm_params: {{model: openai/text-embedding-3-small, api_base: 'http://{}/v1', api_key: sk-primary}}
  - model_name: backup
    litellm_params: {{model: openai/text-embedding-3-large, api_base: 'http://{}/v1', api_key: sk-backup}}
router_settings:
  num_retries: 0
  fallbacks: [{{vs-group: [backup]}}]",
        primary.address, backup.address
    );
    installed(&source, direct, caller_through_key_stage(identity)).await
}

#[rstest]
#[case::restricted(r#"{"api_key":"fixture","models":["vs-group"]}"#, false)]
#[case::spent(
    r#"{"api_key":"fixture","models":["vs-group","backup"],"max_budget":1,"spend":2}"#,
    false
)]
#[case::permitted(r#"{"api_key":"fixture","models":["vs-group","backup"]}"#, true)]
#[tokio::test]
async fn failed_group_uses_fallback(#[case] identity: &str, #[case] allowed: bool) {
    let primary = serve(
        reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            r#"{"error":{"message":"unavailable"}}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let backup = upstream();
    let direct = upstream();
    let app = fallback_proxy(&primary, &backup, &direct, identity).await;
    if allowed {
        renamed(app, RENAME, backup, "sk-backup").await;
    } else {
        let response = app
            .oneshot(request(Method::POST, PATH, RENAME))
            .await
            .unwrap();
        assert!(response.status().is_server_error());
        untouched(backup).await;
    }
    let failed = finish(primary).await.unwrap();
    assert_eq!(failed.line, "POST /v1/vector_stores/vs_path HTTP/1.1");
    assert!(
        failed
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-primary")
    );
    untouched(direct).await;
}

#[tokio::test]
async fn build_failure_keeps_detail() {
    let config = loaded(String::new(), BTreeMap::new()).await;
    let state = state_for(&config);
    // Only the fresh user router builds its outbound client with this environment.
    let environment = BTreeMap::from([(
        "SSL_CERT_FILE".to_owned(),
        "/nonexistent/user-vector-store-ca".to_owned(),
    )]);
    let injected = shared(
        Arc::clone(&state.executor.model_cost),
        state.shared.client.clone(),
        environment,
    )
    .unwrap();
    let configured = Arc::new(ServerState::new(
        &config,
        Arc::clone(&state.executor),
        Arc::new(injected),
    ));
    let app = routes(&configured, ProcessorSettings::default()).layer(Extension(master_caller()));
    let body = format!(r#"{{"model":"vs-group","user_config":{USER_CONFIG}}}"#);
    let call = request(Method::POST, PATH, &body);
    let (_, answer) = send(app, call, StatusCode::INTERNAL_SERVER_ERROR).await;
    let message = answer.get("detail").and_then(JsonValue::as_str).unwrap();
    assert!(
        message.starts_with("the user router's deployments do not build"),
        "{message}"
    );
    assert!(!message.contains("sk-user"));
}

#[rstest]
#[case::restricted(r#"{"api_key":"fixture","models":["primary"]}"#, false)]
#[case::spent(
    r#"{"api_key":"fixture","models":["primary","backup"],"max_budget":1,"spend":2}"#,
    false
)]
#[case::permitted(r#"{"api_key":"fixture","models":["primary","backup"]}"#, true)]
#[tokio::test]
async fn user_fallback_checks_caller(#[case] identity: &str, #[case] allowed: bool) {
    let backup = upstream();
    let base = format!("http://{}/v1", backup.address);
    let lookup = BTreeMap::from([("OPENAI_API_BASE".to_owned(), base)]);
    let source = "model_list: []\ngeneral_settings: {enforce_fallback_model_access: true, enforce_fallback_budget: true}";
    let config = loaded(source.to_owned(), lookup).await;
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut call = request(
        Method::POST,
        PATH,
        r#"{
        "name":"renamed","model":"primary","user_config":{
            "model_list":[
                {"model_name":"primary","litellm_params":{"model":"hosted_vllm/first"}},
                {"model_name":"backup","litellm_params":{"model":"openai/text-embedding-3-small","api_key":"sk-user"}}
            ],
            "num_retries":0,"fallbacks":[{"primary":["backup"]}]
        }
    }"#,
    );
    call.extensions_mut()
        .insert(caller_through_key_stage(identity));
    let response = app.oneshot(call).await.unwrap();
    if allowed {
        assert_eq!(response.status(), StatusCode::OK);
        let sent = finish(backup).await.unwrap();
        assert_eq!(sent.line, "POST /v1/vector_stores/vs_path HTTP/1.1");
        assert!(!sent.body.contains("user_config"));
    } else {
        assert_ne!(response.status(), StatusCode::OK);
        untouched(backup).await;
    }
}

#[tokio::test]
async fn direct_credential_refusal() {
    let direct = upstream();
    let source = format!(
        "litellm_settings: {{api_base: 'http://{}/v1'}}",
        direct.address
    );
    let lookup = BTreeMap::<String, String>::new();
    let config = loaded(source, lookup).await;
    // No router is installed, so the update takes the SDK branch.
    let app =
        routes(&state_for(&config), ProcessorSettings::default()).layer(Extension(master_caller()));
    let body = r#"{"name":"renamed","litellm_credential_name":false}"#;
    let call = request(Method::POST, PATH, body);
    let (_, answer) = send(app, call, StatusCode::BAD_REQUEST).await;
    let detail = "the litellm_credential_name value must be a string";
    assert_eq!(answer.get("detail"), Some(&JsonValue::from(detail)));
    untouched(direct).await;
}
