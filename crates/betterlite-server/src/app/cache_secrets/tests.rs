#![cfg(test)]

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::Extension;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Request, StatusCode};
use betterlite_cache::backend::CacheBackend;
use betterlite_cache::configuration::cache::{Backend, Cache};
use betterlite_cache::types::cache_type::{CacheMode, LiteLlmCacheType};
use betterlite_cache::types::call_type::SUPPORTED_CALL_TYPES;
use betterlite_cache::types::semantic::SemanticCacheScope;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::database_faults::DbError;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use rstest::rstest;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::routes::{CacheWrites, LoadedStoreModelInDb, cache_routes, routes_over};
use crate::app::tests::master_key_config;
use crate::cache_routes::live::LiveCache;
use crate::cache_settings_update::manager::{
    CacheParams, CacheReinit, CacheReinitError, CacheSettingsManager,
};
use crate::cache_settings_update::route::StoreModelInDbSettings as _;
use crate::cache_settings_update::store::CacheConfigRepository;
use crate::routes::router;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;

const SAVE_BODY: &str = r#"{"cache_settings": {"type": "local"}}"#;

// a database whose cache_config row is still empty and that takes every write
struct EmptyCacheRow;

#[async_trait]
impl CacheConfigRepository for EmptyCacheRow {
    async fn stored_cache_settings(&self) -> Result<Option<JsonValue>, DbError> {
        Ok(None)
    }

    async fn upsert_cache_settings(&self, _settings_json: &str) -> Result<(), DbError> {
        Ok(())
    }
}

// each rebuild call, with whether the shared manager held saved params when it ran
struct RecordingReinit {
    manager: Arc<CacheSettingsManager>,
    calls: Mutex<Vec<(&'static str, bool)>>,
}

impl RecordingReinit {
    fn record(&self, call: &'static str) {
        let saved = self.manager.last_params().is_some();
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((call, saved));
    }

    fn calls(&self) -> Vec<(&'static str, bool)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl CacheReinit for RecordingReinit {
    fn init_cache(&self, _params: &CacheParams) -> Result<(), CacheReinitError> {
        self.record("init_cache");
        Ok(())
    }

    fn switch_on_response_caching(&self) {
        self.record("switch_on_response_caching");
    }
}

struct NoBackend;

#[async_trait]
impl CacheBackend for NoBackend {
    fn default_ttl(&self) -> i64 {
        60_i64
    }
}

#[derive(Deserialize)]
struct PingAnswer {
    cache_type: String,
}

fn hold(state: &ServerState, cache_type: LiteLlmCacheType) {
    let cache = Cache {
        backend: Backend::Injected(Arc::new(NoBackend)),
        cache_type,
        namespace: None,
        redis_flush_size: None,
        ttl: None,
        mode: CacheMode::DefaultOn,
        supported_call_types: SUPPORTED_CALL_TYPES.to_vec(),
        semantic_cache_scope: SemanticCacheScope::Key,
    };
    *state
        .shared
        .response_cache
        .held
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(LiveCache {
        cache: Arc::new(cache),
        redis: RedisOverrides::default(),
    });
}

fn writes_with(reinit: Arc<RecordingReinit>, store_model_in_db: bool) -> CacheWrites {
    CacheWrites {
        repository: Some(Arc::new(EmptyCacheRow)),
        reinit,
        store_model_in_db: Arc::new(LoadedStoreModelInDb {
            config: Arc::new(ProxyConfigState::new(PathBuf::new(), store_model_in_db)),
        }),
    }
}

fn recorder(state: &ServerState) -> Arc<RecordingReinit> {
    Arc::new(RecordingReinit {
        manager: Arc::clone(&state.shared.cache_settings),
        calls: Mutex::new(Vec::new()),
    })
}

async fn send(application: Router, method: &str, uri: &str, body: &str) -> (StatusCode, Vec<u8>) {
    send_as(application, Some("Bearer sk-master"), method, uri, body).await
}

async fn send_as(
    application: Router,
    authorization: Option<&str>,
    method: &str,
    uri: &str,
    body: &str,
) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(CONTENT_TYPE, "application/json");
    if let Some(value) = authorization {
        builder = builder.header(AUTHORIZATION, value);
    }
    let request = builder.body(Body::from(body.to_owned())).unwrap();
    let response = application.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, bytes.to_vec())
}

