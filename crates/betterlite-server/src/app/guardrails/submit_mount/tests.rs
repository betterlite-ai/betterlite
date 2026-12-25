#![cfg(test)]

use std::collections::BTreeMap;
use std::str::from_utf8;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use axum::{Extension, Router};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::content_filter_catalog::roots::data_roots;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_config::types::Config;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_guardrails::guardrails::custom_code_test::run::EXECUTION_TIMEOUT;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use tokio::fs::read_to_string;
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::category::{Download, Format};
use super::{mount, states};
use crate::app::guardrails::routes::GuardrailRouteState;
use crate::auth::route_match::admit;
use crate::auth_context::testing::master_caller;
use crate::routes::tests::router;
use crate::routes::tests::state_for;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const MASTER: &str = "general_settings: {master_key: oracle-master}";
const FILTER: &str = "
guardrails:
  - guardrail_name: word-filter
    guardrail_id: filter-1
    litellm_params:
      guardrail: litellm_content_filter
      mode: pre_call
      blocked_words:
        - {keyword: forbidden, action: MASK}
";
const REGISTER: &str = r#"{"guardrail_name":"team-scan","team_id":"team-one","litellm_params":{"guardrail":"generic_guardrail_api","api_base":"https://scanner.example","mode":"pre_call","api_key":"private-key"}}"#;
const NAMELESS: &str = r#"{"team_id":"team-one","litellm_params":{"guardrail":"generic_guardrail_api","api_key":"private-key"}}"#;
const APPLY: &str = r#"{"guardrail_name":"word-filter","text":"say forbidden now"}"#;
const CODE: &str = r#"{"custom_code":"def apply_guardrail(inputs, request_data, input_type):\n    return allow()","test_input":{"texts":["hello"]}}"#;

fn config(entries: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("{MASTER}{entries}"))
    .unwrap()
}

async fn send(app: &Router, method: Method, path: &str, body: &'static str) -> Response {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer oracle-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    app.clone().oneshot(request).await.unwrap()
}

async fn text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    from_utf8(&bytes).unwrap().to_owned()
}

fn mounted(state: &Arc<ServerState>) -> Router {
    let routes = GuardrailRouteState::new(state);
    mount(Router::new(), state, &routes).layer(Extension(master_caller()))
}

