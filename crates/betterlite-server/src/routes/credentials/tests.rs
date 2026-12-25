#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use betterlite_config::credentials::CredentialItem;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::credential::CredentialError;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::{PostgresFixture, RandomDatabaseName};
use betterlite_postgres_fixture::seed::FixtureSeed;
use betterlite_server_management::credential_store::CredentialStoreError;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::SecretString;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use super::routes;
use crate::auth::auth_key_lookup::tests::caller_through_key_stage;
use crate::auth::route_match::admit;
use crate::credentials::encryption::{decrypt_credential_values, encrypt_credential_values};
use crate::routes::tests::router;
use crate::routes::tests::{empty_config, state_for};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

const CONFIG: &str = "general_settings: {master_key: fixture-master}";
const SEEDED: &str = r#"{"credentials":{
    "signing_key":"fixture-master",
    "rows":[{"credential_name":"team/key","credential_info":{"owner":"demo"},
             "credential_values":{"api_key":"sk-original","api_base":"base"}}]
}}"#;
const CREATE: &str = r#"{"credential_name":"team/key","credential_info":{"owner":"demo"},"credential_values":{"api_key":"sk-original","api_base":"base"}}"#;
const PATCH: &str = r#"{"credential_name":"new","credential_info":{},"credential_values":{"api_key":"sk-updated"}}"#;
const MODEL: &str = "
model_list:
  - model_name: public
    litellm_params: {model: openai/gpt-4o, api_key: sk-deployment}
    model_info: {id: dep}
