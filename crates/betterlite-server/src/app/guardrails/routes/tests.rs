#![cfg(test)]

use std::collections::BTreeMap;
use std::str::from_utf8;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use axum::{Extension, Router};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_config::sections::guardrail_params::records::GuardrailDefinitionLocation;
use betterlite_config::sections::guardrail_params::routes::GuardrailInfoResponse;
use betterlite_config::types::{Config, LoadedDocument};
use betterlite_db::policy_persistence::attachment_list::get_all_attachments_from_db;
use betterlite_db::policy_persistence::policy_list::get_all_policies_from_db;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_guardrails::guardrail_registry::handler::locked::initialize_guardrail;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_guardrails::guardrails::admin_mutations::review_rows::ReviewRows as _;
use betterlite_server_guardrails::guardrails::admin_reads::state::{
    ConfigGuardrail, ConfigGuardrails as _,
};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use super::GuardrailRouteState;
use super::config::FileGuardrails;
use super::live::{apply_defaults, provider_defaults};
use super::validation::public_errors;
use crate::app::guardrails;
use crate::auth::route_match::admit;
use crate::auth_context::testing::master_caller;
use crate::routes::tests::router;
use crate::routes::tests::state_for;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const MASTER: &str = "general_settings: {master_key: oracle-master}";
const ENTRY: &str = "
guardrails:
  - guardrail_name: tools
    guardrail_id: fixed
    guardrail_info: {labels: [false, 17, -9, 0.25, null]}
    litellm_params: {guardrail: tool_policy, mode: pre_call, api_key: abcdefgh}
";
const CREATE: &str = r#"{"guardrail":{"guardrail_name":"tools","litellm_params":{"guardrail":"tool_policy","mode":"pre_call"}}}"#;
const APPROVE: &str = "/guardrails/submissions/fixed/approve";
const REJECT: &str = "/guardrails/submissions/fixed/reject";
const PARAMS: &str = "/guardrails/ui/provider_specific_params";

fn config(entries: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("{MASTER}{entries}"))
    .unwrap()
}

async fn authorized(app: &Router, method: Method, path: &str, body: &'static str) -> Response {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer oracle-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    app.clone().oneshot(request).await.unwrap()
}

#[rstest]
#[case::list(Method::GET, "/guardrails/list")]
#[case::live(Method::GET, "/v2/guardrails/list")]
#[case::info(Method::GET, "/guardrails/fixed")]
#[case::alias(Method::GET, "/guardrails/fixed/info")]
#[case::settings(Method::GET, "/guardrails/ui/add_guardrail_settings")]
#[case::forms(Method::GET, PARAMS)]
#[case::create(Method::POST, "/guardrails")]
#[case::replace(Method::PUT, "/guardrails/fixed")]
#[case::patch(Method::PATCH, "/guardrails/fixed")]
#[case::delete(Method::DELETE, "/guardrails/fixed")]
#[case::approve(Method::POST, APPROVE)]
#[case::reject(Method::POST, REJECT)]
#[tokio::test]
async fn mount_requires_key(#[case] method: Method, #[case] path: &str) {
    let state = state_for(&config(""));
    let app = router(state, Router::new(), Router::new());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[derive(Deserialize)]
struct Detail {
    detail: String,
}

#[rstest]
#[case::create(Method::POST, "/guardrails", CREATE)]
#[case::replace(Method::PUT, "/guardrails/fixed", CREATE)]
#[case::patch(Method::PATCH, "/guardrails/fixed", "{}")]
#[case::delete(Method::DELETE, "/guardrails/fixed", "")]
#[case::approve(Method::POST, APPROVE, "")]
#[case::reject(Method::POST, REJECT, "")]
#[tokio::test]
async fn mount_writes_without_database(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &'static str,
) {
    let app = router(state_for(&config("")), Router::new(), Router::new());
    let response = authorized(&app, method, path, body).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let failure: Detail = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(failure.detail, "Prisma client not initialized");
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue {
    r#type: String,
    loc: Vec<String>,
    msg: String,
}

#[derive(Deserialize)]
struct Validation {
    detail: [Issue; 1],
}

#[rstest]
#[case::missing(Method::POST, "/guardrails", r#"{"api_key":"private"}"#,
    ("guardrail", "missing", "Field required"))]
#[case::missing_name(Method::POST, "/guardrails", r#"{"guardrail":{"litellm_params":{"api_key":"private"}}}"#,
    ("guardrail_name", "missing", "Field required"))]
#[case::bad_name(Method::PATCH, "/guardrails/fixed", r#"{"guardrail_name":42}"#,
    ("guardrail_name", "string_type", "Input should be a valid string"))]
#[case::nested_name(Method::PUT, "/guardrails/fixed", r#"{"guardrail":{"guardrail_name":{},"litellm_params":{}}}"#,
    ("guardrail_name", "string_type", "Input should be a valid string"))]
