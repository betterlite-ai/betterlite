use std::str::from_utf8;

use axum::extract::Extension;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_auth::auth_key_lookup::{KeyAuthenticator, KeyLookupOutcome};
use betterlite_auth::ui_session_identity::UiSessionTeams as _;
use betterlite_core::api::vector_store_access::auth::ObjectPermissionLookup;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::schema_baseline::MigrationFile;
use betterlite_db::schema_daily_usage::ADD_MANAGED_VECTOR_STORES;
use betterlite_db::schema_managed_resources::MANAGED_VECTOR_STORE_INDEX;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use super::{
    AuthContext, SEARCH, Stores, assert_error, context, gateway, index_request, master_caller,
    post, send, state_for,
};
use crate::app::spend::cli_writer_store;
use axum::Router;
use axum::http::{Method, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object;
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn fixture_with(migration: MigrationFile) -> PostgresFixture {
    let url = Environment::parse_from(["indexes"])
        .url
        .map(SecretString::from);
    let schema = from_utf8(migration.bytes).unwrap();
    PostgresFixture::provision_with_statements(url.as_ref(), vec![schema.to_owned()])
        .resolve()
        .await
        .unwrap()
}

async fn index_fixture() -> PostgresFixture {
    fixture_with(MANAGED_VECTOR_STORE_INDEX).await
}

#[tokio::test]
async fn database_permissions_fail_closed() {
    let fixture = index_fixture().await;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  database_url: '{}'",
        fixture.options.url.expose_secret()
    ))
    .unwrap();
    let state = state_for(&config);
    let mut stores = Stores::new(&state, cli_writer_store(&state)).unwrap();
    assert!(ObjectPermissionLookup::has_database(&stores));
    assert!(stores.users.has_database());
    // Cache-first permission reads treat a missing table as no grant.
    assert!(stores.load_permission("unknown").await.unwrap().is_none());
    stores.users.user_teams("unknown", true).await.unwrap_err();
    let mut data = Object::new();
    stores.registry.add_store(serde_json::from_str(r#"{"vector_store_id":"private","team_id":"owner","litellm_params":{"api_key":"server"}}"#).unwrap());
    let caller = context(r#"{"user_role":"internal_user","object_permission_id":"unknown"}"#);
    let key = caller.principal.source_key.0.as_ref().unwrap();
    let denied = stores
        .overlay(&mut data, "private", Some(key))
        .await
        .unwrap_err();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert!(data.is_empty());
    let error = stores.overlay(&mut data, "absent", None).await.unwrap_err();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    drop(stores);
    drop(state);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn index_admin_create_and_list() {
    let fixture = index_fixture().await;
    let app = gateway(
        &format!("  database_url: '{}'", fixture.options.url.expose_secret()),
        BTreeMap::new(),
    );
    let admin = context(r#"{"user_role":"proxy_admin","user_id":"writer"}"#);
    assert_index_flow(&app, admin).await;
    drop(app);
    fixture.close_async().await.unwrap();
}

async fn assert_index_flow(app: &Router, admin: AuthContext) {
    let (_, empty) = send(
        app,
        index_request(Method::GET, admin.clone()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(
        empty,
        serde_json::from_str::<JsonValue>(r#"{"object":"list","data":[]}"#).unwrap()
    );
    let (_, created) = send(
        app,
        index_request(Method::POST, admin.clone()),
        StatusCode::OK,
    )
    .await;
    assert_eq!(created.get("created_by"), Some(&JsonValue::from("writer")));
    assert_eq!(created.get("updated_by"), Some(&JsonValue::from("writer")));
    assert_eq!(created.get("index_name"), Some(&JsonValue::from("docs")));
    let (_, duplicate) = send(
        app,
        index_request(Method::POST, admin.clone()),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(
        duplicate,
        serde_json::from_str::<JsonValue>(r#"{"detail":"Index docs already exists"}"#).unwrap()
    );
    let (_, listed) = send(app, index_request(Method::GET, admin), StatusCode::OK).await;
    assert_eq!(
        listed,
        serde_json::from_str::<JsonValue>(&format!(r#"{{"object":"list","data":[{created}]}}"#))
            .unwrap()
    );
}

#[tokio::test]
async fn missing_index_table_is_not_a_transport_outage() {
    let fixture = fixture_with(ADD_MANAGED_VECTOR_STORES).await;
    let app = gateway(
        &format!("  database_url: '{}'", fixture.options.url.expose_secret()),
        BTreeMap::new(),
    );
    let (_, body) = send(
        &app,
        index_request(Method::GET, master_caller()),
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert_eq!(
        body.pointer("/error/type"),
        Some(&JsonValue::from("internal_server_error"))
    );
    drop(app);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn index_outage_uses_the_shared_database_503() {
    // Nothing listens on port 1, so the pool's connection is refused at the transport level.
    let app = gateway(
        "  database_url: postgresql://user:pass@127.0.0.1:1/absent",
        BTreeMap::new(),
    );
    let (_, body) = send(
        &app,
        index_request(Method::GET, master_caller()),
        StatusCode::SERVICE_UNAVAILABLE,
    )
    .await;
    assert_error(&body, "no_db_connection", "503", &JsonValue::from("None"));
}

#[tokio::test]
async fn deadline_expiry_answers_request_timeout() {
    let fixture = index_fixture().await;
    let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
        .max_size(1)
        .build()
        .unwrap();
    let blocker = pool.get().await.unwrap();
    blocker
        .batch_execute(
            "BEGIN; LOCK TABLE \"LiteLLM_ManagedVectorStoreIndexTable\" IN ACCESS EXCLUSIVE MODE",
        )
        .await
        .unwrap();
    let lookup = BTreeMap::from([(
        "PROXY_DB_LOOKUP_DEADLINE_SECONDS".to_owned(),
        "0.2".to_owned(),
    )]);
    let app = gateway(
        &format!("  database_url: '{}'", fixture.options.url.expose_secret()),
        lookup,
    );
    let (_, body) = send(
        &app,
        index_request(Method::GET, master_caller()),
        StatusCode::REQUEST_TIMEOUT,
    )
    .await;
    assert_error(&body, "invalid_request_error", "408", &JsonValue::Null);
    blocker.batch_execute("ROLLBACK").await.unwrap();
    drop(blocker);
    drop(pool);
    drop(app);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn managed_store_lookup_deadline_answers_request_timeout() {
    let fixture = fixture_with(ADD_MANAGED_VECTOR_STORES).await;
    let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
        .max_size(1)
        .build()
        .unwrap();
    let blocker = pool.get().await.unwrap();
    blocker
        .batch_execute(
            "BEGIN; LOCK TABLE \"LiteLLM_ManagedVectorStoresTable\" IN ACCESS EXCLUSIVE MODE",
        )
        .await
        .unwrap();
    let lookup = BTreeMap::from([(
        "PROXY_DB_LOOKUP_DEADLINE_SECONDS".to_owned(),
        "0.2".to_owned(),
    )]);
    let app = gateway(
        &format!("  database_url: '{}'", fixture.options.url.expose_secret()),
        lookup,
    );
    let mut request = post(SEARCH, r#"{"query":"hello"}"#);
    request.extensions_mut().insert(master_caller());
    let (_, body) = send(&app, request, StatusCode::REQUEST_TIMEOUT).await;
    assert_error(&body, "invalid_request_error", "408", &JsonValue::Null);
    blocker.batch_execute("ROLLBACK").await.unwrap();
    drop(blocker);
    drop(pool);
    drop(app);
    fixture.close_async().await.unwrap();
}

struct UnavailableAuthenticator;

#[async_trait::async_trait]
impl KeyAuthenticator for UnavailableAuthenticator {
    async fn authenticate(&self, _presented: &str) -> Result<KeyLookupOutcome, KeyLookupError> {
        Err(KeyLookupError::Lookup(DbLookupError::Database(DbError {
            error_type: ErrorType::Connect,
            message: String::from("pool closed"),
            code: None,
            meta_code: None,
            traceback_modules: Vec::new(),
            cause: None,
        })))
    }
}

#[tokio::test]
async fn database_outage_is_not_a_credential_error() {
    let authenticator: Arc<dyn KeyAuthenticator> = Arc::new(UnavailableAuthenticator);
    let app = gateway("", BTreeMap::new()).layer(Extension(authenticator));
    let mut request = post(SEARCH, r#"{"query":"hello"}"#);
    request
        .headers_mut()
        .insert("authorization", "Bearer sk-other".parse().unwrap());
    let (_, body) = send(&app, request, StatusCode::SERVICE_UNAVAILABLE).await;
    assert_error(&body, "no_db_connection", "503", &JsonValue::from("None"));
}