";

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database_state(seed: &FixtureSeed, yaml: &str) -> (PostgresFixture, Arc<ServerState>) {
    let url = Environment::parse_from(["credential-tests"])
        .url
        .map(SecretString::from);
    let fixture =
        PostgresFixture::provision_with_name_generator(url.as_ref(), seed, &mut RandomDatabaseName)
            .resolve()
            .await
            .unwrap();
    let manager = Manager::new(fixture.options.config.clone(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(yaml)
    .unwrap();
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(2)).unwrap();
    let mut services = shared(
        Arc::clone(&chat.bundled_catalog),
        chat.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    services.db = Some(Arc::new(PostgresStore { pool: Some(pool) }));
    let state = ServerState::new(&config, Arc::new(chat), Arc::new(services));
    (fixture, Arc::new(state))
}

async fn call(
    app: &Router,
    method: Method,
    path: &str,
    body: &'static str,
) -> (StatusCode, String) {
    let actor = if method == Method::PATCH {
        "editor"
    } else {
        "creator"
    };
    let caller = caller_through_key_stage(&format!(r#"{{"user_id":"{actor}"}}"#));
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .extension(caller)
        .body(Body::from(body))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn loads_stored_credentials_once() {
    let seed: FixtureSeed = serde_json::from_str(SEEDED).unwrap();
    let config = "
general_settings: {master_key: fixture-master, store_model_in_db: true}
credential_list:
  - credential_name: team/key
    credential_info: {}
    credential_values: {api_key: stale}
  - credential_name: configured
    credential_info: {}
    credential_values: {api_key: unchanged}
";
    let (fixture, state) = database_state(&seed, config).await;
    let app = routes(&state);
    let path = "/credentials/by_name/team/key";
    let (status, body) = call(&app, Method::GET, path, "").await;
    assert_eq!(status, StatusCode::OK);
    let expected: CredentialItem = serde_json::from_str(CREATE).unwrap();
    let registry = &state.shared.credentials;
    assert_eq!(registry.find_credential("team/key"), Some(expected));
    assert!(body.contains("sk****al"));
    assert!(registry.find_credential("configured").is_some());
    registry.remove_credential("team/key");
    let (removed, _) = call(&app, Method::GET, path, "").await;
    assert_eq!(removed, StatusCode::NOT_FOUND);
    drop(app);
    drop(state);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn loads_nested_credentials() {
    let config = "general_settings: {master_key: fixture-master, store_model_in_db: true}";
    let (fixture, state) = database_state(&FixtureSeed::default(), config).await;
    let handlers = state.credentials.handlers();
    let store = handlers.store.as_ref().unwrap();
    let expected: CredentialItem = serde_json::from_str(
        r#"{"credential_name":"vertex","credential_info":{},"credential_values":{
            "vertex_credentials":{"project_id":"demo-project","private_key":"sk-nested"},
            "regions":["us-central1",{"name":"east"}]
        }}"#,
    )
    .unwrap();
    let sealed = encrypt_credential_values(&handlers.cipher, &expected, None).unwrap();
    store.create(&sealed, Some("creator")).await.unwrap();
    let legacy = serde_json::from_str(
        r#"{"credential_name":"legacy","credential_info":{},"credential_values":{
            "settings":{"endpoint":"plain-endpoint"}
        }}"#,
    )
    .unwrap();
    store.create(&legacy, Some("creator")).await.unwrap();
    drop(handlers);
    let (status, body) = call(&routes(&state), Method::GET, "/credentials", "").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        state.shared.credentials.find_credential("vertex"),
        Some(expected)
    );
    assert!(body.contains("demo-project"));
    assert!(body.contains("us-central1"));
    assert!(body.contains("plain-endpoint"));
    assert!(body.contains("sk****ed"));
    assert!(!body.contains("sk-nested"));
    drop(state);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn load_failure_keeps_config() {
    let config = "
general_settings: {master_key: fixture-master, store_model_in_db: true}
credential_list:
  - credential_name: configured
    credential_info: {}
    credential_values: {api_key: sk-configured}
";
    let (fixture, state) = database_state(&FixtureSeed::default(), config).await;
    let db = state.shared.db.as_ref().unwrap();
    db.pool.as_ref().unwrap().close();
    let app = routes(&state);
    let (status, body) = call(&app, Method::GET, "/credentials/by_name/configured", "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("sk****ed"));
    drop(app);
    drop(state);
    fixture.close_async().await.unwrap();
}

#[rstest]
#[case::cold(CONFIG, false)]
#[case::resident(
    "general_settings: {master_key: fixture-master, store_model_in_db: true}",
    true
)]
#[tokio::test]
async fn patch_first_request(#[case] config: &str, #[case] resident: bool) {
    let seed: FixtureSeed = serde_json::from_str(SEEDED).unwrap();
    let (fixture, state) = database_state(&seed, config).await;
    let app = routes(&state);
    let (status, _) = call(&app, Method::PATCH, "/credentials/team/key", PATCH).await;
    assert_eq!(status, StatusCode::OK);
    let registry = &state.shared.credentials;
    assert!(registry.find_credential("team/key").is_none());
    assert_eq!(registry.find_credential("new").is_some(), resident);
    drop(app);
    drop(state);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn writes_use_shared_storage() {
    let (fixture, state) = database_state(&FixtureSeed::default(), CONFIG).await;
    let app = routes(&state);
    let (created, _) = call(&app, Method::POST, "/credentials", CREATE).await;
    assert_eq!(created, StatusCode::OK);
    let registry = &state.shared.credentials;
    let item: CredentialItem = serde_json::from_str(CREATE).unwrap();
    assert_eq!(registry.find_credential("team/key"), Some(item));
    let (duplicate, _) = call(&app, Method::POST, "/credentials", CREATE).await;
    assert_eq!(duplicate, StatusCode::CONFLICT);
    let (updated, _) = call(&app, Method::PATCH, "/credentials/team/key", PATCH).await;
    assert_eq!(updated, StatusCode::OK);
    assert!(registry.find_credential("team/key").is_none());
    assert_saved(&state).await;
    let (deleted, _) = call(&app, Method::DELETE, "/credentials/new", "").await;
    assert_eq!(deleted, StatusCode::OK);
    assert!(registry.credential_list().is_empty());
    let (missing, _) = call(&app, Method::DELETE, "/credentials/new", "").await;
    assert_eq!(missing, StatusCode::NOT_FOUND);
    drop(app);
    drop(state);
    fixture.close_async().await.unwrap();
}

async fn assert_saved(state: &ServerState) {
    let db = state.shared.db.as_ref().unwrap();
    let client = db.session().await.unwrap();
    let row = client
        .query_one(
            r#"SELECT created_by, updated_by, credential_values->>'api_key',
        credential_info->>'owner' FROM "LiteLLM_CredentialsTable" WHERE credential_name='new'"#,
            &[],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "creator");
    assert_eq!(row.get::<_, String>(1), "editor");
    assert!(!row.get::<_, String>(2).contains("sk-updated"));
    assert_eq!(row.get::<_, String>(3), "demo");
    drop(client);
    let handlers = state.credentials.handlers();
    let store = handlers.store.unwrap();
    let saved = store.find_by_name("new").await.unwrap().unwrap();
    let expected: CredentialItem = serde_json::from_str(
        r#"{"credential_name":"new","credential_values":{"api_key":"sk-updated","api_base":"base"},"credential_info":{"owner":"demo"}}"#,
    ).unwrap();
    assert_eq!(
        decrypt_credential_values(&handlers.cipher, &saved),
        expected
    );
    assert_eq!(
        state.shared.credentials.find_credential("new"),
        Some(expected)
    );
}

#[tokio::test]
async fn empty_name_in_shared_store() {
    let (fixture, state) = database_state(&FixtureSeed::default(), CONFIG).await;
    let app = routes(&state);
    let create = r#"{"credential_name":"","credential_info":{"owner":"demo"},"credential_values":{"api_key":"sk-original"}}"#;
    let (missing, _) = call(&app, Method::PATCH, "/credentials/", PATCH).await;
    assert_eq!(missing, StatusCode::NOT_FOUND);
    let (created, _) = call(&app, Method::POST, "/credentials", create).await;
    assert_eq!(created, StatusCode::OK);
    let (read, view) = call(&app, Method::GET, "/credentials/by_name/", "").await;
    assert_eq!(read, StatusCode::OK);
    let masked = create.replace("sk-original", "sk****al");
    let expected: CredentialItem = serde_json::from_str(&masked).unwrap();
    assert_eq!(
        serde_json::from_str::<CredentialItem>(&view).unwrap(),
        expected
    );
    let (patched, update) = call(&app, Method::PATCH, "/credentials/", PATCH).await;
    assert_eq!(patched, StatusCode::OK);
    assert_eq!(
        update,
        r#"{"success":true,"message":"Credential updated successfully"}"#
    );
    let registry = &state.shared.credentials;
    assert!(registry.find_credential("").is_none());
    assert!(registry.find_credential("new").is_some());
    let (recreated, _) = call(&app, Method::POST, "/credentials", create).await;
    assert_eq!(recreated, StatusCode::OK);
    let (deleted, result) = call(&app, Method::DELETE, "/credentials/", "").await;
    assert_eq!(deleted, StatusCode::OK);
    assert_eq!(
        result,
        r#"{"success":true,"message":"Credential deleted successfully"}"#
    );
    assert!(registry.find_credential("").is_none());
    let (again, _) = call(&app, Method::DELETE, "/credentials/", "").await;
    assert_eq!(again, StatusCode::NOT_FOUND);
    drop(app);
    drop(state);
    fixture.close_async().await.unwrap();
}

fn install_model(state: &ServerState) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(MODEL)
    .unwrap();
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
}

#[tokio::test]
async fn lookup_prefix_writes() {
    let (fixture, state) = database_state(&FixtureSeed::default(), CONFIG).await;
    let app = routes(&state);
    let create = r#"{"credential_name":"by_name/demo","credential_info":{},"credential_values":{"api_key":"sk-original"}}"#;
    let (created, _) = call(&app, Method::POST, "/credentials", create).await;
    assert_eq!(created, StatusCode::OK);
    let path = "/credentials/by_name/demo";
    let rename_body = r#"{"credential_name":"by_model/dep","credential_info":{},"model_id":"dep"}"#;
    let (absent, _) = call(&app, Method::PATCH, path, rename_body).await;
    assert_eq!(absent, StatusCode::INTERNAL_SERVER_ERROR);
    install_model(&state);
    let mounted = routes(&state);
    let missing = r#"{"credential_name":"by_model/dep","credential_info":{},"model_id":"bad"}"#;
    let (unknown, _) = call(&mounted, Method::PATCH, path, missing).await;
    assert_eq!(unknown, StatusCode::NOT_FOUND);
    let (patched, _) = call(&mounted, Method::PATCH, path, rename_body).await;
    assert_eq!(patched, StatusCode::OK);
    let lookup = "/credentials/by_name/by_model/dep";
    let (read, view) = call(&mounted, Method::GET, lookup, "").await;
    assert_eq!(read, StatusCode::OK);
    assert!(view.contains("sk****nt"));
    let (deleted, _) = call(&mounted, Method::DELETE, "/credentials/by_model/dep", "").await;
    assert_eq!(deleted, StatusCode::OK);
    assert!(state.shared.credentials.credential_list().is_empty());
    drop(mounted);
    drop(app);
    drop(state);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn rejects_lost_update() {
    let (fixture, state) = database_state(&FixtureSeed::default(), CONFIG).await;
    let handlers = state.credentials.handlers();
    let store = handlers.store.unwrap();
    let item = serde_json::from_str(CREATE).unwrap();
    let error = store
        .update("absent", &item, Some("editor"))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CredentialStoreError::Repository {
            source: CredentialError::Table(TableError::MissingRow)
        }
    ));
    store.create(&item, None).await.unwrap_err();
    drop(store);
    drop(state);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn live_deployment_lookup() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(MODEL)
    .unwrap();
    let state = state_for(&config);
    let path = "/credentials/by_model/dep";
    let (missing, error) = call(&routes(&state), Method::GET, path, "").await;
    assert_eq!(missing, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(error.contains("LLM router not found"));
    assert!(
        state
            .shared
            .router
            .install_from_config(&config, false, RouterConstruction::default())
            .unwrap()
    );
    let app = routes(&state);
    let (status, body) = call(&app, Method::GET, path, "").await;
    assert_eq!(status, StatusCode::OK);
    let view: CredentialItem = serde_json::from_str(&body).unwrap();
    let expected: CredentialItem = serde_json::from_str(
        r#"{"credential_name":"public-credential-dep","credential_info":{},"credential_values":{"api_key":"sk****nt"}}"#,
    ).unwrap();
    assert_eq!(view, expected);
    let (by_name, _) = call(&app, Method::GET, "/credentials/by_model/public", "").await;
    assert_eq!(by_name, StatusCode::NOT_FOUND);
    let router = state.shared.router.get().unwrap();
    let mut snapshot = router.catalog_snapshot().as_ref().clone();
    snapshot
        .models
        .first_mut()
        .unwrap()
        .model_info
        .insert("blocked".to_owned(), Json::Bool(true));
    *router.catalog.write().unwrap() = Arc::new(snapshot);
    let (blocked, _) = call(&app, Method::GET, path, "").await;
    assert_eq!(blocked, StatusCode::NOT_FOUND);
}

#[rstest]
#[case::post(Method::POST, "/credentials", CREATE)]
#[case::patch(Method::PATCH, "/credentials/team/key", PATCH)]
#[case::delete(Method::DELETE, "/credentials/team/key", "")]
#[case::patch_empty(Method::PATCH, "/credentials/", PATCH)]
#[case::delete_empty(Method::DELETE, "/credentials/", "")]
#[tokio::test]
async fn no_database(#[case] method: Method, #[case] path: &str, #[case] body: &'static str) {
    let state = state_for(&empty_config());
    assert!(state.credentials.handlers().store.is_none());
    let app = routes(&state);
    let (status, _) = call(&app, method, path, body).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn reads_shared_registry() {
    let state = state_for(&empty_config());
    let app = routes(&state);
    state
        .shared
        .credentials
        .upsert_credentials(vec![serde_json::from_str(CREATE).unwrap()]);
    let (status, body) = call(&app, Method::GET, "/credentials/by_name/team%2Fkey", "").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("sk****al"));
    let (listed, list) = call(&app, Method::GET, "/credentials", "").await;
    assert_eq!(listed, StatusCode::OK);
    assert!(list.contains(&body));
}

#[tokio::test]
async fn missing_values_are_invalid() {
    let app = routes(&state_for(&empty_config()));
    let (status, body) = call(
        &app,
        Method::POST,
        "/credentials",
        r#"{"credential_name":"broken","credential_info":{}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body.contains("Either credential_values or model_id must be set"));
    assert!(body.contains("value_error"));
}

#[rstest]
#[case::post("/credentials", "POST")]
#[case::list("/credentials", "GET")]
#[case::name("/credentials/by_name/team/key", "GET")]
#[case::model("/credentials/by_model/dep", "GET")]
#[case::patch("/credentials/team/key", "PATCH")]
#[case::delete("/credentials/team/key", "DELETE")]
#[case::empty_lookup("/credentials/by_name/", "GET")]
#[case::empty_patch("/credentials/", "PATCH")]
#[case::empty_delete("/credentials/", "DELETE")]
fn auth_admits_registered_paths(#[case] path: &str, #[case] method: &str) {
    admit(path, method).unwrap();
}

#[rstest]
#[case::versioned("GET", "/v1/credentials")]
#[case::near_miss("DELETE", "/credentials-extra/key")]
fn auth_rejects_unregistered_paths(#[case] method: &str, #[case] path: &str) {
    admit(path, method).unwrap_err();
}

async fn request_without_key(method: Method, path: &str) -> Response {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-credential-admin"));
    let app = router(state_for(&config), Router::new(), Router::new());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    app.oneshot(request).await.unwrap()
}

#[rstest]
#[case::migrate(Method::POST, "/credentials/migrate-encryption")]
#[case::check(Method::GET, "/credentials/migrate-encryption/check")]
#[tokio::test]
async fn migration_reaches_auth(#[case] method: Method, #[case] path: &str) {
    let response = request_without_key(method, path).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[rstest]
#[case::collection(Method::PUT, "/credentials", "POST")]
#[case::wrong_method(Method::PUT, "/credentials/team/key", "DELETE")]
#[case::post_child(Method::POST, "/credentials/item", "DELETE")]
#[case::missing_model(Method::GET, "/credentials/by_model/", "DELETE")]
#[case::nested_model(Method::GET, "/credentials/by_model/team/dep", "DELETE")]
#[case::bare_name(Method::GET, "/credentials/team", "DELETE")]
#[case::lookup(Method::POST, "/credentials/by_name/", "GET")]
#[case::model(Method::PUT, "/credentials/by_model/id", "GET")]
#[tokio::test]
async fn method_error_before_auth(#[case] method: Method, #[case] path: &str, #[case] allow: &str) {
    let response = request_without_key(method, path).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers().get(header::ALLOW).unwrap(), allow);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(&*body, br#"{"detail":"Method Not Allowed"}"#);
}

#[rstest]
#[case::lookup(
    Method::GET,
    "/credentials/by_name/",
    "",
    StatusCode::NOT_FOUND,
    "internal_server_error"
)]
#[case::patch(
    Method::PATCH,
    "/credentials/",
    "{}",
    StatusCode::UNPROCESSABLE_ENTITY,
    "credential_info"
)]
#[tokio::test]
async fn empty_path_through_auth(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &'static str,
    #[case] expected: StatusCode,
    #[case] detail: &str,
) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-credential-admin"));
    let app = router(state_for(&config), Router::new(), Router::new());
    let denied = Request::builder()
        .method(method.clone())
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(denied).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer sk-credential-admin")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected);
    let bytes = to_bytes(response.into_body(), 2048).await.unwrap();
    assert!(String::from_utf8(bytes.to_vec()).unwrap().contains(detail));
}

