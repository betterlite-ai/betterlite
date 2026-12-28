#![cfg(test)]

use super::hooks::load_hooks;
use super::http::update as update_handler;
use super::wiring::UpdateState;
use super::wrapper::UpdateCache;
use crate::routes::tests::state_for;
use crate::server::chat_setup::chat_executor;
use crate::server::inputs::{ServerInputs, StartupOutputs};
use crate::server::listener::ListenerOptions;
use crate::server::shared_state::shared_from_process;
use crate::server::{ServerError, application, run};
use crate::state::ServerState;
use crate::state::auth_key_lookup::{Composed, Slot};
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Extension, State};
use axum::http::{HeaderMap, Request, StatusCode};
use betterlite_auth::auth_context_sources::router_settings::MAX_ROUTER_SETTINGS_BYTES;
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::auth_key_lookup::cache::KeyCache as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_management::management_effects::eviction::ManagementCacheEviction as _;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_management::python_hooks::slots::HookSlot;
use clap::Parser;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

const THREE_HOOKS: &str = "async def on_generate(data):\n    return {}\n\nasync def on_update(data):\n    return {}\n\nasync def on_policy(data):\n    return {}\n";

fn hook_config(settings: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(settings)
    .unwrap()
}

#[tokio::test]
async fn hooks_load_generate_update_and_policy() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("b10439_hooks.py"), THREE_HOOKS).unwrap();
    let config_path = directory.path().join("config.yaml");
    fs::write(&config_path, b"model_list: []\n").unwrap();
    let config = hook_config(
        "general_settings:\n  custom_key_generate: b10439_hooks.on_generate\n  custom_key_update: b10439_hooks.on_update\n  custom_key_policy: b10439_hooks.on_policy\n",
    );
    let state = state_for(&config);
    let python = PythonHooks::new(Some(config_path));
    let loaded = load_hooks(state.as_ref(), &python).await;
    assert!(loaded.error.is_none());
    let generate = loaded.hooks.generate.as_ref().unwrap();
    assert_eq!(generate.slot, HookSlot::CustomKeyGenerate);
    assert_eq!(generate.value, "b10439_hooks.on_generate");
    let update = loaded.hooks.update.as_ref().unwrap();
    assert_eq!(update.slot, HookSlot::CustomKeyUpdate);
    assert_eq!(update.value, "b10439_hooks.on_update");
    let policy = loaded.hooks.policy.as_ref().unwrap();
    assert_eq!(policy.slot, HookSlot::CustomKeyPolicy);
    assert_eq!(policy.value, "b10439_hooks.on_policy");
}

#[tokio::test]
async fn hooks_load_failure_discards_partial_hooks() {
    let directory = tempfile::tempdir().unwrap();
    fs::write(directory.path().join("b10439_hooks.py"), THREE_HOOKS).unwrap();
    let config_path = directory.path().join("config.yaml");
    fs::write(&config_path, b"model_list: []\n").unwrap();
    let config = hook_config(
        "general_settings:\n  custom_key_generate: b10439_hooks.on_generate\n  custom_key_policy: b10439_hooks.missing\n",
    );
    let state = state_for(&config);
    let python = PythonHooks::new(Some(config_path));
    let loaded = load_hooks(state.as_ref(), &python).await;
    assert!(loaded.error.is_some());
    assert!(loaded.hooks.generate.is_none());
    assert!(loaded.hooks.update.is_none());
    assert!(loaded.hooks.policy.is_none());
}

#[tokio::test]
async fn management_evicts_the_live_auth_cache() {
    let (fixture, state) = provision().await;
    assert!(Slot::composed(&state.auth_key_lookup).is_none());
    let authenticator = Slot::install(&state).await.unwrap();
    let composed = Slot::composed(&state.auth_key_lookup).unwrap();
    assert!(Arc::ptr_eq(&authenticator, &composed.authenticator));
    let hash = hash_token("sk-cache-test");
    let mut auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    composed
        .invalidation
        .cache_key_object(&hash, &mut auth)
        .await
        .unwrap();
    assert!(composed.cache.read_key(&hash).await.is_some());
    authenticator.authenticate("sk-cache-test").await.unwrap();
    composed.invalidation.delete_cache_key_object(&hash).await;
    assert!(composed.cache.read_key(&hash).await.is_none());
    authenticator
        .authenticate("sk-cache-test")
        .await
        .err()
        .unwrap();
    assert_wrapper_eviction(composed.as_ref(), &hash, &mut auth).await;
    fixture.close_async().await.unwrap();
}