#[case::bad_params(Method::PATCH, "/guardrails/fixed", r#"{"litellm_params":5}"#,
    ("litellm_params", "value_error", "invalid field litellm_params"))]
#[tokio::test]
async fn mount_validation_hides_input(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &'static str,
    #[case] expected: (&str, &str, &str),
) {
    let app = router(state_for(&config("")), Router::new(), Router::new());
    let response = authorized(&app, method, path, body).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let Validation { detail: [issue] } = serde_json::from_slice(&bytes).unwrap();
    let (field, kind, message) = expected;
    assert_eq!(issue.r#type, kind);
    assert_eq!(issue.loc.last().unwrap(), field);
    assert_eq!(issue.msg, message);
}

#[tokio::test]
async fn mount_one_runtime_and_read_through() {
    let state = state_for(&config(ENTRY));
    let runtime = &state.shared.guardrails.runtime;
    let before = Arc::strong_count(runtime);
    let routes = GuardrailRouteState::new(&state);
    assert!(Arc::ptr_eq(&routes.runtime, runtime));
    assert!(routes.policies.is_none());
    assert!(routes.mutation.database.is_none());
    assert_eq!(Arc::strong_count(&routes.read_through), 1);
    assert_eq!(Arc::strong_count(runtime), before.checked_add(2).unwrap());
    assert!(!routes.read_through.attempt("absent").await);
    let app = super::mount_admin(Router::new(), &state, &routes).layer(Extension(master_caller()));
    let mounted = Arc::strong_count(runtime);
    assert_eq!(mounted, before.checked_add(3).unwrap());
    let first = authorized(&app, Method::GET, "/guardrails/fixed", "").await;
    assert_eq!(first.status(), StatusCode::NOT_FOUND);
    let next = authorized(&app, Method::GET, "/v2/guardrails/list", "").await;
    assert_eq!(next.status(), StatusCode::OK);
    assert_eq!(Arc::strong_count(runtime), mounted);
    drop(app);
    drop(routes);
    assert_eq!(Arc::strong_count(runtime), before);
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
async fn mount_reads_live_state_and_raw_config() {
    let state = state_for(&config(ENTRY));
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let raw = authorized(&app, Method::GET, "/guardrails/list", "").await;
    assert_eq!(raw.status(), StatusCode::OK);
    let bytes = to_bytes(raw.into_body(), 0x0001_0000).await.unwrap();
    let text = from_utf8(&bytes).unwrap();
    assert!(text.contains(r#""api_key":"ab****gh""#));
    assert!(text.contains(r#""labels":[false,17,-9,0.25,null]"#));
    assert!(!text.contains(r#""action":"block""#));
    assert!(!text.contains("abcdefgh"));
    let path = "/guardrails/fixed/info";
    let before = authorized(&app, Method::GET, path, "").await;
    assert_eq!(before.status(), StatusCode::NOT_FOUND);
    register_configured(&state).await;
    let after = authorized(&app, Method::GET, path, "").await;
    assert_eq!(after.status(), StatusCode::OK);
    let info = to_bytes(after.into_body(), 0x0001_0000).await.unwrap();
    assert!(
        from_utf8(&info)
            .unwrap()
            .contains(r#""guardrail_id":"fixed""#)
    );
}

#[tokio::test]
async fn mount_keeps_unrelated_paths_out() {
    let state = state_for(&config(""));
    let public = guardrails::mount_public(Router::new(), &state);
    let read = authorized(&public, Method::GET, "/guardrails/list", "").await;
    let write = authorized(&public, Method::POST, "/guardrails", CREATE).await;
    assert_eq!(read.status(), StatusCode::NOT_FOUND);
    assert_eq!(write.status(), StatusCode::NOT_FOUND);
    let app = router(state, Router::new(), Router::new());
    let path = "/guardrails/fixed/extra";
    admit(path, "GET").unwrap_err();
    let unknown = Request::get(path).body(Body::empty()).unwrap();
    assert_eq!(
        app.oneshot(unknown).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Arc<ServerState>) {
    let url = Environment::parse_from(["guardrail-admin"])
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
    memory
        .environment
        .insert("DEFAULT_MAX_RECURSE_DEPTH".to_owned(), "0".to_owned());
    let state = ServerState::new(&loaded, Arc::new(executor), Arc::new(memory));
    (fixture, Arc::new(state))
}

async fn assert_persistence(state: &ServerState, routes: &GuardrailRouteState) {
    let mutation = routes.mutation.database.as_ref().unwrap();
    let persistence = routes.policies.as_ref().unwrap();
    assert!(Arc::ptr_eq(
        &mutation.runtime,
        &state.shared.guardrails.runtime
    ));
    assert!(Arc::ptr_eq(&mutation.review_rows, &persistence.client));
    assert!(Arc::ptr_eq(
        &persistence.client.stores.writer,
        state.shared.db.as_ref().unwrap()
    ));
    assert!(Arc::ptr_eq(
        &persistence.registry,
        &state.shared.policy_registry
    ));
    assert!(Arc::ptr_eq(
        &persistence.attachments,
        &state.shared.attachment_registry
    ));
    let stores = persistence.stores();
    assert!(
        get_all_policies_from_db(&stores.policies, None)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        get_all_attachments_from_db(&stores.attachments)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn mount_database_and_registries() {
    let (fixture, state) = database().await;
    let routes = GuardrailRouteState::new(&state);
    assert_persistence(&state, &routes).await;
    let mutation = routes.mutation.database.as_ref().unwrap();
    let rows = &mutation.review_rows;
    let pool = rows.stores.writer.pool.as_ref().unwrap();
    pool.get()
        .await
        .unwrap()
        .batch_execute(
            r#"
        INSERT INTO "LiteLLM_GuardrailsTable"
        (guardrail_id, guardrail_name, litellm_params, status, updated_at)
        VALUES ('fixed', 'tools', '{}', 'pending_review', now());
        INSERT INTO "LiteLLM_UserTable" (user_id, teams, models, updated_at)
        VALUES ('reader', ARRAY['team-one'], ARRAY[]::text[], now());
    "#,
        )
        .await
        .unwrap();
    assert_eq!(routes.teams.team_ids("reader").await.unwrap(), ["team-one"]);
    let app = guardrails::mount(Router::new(), &state).layer(Extension(master_caller()));
    let response = authorized(&app, Method::POST, REJECT, "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let found = rows.find_unique("fixed").await.unwrap().unwrap();
    assert_eq!(found.status, "rejected");
    let params = authorized(&app, Method::GET, PARAMS, "").await;
    assert_eq!(params.status(), StatusCode::BAD_REQUEST);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn mount_retains_config_rejections() {
    let rejected = r#"{"detail":"Invalid guardrail configuration"}"#;
    let response = Response::builder()
        .status(StatusCode::UNPROCESSABLE_ENTITY)
        .body(Body::from(rejected))
        .unwrap();
    let result = public_errors(response).await;
    assert_eq!(result.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = to_bytes(result.into_body(), 4096).await.unwrap();
    assert_eq!(bytes.as_ref(), rejected.as_bytes());
}

#[tokio::test]
async fn mount_drops_invalid_error_documents() {
    let response = Response::builder()
        .status(StatusCode::UNPROCESSABLE_ENTITY)
        .body(Body::from("invalid private response"))
        .unwrap();
    let result = public_errors(response).await;
    assert_eq!(result.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(to_bytes(result.into_body(), 0).await.unwrap().is_empty());
}

#[tokio::test]
async fn mount_start_without_database() {
    let state = state_for(&config(""));
    guardrails::start(&state).await;
    assert!(state.shared.db.is_none());
    let app = guardrails::mount(Router::new(), &state).layer(Extension(master_caller()));
    let response = authorized(&app, Method::GET, "/guardrails/list", "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(bytes.as_ref(), br#"{"guardrails":[]}"#);
}

#[rstest]
#[case::at_limit(0x0040_0000, StatusCode::UNPROCESSABLE_ENTITY)]
#[case::above_limit(0x0040_0001, StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn mount_bounds_validation_errors(#[case] size: usize, #[case] status: StatusCode) {
    let mut payload = br#"{"detail":"Invalid configuration"}"#.to_vec();
    payload.resize(size, b' ');
    let response = Response::builder()
        .status(StatusCode::UNPROCESSABLE_ENTITY)
        .body(Body::from(payload))
        .unwrap();
    let result = public_errors(response).await;
    assert_eq!(result.status(), status);
}

#[tokio::test]
async fn mount_resolves_guardrails_before_masking() {
    let source = "
guardrails:
  - guardrail_name: os.environ/NAME
    guardrail_id: os.environ/ID
    litellm_params:
      guardrail: tool_policy
      mode: pre_call
      api_key: os.environ/KEY
      only_scan_new_messages: os.environ/ENABLED
      additional_provider_specific_params: {region: os.environ/REGION}
    guardrail_info:
      labels: [os.environ/REGION, {region: os.environ/REGION}]
      absent: os.environ/UNSET
      empty: os.environ/EMPTY
";
    let env = BTreeMap::from([
        ("NAME".to_owned(), "tools".to_owned()),
        ("ID".to_owned(), "fixed".to_owned()),
        ("KEY".to_owned(), "sample-credential".to_owned()),
        ("ENABLED".to_owned(), "true".to_owned()),
        ("REGION".to_owned(), "west".to_owned()),
        ("EMPTY".to_owned(), String::new()),
    ]);
    let app = mounted_with_environment(source, env);
    let response = authorized(&app, Method::GET, "/guardrails/list", "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let text = from_utf8(&bytes).unwrap();
    assert!(text.contains(r#""guardrail_name":"tools""#));
    assert!(text.contains(r#""guardrail_id":"fixed""#));
    assert!(text.contains(r#""api_key":"sa****al""#));
    assert!(!text.contains("sample-credential"));
    assert!(text.contains(r#""only_scan_new_messages":true"#));
    assert!(text.contains(r#""additional_provider_specific_params":{"region":"west"}"#));
    assert!(text.contains(r#""labels":["os.environ/REGION",{"region":"west"}]"#));
    assert!(text.contains(r#""absent":null"#));
    assert!(text.contains(r#""empty":null"#));
}

#[test]
fn mount_config_isolates_malformed_entries() {
    let document = LoadedDocument::from_source(
        "
guardrails:
  - {guardrail_name: first}
  - invalid
  - {guardrail_name: bad, litellm_params: 42}
  - {guardrail_name: last, litellm_params: null}
",
    )
    .unwrap();
    let entries = FileGuardrails::load(&document, &BTreeMap::new()).guardrails();
    let expected = ["first", "last"].map(|name| ConfigGuardrail {
        guardrail_id: None,
        guardrail_name: name.to_owned(),
        litellm_params: None,
        guardrail_info: None,
    });
    assert_eq!(entries, expected);
}

fn mounted_with_environment(source: &str, environment: BTreeMap<String, String>) -> Router {
    let loaded = ConfigLoader {
        lookup: environment.clone(),
    }
    .load(&format!("{MASTER}{source}"))
    .unwrap();
    let executor = chat_executor(&loaded, &environment, StdRng::seed_from_u64(1)).unwrap();
    let memory = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        environment,
    )
    .unwrap();
    let state = Arc::new(ServerState::new(
        &loaded,
        Arc::new(executor),
        Arc::new(memory),
    ));
    guardrails::mount(Router::new(), &state).layer(Extension(master_caller()))
}

#[test]
fn mount_resolves_default_on_in_document() {
    let source = "
guardrails:
  - guardrail_name: tools
    litellm_params: {default_on: os.environ/ENABLED}
";
    let document = LoadedDocument::from_source(source).unwrap();
    let env = BTreeMap::from([("ENABLED".to_owned(), "true".to_owned())]);
    let entries = FileGuardrails::load(&document, &env).guardrails();
    let params = entries.first().unwrap().litellm_params.as_ref().unwrap();
    assert!(params.get("default_on").unwrap().as_bool().unwrap());
}

#[rstest]
#[case::list("/v2/guardrails/list")]
#[case::info("/guardrails/fixed")]
#[case::alias("/guardrails/fixed/info")]
#[tokio::test]
async fn mount_live_provider_defaults(#[case] path: &str) {
    let state = state_for(&config(ENTRY));
    register_configured(&state).await;
    let app = router(state, Router::new(), Router::new());
    let response = authorized(&app, Method::GET, path, "").await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let text = from_utf8(&bytes).unwrap();
    assert!(text.contains(r#""action":"block""#));
    assert!(text.contains(r#""api_key":"ab****gh""#));
    assert!(!text.contains("abcdefgh"));
    assert!(text.contains(r#""chunk_budget_chars":25000"#));
    assert!(text.contains(r#""presidio_language":"en""#));
    assert!(text.contains(r#""detect_execution_intent":true"#));
}

#[test]
fn mount_defaults_keep_overrides_and_db_params() {
    let defaults = provider_defaults().unwrap();
    assert_eq!(defaults.0.len(), 29);
    let mut entry: GuardrailInfoResponse = serde_json::from_str(
        r#"{"guardrail_name":"tools","guardrail_definition_location":"db","litellm_params":{"action":"mask","version":0}}"#,
    ).unwrap();
    let original = entry.litellm_params.as_ref().unwrap().extra.clone();
    apply_defaults(&mut entry, &defaults);
    assert_eq!(entry.litellm_params.as_ref().unwrap().extra, original);
    entry.guardrail_definition_location = GuardrailDefinitionLocation::Config;
    apply_defaults(&mut entry, &defaults);
    let OpaqueParams(fields) = entry.litellm_params.take().unwrap().extra;
    assert_eq!(fields.len(), 29);
    assert_eq!(
        fields.get("action"),
        Some(&GuardrailValue::Text("mask".to_owned()))
    );
    assert_eq!(
        fields.get("version"),
        Some(&GuardrailValue::SignedInteger(0))
    );
    apply_defaults(&mut entry, &defaults);
    assert!(entry.litellm_params.is_none());
}
