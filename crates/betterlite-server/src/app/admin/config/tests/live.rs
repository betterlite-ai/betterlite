use super::super::update_state;
use betterlite_server_ops::config_update::store::ConfigUpdateStore;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::{
    Router,
    http::{Method, StatusCode},
};
use betterlite_config::sections::settings::{DbRow, JsonValue, Section};
use betterlite_server_management::ui_theme_routes::ports::ThemeStorage;
use betterlite_server_mcp::proxy_config_state::{
    database::{ConfigStateDatabase, SectionWrite},
    error::ConfigStateError,
    snapshot::ConfigWithBaseline,
    state::ProxyConfigState,
};
use betterlite_server_ops::callback_config::ports::ConfigSaver;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use tokio::sync::Mutex;

use super::{
    ConfigOverlayPort, ConfigOverlayPortError, ErrorDetail, MASTER, MASTER_KEY, Ordering,
    SavedCallbacks, callback_reply, config, database, outputs_with, patch, router_from_config,
    routes, send, settings, started_service, state_for, with_overlay,
};
use crate::shared_ports::settings::ProxySettingsStore;

#[derive(Deserialize)]
struct Flag {
    field_value: bool,
    editable: bool,
}

#[tokio::test]
async fn oneshot_ui_patch_publishes_to_the_live_general_settings() {
    let fixture = database().await;
    let url = fixture.options.url.expose_secret();
    let loaded = config(&format!("{MASTER}  database_url: {url}\n"));
    let started = started_service(true);
    let (state, _) = with_overlay(
        &loaded,
        outputs_with(&started.service),
        Arc::new(SavedCallbacks),
    )
    .await;
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let path = "/config/field/info?field_name=forward_client_headers_to_llm_api";
    let body = r#"{"forward_client_headers_to_llm_api":true}"#;
    patch(&app, "/update/ui_settings", body).await;
    let (status, bytes) = send(&app, Method::GET, path, Some(MASTER_KEY), "").await;
    assert_eq!(status, StatusCode::OK);
    let flag: Flag = serde_json::from_slice(&bytes).unwrap();
    assert!(flag.field_value);
    assert!(flag.editable);
    let live = &state.shared.config_sync.live_config;
    live.lock()
        .await
        .general_settings
        .load_yaml(serde_json::from_str(r#"{"forward_client_headers_to_llm_api":false}"#).unwrap());
    patch(&app, "/update/ui_settings", body).await;
    let (again, after) = send(&app, Method::GET, path, Some(MASTER_KEY), "").await;
    assert_eq!(again, StatusCode::OK);
    let owned: Flag = serde_json::from_slice(&after).unwrap();
    assert!(!owned.field_value);
    assert!(!owned.editable);
    started.service.shutdown().await;
    drop(app);
    drop(state);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn oneshot_writes_see_storage_disabled_after_mount() {
    let fixture = database().await;
    let url = fixture.options.url.expose_secret();
    let loaded = config(&format!("{MASTER}  database_url: {url}\n"));
    let started = started_service(true);
    let (state, refresh) = with_overlay(
        &loaded,
        outputs_with(&started.service),
        Arc::new(SavedCallbacks),
    )
    .await;
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let ports = settings::build(&state);
    let change =
        |enabled| BTreeMap::from([("store_model_in_db".to_owned(), JsonValue::Bool(enabled))]);
    let live = &state.shared.config_sync.live_config;
    {
        let mut current = live.lock().await;
        current.store_model_in_db = false;
        current
            .general_settings
            .apply_db_row(DbRow::GeneralSettings, change(true));
    }
    assert!(ports.sso.store_model_in_db.enabled());
    assert!(ports.ui.config.store_model_in_db());
    assert!(ports.theme.storage.store_model_in_db());
    live.lock()
        .await
        .general_settings
        .apply_db_row(DbRow::GeneralSettings, change(false));
    assert!(!ports.sso.store_model_in_db.enabled());
    assert!(!ports.ui.config.store_model_in_db());
    assert!(!ports.theme.storage.store_model_in_db());
    let (status, bytes) = send(
        &app,
        Method::POST,
        "/config/callback/delete",
        Some(MASTER_KEY),
        r#"{"callback_name":"langfuse"}"#,
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let error: ErrorDetail = serde_json::from_slice(&bytes).unwrap();
    assert!(error.detail.error.contains("STORE_MODEL_IN_DB"));
    assert_eq!(refresh.0.load(Ordering::SeqCst), 0);
    started.service.shutdown().await;
    drop(ports);
    drop(app);
    drop(state);
    fixture.close_async().await.unwrap();
}

struct ConcurrentSave(Arc<Mutex<ProxyConfigState>>);

#[async_trait]
impl ConfigStateDatabase for ConcurrentSave {
    fn seal_environment(
        &self,
        values: &BTreeMap<String, JsonValue>,
    ) -> Result<BTreeMap<String, JsonValue>, ConfigStateError> {
        Ok(values.clone())
    }
    async fn merge_section(
        &self,
        write: &SectionWrite,
    ) -> Result<Option<BTreeMap<String, JsonValue>>, ConfigStateError> {
        assert_eq!(write.section, Section::GeneralSettings);
        let mut live = self
            .0
            .try_lock()
            .expect("persistence must release the config lock");
        let concurrent = serde_json::from_str(r#"{"max_parallel_requests":9}"#).unwrap();
        live.general_settings
            .apply_db_row(DbRow::GeneralSettings, concurrent);
        live.snapshot.insert(
            "general_settings".to_owned(),
            serde_json::from_str(r#"{"max_parallel_requests":9}"#).unwrap(),
        );
        Ok(Some(write.changed.clone()))
    }
    async fn insert_config(&self, _rows: &[(String, JsonValue)]) -> Result<(), ConfigStateError> {
        panic!("no unmanaged rows")
    }
    async fn merge_environment_variables(
        &self,
        _sealed: &BTreeMap<String, JsonValue>,
        _deleted: &BTreeSet<String>,
    ) -> Result<(), ConfigStateError> {
        drop(self.0.try_lock().unwrap());
        Ok(())
    }
}

#[tokio::test]
async fn oneshot_saver_preserves_changes_during_database_io() {
    let fixture = database().await;
    let loaded = config(&format!(
        "{MASTER}  database_url: {}\n",
        fixture.options.url.expose_secret()
    ));
    let started = started_service(true);
    let (state, _) = with_overlay(
        &loaded,
        outputs_with(&started.service),
        Arc::new(SavedCallbacks),
    )
    .await;
    let shared = &state.shared.general_settings;
    let mut fields = shared.state.clone();
    fields.database.as_mut().unwrap().store = Arc::new(ConcurrentSave(Arc::clone(&fields.config)));
    let store = ProxySettingsStore {
        state: fields,
        overlay: Arc::clone(&shared.overlay),
    };
    let config_values =
        serde_json::from_str(r#"{"general_settings":{"ui_theme":"dark"}}"#).unwrap();
    ConfigSaver::save_config(&store, ConfigWithBaseline::from_values(config_values))
        .await
        .unwrap();
    {
        let current = store.state.config.lock().await;
        let settings = &current.general_settings;
        let snapshot = current.snapshot.get("general_settings").unwrap();
        assert_eq!(
            settings.get("max_parallel_requests"),
            Some(&JsonValue::from(9_i64))
        );
        assert_eq!(
            snapshot.get("max_parallel_requests"),
            settings.get("max_parallel_requests")
        );
        assert_eq!(settings.get("ui_theme"), Some(&JsonValue::from("dark")));
        assert_eq!(snapshot.get("ui_theme"), settings.get("ui_theme"));
    }
    let updates = BTreeMap::from([("UI_LOGO_URL".to_owned(), Some("logo".to_owned()))]);
    store.save_environment_variables(updates).await.unwrap();
    drop(store);
    started.service.shutdown().await;
    drop(state);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn oneshot_ui_flags_wait_for_a_busy_store_before_caching() {
    let state = state_for(&config(MASTER));
    let ui = settings::build(&state).ui;
    let key = "forward_client_headers_to_llm_api";
    let flags = BTreeMap::from([(key.to_owned(), JsonValue::Bool(true))]);
    let live = &state.shared.config_sync.live_config;
    let guard = live.lock().await;
    ui.config.apply_runtime(&flags);
    assert!(!ui.config.store_model_in_db());
    drop(guard);
    ui.cache.store(&flags, 60.0).await;
    assert_eq!(live.lock().await.general_settings.get(key), flags.get(key));
    assert_eq!(ui.config.allowlisted_settings().get(key), flags.get(key));
    assert_eq!(ui.config.general_settings().get(key), flags.get(key));
}

#[derive(Default)]
struct RouterRows(OnceLock<Arc<dyn ConfigUpdateStore>>);

#[async_trait]
impl ConfigOverlayPort for RouterRows {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        let row = self
            .0
            .get()
            .unwrap()
            .read_section(Section::RouterSettings)
            .await
            .unwrap();
        let data = BTreeMap::from([(
            "router_settings".to_owned(),
            serde_json::to_value(row).unwrap(),
        )]);
        Ok(ConfigWithBaseline::from_values(data))
    }

    async fn serve_pass_through_endpoints(
        &self,
        _db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        panic!("no pass-through update")
    }
}

#[tokio::test]
async fn oneshot_callbacks_read_saved_strategy_alias_and_routing_groups() {
    let fixture = database().await;
    let url = fixture.options.url.expose_secret();
    let loaded = config(&format!("{MASTER}  database_url: {url}\n"));
    let started = started_service(true);
    let overlay = Arc::new(RouterRows::default());
    let (state, _) = with_overlay(
        &loaded,
        outputs_with(&started.service),
        Arc::<RouterRows>::clone(&overlay),
    )
    .await;
    let store = update_state(&state.shared).database.unwrap();
    let _store = overlay.0.get_or_init(|| store);
    assert!(
        state
            .shared
            .router
            .install(router_from_config(&loaded, false))
    );
    let app = routes::tests::router(state, Router::new(), Router::new());
    let initial = callback_reply(&app).await;
    assert_eq!(
        initial.router_settings.get("routing_groups"),
        Some(&JsonValue::Array(Vec::new()))
    );
    let body = r#"{"router_settings":{"routing_strategy":"least-busy","model_group_alias":{"fast":"route-fast"},"routing_groups":[{"group_name":"g","models":["m"],"routing_strategy":"simple-shuffle"}]}}"#;
    let (status, _) = send(&app, Method::POST, "/config/update", Some(MASTER_KEY), body).await;
    assert_eq!(status, StatusCode::OK);
    let saved = callback_reply(&app).await.router_settings;
    assert_eq!(
        saved.get("routing_strategy"),
        Some(&JsonValue::from("least-busy"))
    );
    assert_eq!(
        saved.get("model_group_alias").unwrap().get("fast"),
        Some(&JsonValue::from("route-fast"))
    );
    assert_eq!(
        saved
            .get("routing_groups")
            .unwrap()
            .pointer("/0/group_name"),
        Some(&JsonValue::from("g"))
    );
    started.service.shutdown().await;
    drop(app);
    drop(overlay);
    fixture.close_async().await.unwrap();
}