#[rstest]
#[case::malformed(
    "{bad",
    r#"{"type":"json_invalid","loc":["body",1],"msg":"JSON decode error"}"#
)]
#[case::empty("", r#"{"type":"missing","loc":["body"],"msg":"Field required"}"#)]
#[case::null("null", r#"{"type":"missing","loc":["body"],"msg":"Field required"}"#)]
#[case::non_object("[]", r#"{"type":"model_attributes_type","loc":["body"],"msg":"Input should be a valid dictionary or object to extract fields from"}"#)]
#[case::missing_info(
    r#"{"credential_name":"name"}"#,
    r#"{"type":"missing","loc":["body","credential_info"],"msg":"Field required"}"#
)]
#[case::object_name(r#"{"credential_name":{},"credential_info":{}}"#, r#"{"type":"string_type","loc":["body","credential_name"],"msg":"Input should be a valid string"}"#)]
#[case::wrong_name(r#"{"credential_name":null,"credential_info":{}}"#, r#"{"type":"string_type","loc":["body","credential_name"],"msg":"Input should be a valid string"}"#)]
#[case::wrong_values(r#"{"credential_name":"name","credential_info":{},"credential_values":"private"}"#, r#"{"type":"dict_type","loc":["body","credential_values"],"msg":"Input should be a valid dictionary"}"#)]
#[case::wrong_model(
    r#"{"credential_name":"name","credential_info":{},"model_id":false}"#,
    r#"{"type":"string_type","loc":["body","model_id"],"msg":"Input should be a valid string"}"#
)]
#[tokio::test]
async fn invalid_patch_detail(#[case] body: &'static str, #[case] issue: &str) {
    let app = routes(&state_for(&empty_config()));
    let (status, response) = call(&app, Method::PATCH, "/credentials/name", body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(response, format!(r#"{{"detail":[{issue}]}}"#));
    assert!(!response.contains("private"));
}

#[tokio::test]
async fn malformed_create_detail() {
    let app = routes(&state_for(&empty_config()));
    let (status, response) = call(&app, Method::POST, "/credentials", "{\n  \"secret\":").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        response,
        r#"{"detail":[{"type":"json_invalid","loc":["body",13],"msg":"JSON decode error"}]}"#
    );
}

#[tokio::test]
async fn oversized_writes_are_bounded() {
    let app = routes(&state_for(&empty_config()));
    let request = Request::post("/credentials")
        .body(Body::from(vec![b' '; 0x0010_0001]))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert!(
        String::from_utf8(bytes.to_vec())
            .unwrap()
            .contains("too large")
    );
}
