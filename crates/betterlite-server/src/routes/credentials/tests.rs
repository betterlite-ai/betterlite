#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use betterlite_config::credentials::CredentialItem;
use betterlite_config::loader::ConfigLoader;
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
use crate::credentials::encryption::decrypt_credential_values;
use crate::routes::tests::{empty_config, state_for};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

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

async fn database_state() -> (PostgresFixture, Arc<ServerState>) {
    let url = Environment::parse_from(["credential-tests"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_name_generator(
        url.as_ref(),
        &FixtureSeed::default(),
        &mut RandomDatabaseName,
    )
    .resolve()
    .await
    .unwrap();
    let manager = Manager::new(fixture.options.config.clone(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: fixture-master}")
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
async fn writes_use_shared_storage() {
    let (fixture, state) = database_state().await;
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
async fn rejects_lost_update() {
    let (fixture, state) = database_state().await;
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
            .install_from_config(&config, false)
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
fn auth_admits_registered_paths(#[case] path: &str, #[case] method: &str) {
    admit(path, method).unwrap();
}

#[rstest]
#[case::wrong_method("PUT", "/credentials/team/key")]
#[case::post_child("POST", "/credentials/item")]
#[case::empty_lookup("GET", "/credentials/by_name/")]
#[case::missing_name("PATCH", "/credentials/")]
#[case::missing_model("GET", "/credentials/by_model/")]
#[case::nested_model("GET", "/credentials/by_model/team/dep")]
#[case::bare_name("GET", "/credentials/team")]
#[case::versioned("GET", "/v1/credentials")]
#[case::near_miss("DELETE", "/credentials-extra/key")]
fn auth_rejects_unregistered_paths(#[case] method: &str, #[case] path: &str) {
    admit(path, method).unwrap_err();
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
        .body(Body::from(vec![b' '; 1_048_577]))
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