async fn provision() -> (PostgresFixture, Arc<ServerState>) {
    let url = Environment::parse_from(["key-update-cache"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!(
        "general_settings:\n  database_url: {}\n",
        fixture.options.url.expose_secret()
    ))
    .unwrap();
    let state = state_for(&config);
    (fixture, state)
}

async fn assert_wrapper_eviction(composed: &Composed, hash: &str, auth: &mut UserAPIKeyAuth) {
    composed
        .invalidation
        .cache_key_object(hash, auth)
        .await
        .unwrap();
    UpdateCache {
        composed: Some(composed),
    }
    .delete_cache(hash)
    .unwrap();
    assert!(composed.cache.read_key(hash).await.is_none());
    UpdateCache { composed: None }.delete_cache(hash).unwrap();
}

fn admin_context() -> AuthContext {
    let fields: BTreeMap<String, JsonData> =
        serde_json::from_str(r#"{"user_id":"admin","user_role":"proxy_admin"}"#).unwrap();
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("auth constructs");
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"user","auth_method":"api_key"}"#,
    )
    .unwrap();
    principal.source_key = SourceKey(Some(auth));
    AuthContext { principal }
}

#[tokio::test]
async fn oversized_router_settings_are_rejected_before_decode() {
    let (fixture, state) = provision().await;
    let oversized = format!(
        r#"{{"key":"sk-target","router_settings":{{"weights":{{"g":{{"d":1}}}},"pad":"{}"}}}}"#,
        "x".repeat(MAX_ROUTER_SETTINGS_BYTES)
    );
    let response = Box::pin(update_handler(
        State(Arc::new(UpdateState::build(&state))),
        (
            Some(Extension(admin_context())),
            Extension(TaskTracker::new()),
            Extension(Arc::new(PythonHooks::new(None))),
            HeaderMap::new(),
        ),
        Bytes::from(oversized.into_bytes()),
    ))
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let response_body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body_text = String::from_utf8(response_body.to_vec()).unwrap();
    assert!(body_text.contains("\"message\":\"router settings exceed one MiB\""));
    assert!(body_text.contains("\"type\":\"auth_error\""));
    assert!(body_text.contains("\"param\":\"None\""));
    assert!(body_text.contains("\"code\":\"400\""));
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn occupied_port_stops_hook_server() {
    let bound = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = bound.local_addr().unwrap().port();
    let environment = BTreeMap::<String, String>::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list: []\ngeneral_settings:\n  disable_budget_reservation: true\n")
    .unwrap();
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let startup = StartupOutputs::in_memory(&chat.model_cost).unwrap();
    let inputs = ServerInputs {
        config,
        chat,
        host: "127.0.0.1".to_owned(),
        port,
        listener: ListenerOptions::default(),
        startup,
    };
    let error = run(inputs).await.unwrap_err();
    assert!(matches!(error, ServerError::Bind { .. }));
}

#[tokio::test]
async fn production_routes_are_mounted() {
    let environment = BTreeMap::<String, String>::new();
    let config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list: []\ngeneral_settings:\n  master_key: sk-master")
    .unwrap();
    let chat = chat_executor(&config, &environment, StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_process(&config, &chat, Arc::new(PythonHooks::new(None))).unwrap();
    let (app, _state) = application(&config, chat, shared, &TaskTracker::new())
        .await
        .unwrap();
    assert_health(app.clone()).await;
    let response = app
        .oneshot(
            Request::post("/key/update")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"key":"sk-target"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

async fn assert_health(app: Router) {
    let health = app
        .oneshot(
            Request::get("/health/liveliness")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
}