async fn register_configured(state: &ServerState) {
    let entry = state
        .config
        .sections
        .guardrail_params
        .guardrails
        .first()
        .unwrap()
        .clone();
    initialize_guardrail(
        state.shared.guardrails.runtime.handler(),
        entry,
        GuardrailDefinitionLocation::Config,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn mount_states_reuse_the_shared_route_state() {
    let state = state_for(&config(""));
    let routes = GuardrailRouteState::new(&state);
    let before = Arc::strong_count(&routes.read_through);
    let built = states(&state, &routes);
    assert!(built.submissions.database.is_none());
    assert!(Arc::ptr_eq(&built.submissions.users, &routes.teams));
    let catalog = &built.catalog;
    assert!(Arc::ptr_eq(&catalog.read_through, &routes.read_through));
    assert_eq!(
        Arc::strong_count(&routes.read_through),
        before.checked_add(1).unwrap()
    );
    assert!(Arc::ptr_eq(&catalog.lookup.runtime, &routes.runtime));
    assert!(TaskTracker::ptr_eq(
        &catalog.tasks,
        &state.auth_key_lookup.tasks
    ));
    assert_eq!(catalog.roots.len(), 2);
    let hosts = state.shared.guardrails.classes.custom_code();
    assert!(Arc::ptr_eq(&built.sandbox.host, &hosts.sandbox));
    assert_eq!(built.sandbox.timeout, EXECUTION_TIMEOUT);
}

#[rstest]
#[case::register(Method::POST, "/guardrails/register")]
#[case::list(Method::GET, "/guardrails/submissions")]
#[case::submission(Method::GET, "/guardrails/submissions/team-scan")]
#[case::apply(Method::POST, "/guardrails/apply_guardrail")]
#[case::apply_alias(Method::POST, "/apply_guardrail")]
#[case::airlines(Method::GET, "/guardrails/ui/major_airlines")]
#[case::category(Method::GET, "/guardrails/ui/category_yaml/bias_gender")]
#[case::blocked_words(Method::POST, "/guardrails/validate_blocked_words_file")]
#[case::custom_code(Method::POST, "/guardrails/test_custom_code")]
#[tokio::test]
async fn mount_requires_key(#[case] method: Method, #[case] path: &str) {
    let app = router(state_for(&config("")), Router::new(), Router::new());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[test]
fn mount_admits_only_its_catalog_paths() {
    admit("/guardrails/ui/category_yaml/bias_gender", "GET").unwrap();
    admit("/guardrails/ui/major_airlines", "GET").unwrap();
    admit("/apply_guardrail", "POST").unwrap();
    admit("/guardrails/ui/category_yaml/bias_gender/extra", "GET").unwrap_err();
    admit("/apply_guardrail/extra", "POST").unwrap_err();
}

#[derive(Deserialize)]
struct Applied {
    response_text: String,
}

#[rstest]
#[case::long("/guardrails/apply_guardrail")]
#[case::alias("/apply_guardrail")]
#[tokio::test]
async fn mount_apply_runs_the_held_class(#[case] path: &str) {
    let state = state_for(&config(FILTER));
    register_configured(&state).await;
    let response = send(&mounted(&state), Method::POST, path, APPLY).await;
    assert_eq!(response.status(), StatusCode::OK);
    let applied: Applied = serde_json::from_str(&text(response).await).unwrap();
    assert!(applied.response_text.contains("[KEYWORD_REDACTED]"));
    assert!(!applied.response_text.contains("forbidden"));
}

#[tokio::test]
async fn mount_apply_unknown_guardrail() {
    let state = state_for(&config(""));
    let response = send(&mounted(&state), Method::POST, "/apply_guardrail", APPLY).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[rstest]
#[case::airlines("/guardrails/ui/major_airlines", "\"airlines\"")]
#[case::category("/guardrails/ui/category_yaml/bias_gender", "\"file_type\":\"yaml\"")]
#[tokio::test]
async fn mount_serves_the_catalog(#[case] path: &str, #[case] expected: &str) {
    let state = state_for(&config(""));
    let response = send(&mounted(&state), Method::GET, path, "").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text(response).await.contains(expected));
}

#[rstest]
#[case::base("harm_toxic_abuse")]
#[case::australian("harm_toxic_abuse_au")]
#[case::german("harm_toxic_abuse_de")]
#[case::spanish("harm_toxic_abuse_es")]
#[case::french("harm_toxic_abuse_fr")]
#[tokio::test]
async fn mount_preserves_json_source_text(#[case] name: &str) {
    let state = state_for(&config(""));
    let path = format!("/guardrails/ui/category_yaml/{name}");
    let response = send(&mounted(&state), Method::GET, &path, "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let download: Download = serde_json::from_str(&text(response).await).unwrap();
    let [bundled, _legacy] = data_roots().unwrap();
    let file = bundled.join("categories").join(format!("{name}.json"));
    let installed = read_to_string(file).await.unwrap();
    assert_eq!(download.category_name, name);
    assert_eq!(download.file_type, Format::Json);
    assert_eq!(
        download.yaml_content,
        installed.strip_suffix('\n').unwrap_or(&installed)
    );
    assert!(download.yaml_content.ends_with(']'));
}

#[tokio::test]
async fn mount_preserves_category_errors() {
    let state = state_for(&config(""));
    let path = "/guardrails/ui/category_yaml/absent";
    let response = send(&mounted(&state), Method::GET, path, "").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(text(response).await.contains("Category file not found"));
}

const AUSTRALIAN: &str = include_str!(
    "../../../../../betterlite-config/assets/content_filter/categories/harm_toxic_abuse_au.json"
);

#[rstest]
#[case::custom_json("harm_toxic_abuse_au", Format::Json, "[]\n")]
#[case::other_name("custom", Format::Json, AUSTRALIAN)]
#[case::yaml("harm_toxic_abuse_au", Format::Yaml, AUSTRALIAN)]
fn mount_preserves_custom_category_text(
    #[case] name: &str,
    #[case] format: Format,
    #[case] content: &str,
) {
    let mut download = Download {
        category_name: name.to_owned(),
        file_type: format,
        yaml_content: content.to_owned(),
    };
    download.restore_source();
    assert_eq!(download.yaml_content, content);
}

#[tokio::test]
async fn mount_runs_custom_code_on_the_held_host() {
    let state = state_for(&config(""));
    let path = "/guardrails/test_custom_code";
    let response = send(&mounted(&state), Method::POST, path, CODE).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(text(response).await.contains("\"success\""));
}

#[tokio::test]
async fn mount_validation_drops_input() {
    let state = state_for(&config(""));
    let path = "/guardrails/register";
    let response = send(&mounted(&state), Method::POST, path, NAMELESS).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = text(response).await;
    assert_eq!(
        body,
        r#"{"detail":[{"type":"missing","loc":["body","guardrail_name"],"msg":"Field required"}]}"#
    );
}

#[tokio::test]
async fn mount_register_name_type_matches_pydantic() {
    let state = state_for(&config(""));
    let path = "/guardrails/register";
    let body = r#"{"guardrail_name":42,"litellm_params":{}}"#;
    let response = send(&mounted(&state), Method::POST, path, body).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        text(response).await,
        r#"{"detail":[{"type":"string_type","loc":["body","guardrail_name"],"msg":"Input should be a valid string"}]}"#
    );
}

#[tokio::test]
async fn mount_register_keeps_array_index_in_validation_error() {
    let state = state_for(&config(""));
    let body = r#"{"litellm_params":{"items":[null,?]}}"#;
    let response = send(&mounted(&state), Method::POST, "/guardrails/register", body).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        text(response).await,
        r#"{"detail":[{"type":"json_invalid","loc":["body","litellm_params","items",1],"msg":"JSON decode error"}]}"#
    );
}

#[tokio::test]
async fn mount_submissions_without_database() {
    let state = state_for(&config(""));
    let path = "/guardrails/register";
    let response = send(&mounted(&state), Method::POST, path, REGISTER).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text(response).await,
        r#"{"detail":"Prisma client not initialized"}"#
    );
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Arc<ServerState>) {
    let url = Environment::parse_from(["guardrail-submissions"])
        .url
        .map(SecretString::from);
    let schema = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), schema)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.config.clone(), NoTls);
    let pool = Pool::builder(manager).max_size(2).build().unwrap();
    let loaded = config("");
    let executor = chat_executor(&loaded, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut memory = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    memory.db = Some(Arc::new(PostgresStore { pool: Some(pool) }));
    let state = ServerState::new(&loaded, Arc::new(executor), Arc::new(memory));
    (fixture, Arc::new(state))
}