#[tokio::test]
async fn cache_routes_build_with_each_path_registered_once() {
    let routes = cache_routes(&state_for(&empty_config()));
    assert!(routes.has_routes());
}

#[rstest]
#[case::settings_read("GET", "/cache/settings", "")]
#[case::settings_test("POST", "/cache/settings/test", SAVE_BODY)]
#[case::settings_update("POST", "/cache/settings", SAVE_BODY)]
#[case::ping("GET", "/cache/ping", "")]
#[case::delete("POST", "/cache/delete", r#"{"keys": ["k1"]}"#)]
#[case::redis_info("GET", "/cache/redis/info", "")]
#[case::flushall("POST", "/cache/flushall", "")]
#[tokio::test]
async fn every_cache_path_answers_with_the_master_key(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] body: &str,
) {
    let application = router(
        state_for(&master_key_config()),
        Router::new(),
        Router::new(),
    );
    let (status, _body) = send(application, method, uri, body).await;
    assert_ne!(status, StatusCode::NOT_FOUND);
    assert_ne!(status, StatusCode::METHOD_NOT_ALLOWED);
}

#[rstest]
#[case::settings_read("GET", "/cache/settings", "")]
#[case::settings_update("POST", "/cache/settings", SAVE_BODY)]
#[case::ping("GET", "/cache/ping", "")]
#[case::flushall("POST", "/cache/flushall", "")]
#[tokio::test]
async fn a_cache_path_without_a_key_answers_401(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] body: &str,
) {
    let application = router(
        state_for(&master_key_config()),
        Router::new(),
        Router::new(),
    );
    let (status, _body) = send_as(application, None, method, uri, body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn saving_cache_settings_rebuilds_in_order_into_the_shared_manager() {
    let state = state_for(&master_key_config());
    let reinit = recorder(&state);
    let application = routes_over(&state, None, writes_with(Arc::clone(&reinit), true))
        .layer(Extension(master_caller()));
    let (status, _body) = send(application, "POST", "/cache/settings", SAVE_BODY).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        reinit.calls(),
        vec![("init_cache", false), ("switch_on_response_caching", true)]
    );
    let saved = state
        .shared
        .cache_settings
        .last_params()
        .expect("the shared manager holds the saved params");
    assert_eq!(saved.get("type"), Some(&Json::Text("local".to_owned())));
}

#[tokio::test]
async fn saving_without_the_storage_flag_refuses_before_any_rebuild() {
    let state = state_for(&master_key_config());
    let reinit = recorder(&state);
    let application = routes_over(&state, None, writes_with(Arc::clone(&reinit), false))
        .layer(Extension(master_caller()));
    let (status, body) = send(application, "POST", "/cache/settings", SAVE_BODY).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let text = String::from_utf8(body).unwrap();
    assert!(text.contains("STORE_MODEL_IN_DB"));
    assert!(reinit.calls().is_empty());
    assert!(state.shared.cache_settings.last_params().is_none());
}

#[tokio::test]
async fn cache_ping_reports_the_cache_the_slot_holds_at_request_time() {
    let state = state_for(&master_key_config());
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    hold(&state, LiteLlmCacheType::Local);
    let (first_status, first) = send(application.clone(), "GET", "/cache/ping", "").await;
    hold(&state, LiteLlmCacheType::Disk);
    let (second_status, second) = send(application, "GET", "/cache/ping", "").await;
    assert_eq!(
        (first_status, second_status),
        (StatusCode::OK, StatusCode::OK)
    );
    let before: PingAnswer = serde_json::from_slice(&first).unwrap();
    let after: PingAnswer = serde_json::from_slice(&second).unwrap();
    assert_eq!(
        (before.cache_type.as_str(), after.cache_type.as_str()),
        ("local", "disk")
    );
}

#[rstest]
#[case::stored(true)]
#[case::not_stored(false)]
fn the_storage_flag_reads_the_loaded_proxy_config(#[case] stored: bool) {
    let flag = LoadedStoreModelInDb {
        config: Arc::new(ProxyConfigState::new(PathBuf::new(), stored)),
    };
    assert_eq!(flag.store_model_in_db(), stored);
}
