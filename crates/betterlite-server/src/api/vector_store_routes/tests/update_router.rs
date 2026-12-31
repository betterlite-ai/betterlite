use std::collections::BTreeMap;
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
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;

use super::{PATH, STORE, assert_error, finish, request, send};
use crate::api::vector_file_routes::processing::ProcessorSettings;
use crate::api::vector_search_routes::routes;
use crate::routes::tests::state_for;

const USER_CONFIG: &str = r#"{"model_list":[{"model_name":"vs-group","litellm_params":{"model":"openai/text-embedding-3-small","api_key":"sk-user"}}]}"#;
const RENAME: &str = r#"{"name":"renamed","model":"vs-group"}"#;

fn upstream() -> Serving {
    serve(
        reply("200 OK", &[("content-type", "application/json")], STORE),
        Duration::ZERO,
    )
    .unwrap()
}

fn installed(source: &str, environment: &Serving) -> Router {
    let lookup = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "sk-direct".to_owned()),
        (
            "OPENAI_API_BASE".to_owned(),
            format!("http://{}/v1///", environment.address),
        ),
    ]);
    let config = ConfigLoader { lookup }.load(source).unwrap();
    let state = state_for(&config);
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    routes(&state, ProcessorSettings::default()).layer(Extension(master_caller()))
}

fn proxy(deployed: &Serving, direct: &Serving, user: &Serving) -> Router {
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
    installed(&source, user)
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
    let app = proxy(&deployed, &direct, &direct);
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
    let app = proxy(&deployed, &direct, &user);
    renamed(app, body, direct, "sk-direct").await;
    untouched(deployed).await;
    untouched(user).await;
}

#[tokio::test]
async fn user_row_overrides_proxy() {
    let deployed = upstream();
    let direct = upstream();
    let user = upstream();
    let app = proxy(&deployed, &direct, &user);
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
    let app = installed("model_list: []", &user);
    let body = format!(
        r#"{{"name":"renamed","model":"vs-group","user_config":{USER_CONFIG},"router_settings_override":{{"timeout":"invalid"}}}}"#
    );
    renamed(app, &body, user, "sk-user").await;
}

#[tokio::test]
async fn caller_key_precedes_config() {
    let deployed = upstream();
    let direct = upstream();
    let app = proxy(&deployed, &direct, &direct);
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
    let app = installed(&source, &direct);
    let body = r#"{"name":"renamed","vector_store_id":"another","user_config":[]}"#;
    renamed(app, body, direct, "sk-direct").await;
}

#[rstest]
#[case::environment(
    r#"{"model_list":[{"model_name":"vs-group","litellm_params":{"model":"openai/text-embedding-3-small","api_key":"os.environ/OPENAI_API_KEY"}}]}"#,
    "Environment variable references are not permitted in request parameters."
)]
#[case::destination(
    r#"{"default_litellm_params":{"api_base":"http://127.0.0.1:9"}}"#,
    "user_config cannot set a destination through api_base"
)]
#[tokio::test]
async fn invalid_config_stops_update(#[case] config: &str, #[case] detail: &str) {
    let deployed = upstream();
    let direct = upstream();
    let app = proxy(&deployed, &direct, &direct);
    let body = format!(r#"{{"model":"vs-group","user_config":{config}}}"#);
    let call = request(Method::POST, PATH, &body);
    let (_, answer) = send(app, call, StatusCode::BAD_REQUEST).await;
    assert_eq!(answer.get("detail"), Some(&JsonValue::from(detail)));
    untouched(deployed).await;
    untouched(direct).await;
}

#[rstest]
#[case::mock(
    r#"{"model":"vs-group","mock_testing_fallbacks":true}"#,
    "mock_testing_fallbacks"
)]
#[case::timeout(r#"{"router_settings_override":{"timeout":"invalid"}}"#, "timeout")]
#[case::invalid_id(r#"{"vector_store_id":null}"#, "vector_store_id")]
#[case::credential(r#"{"litellm_credential_name":false}"#, "litellm_credential_name")]
#[tokio::test]
async fn invalid_field_stops_update(#[case] body: &str, #[case] field: &str) {
    let deployed = upstream();
    let direct = upstream();
    let app = proxy(&deployed, &direct, &direct);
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
    let app = proxy(&deployed, &direct, &direct);
    let call = request(Method::POST, PATH, "{}");
    let (headers, answer) = send(app, call, StatusCode::TOO_MANY_REQUESTS).await;
    assert_error(&answer, "throttling_error", "429", &JsonValue::Null);
    assert_eq!(headers.get("retry-after").unwrap(), "17");
    assert_eq!(headers.get("llm_provider-retry-after").unwrap(), "17");
    assert!(finish(direct).await.unwrap().line.contains("vs_path"));
    untouched(deployed).await;
}