#[derive(Deserialize)]
struct Registered {
    guardrail_id: String,
    status: String,
}

#[tokio::test]
async fn mount_submissions_share_the_database_handle() {
    let (fixture, state) = database().await;
    let routes = GuardrailRouteState::new(&state);
    let built = states(&state, &routes);
    let mutation = routes.mutation.database.as_ref().unwrap();
    let rows = built.submissions.database.as_ref().unwrap();
    assert!(Arc::ptr_eq(rows, &mutation.review_rows));
    let app = mounted(&state);
    let first = send(&app, Method::POST, "/guardrails/register", REGISTER).await;
    assert_eq!(first.status(), StatusCode::OK);
    let created: Registered = serde_json::from_str(&text(first).await).unwrap();
    assert_eq!(created.status, "pending_review");
    let again = send(&app, Method::POST, "/guardrails/register", REGISTER).await;
    assert_eq!(again.status(), StatusCode::BAD_REQUEST);
    let path = format!("/guardrails/submissions/{}", created.guardrail_id);
    let single = send(&app, Method::GET, &path, "").await;
    assert_eq!(single.status(), StatusCode::OK);
    assert!(
        text(single)
            .await
            .contains("\"guardrail_name\":\"team-scan\"")
    );
    let listed = send(&app, Method::GET, "/guardrails/submissions", "").await;
    assert_eq!(listed.status(), StatusCode::OK);
    assert!(text(listed).await.contains(&created.guardrail_id));
    let store = state.shared.db.as_ref().unwrap();
    store.pool.as_ref().unwrap().close();
    fixture.close_async().await.unwrap();
}
