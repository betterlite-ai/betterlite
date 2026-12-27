use super::super::{callbacks, update_state};
use crate::auth::auth_request_policy::AuthRequestPolicyStageInput;
use crate::guardrails::callback_caps::traits::{
    GuardrailCallback, HookOverrides, ProxyCallback, ProxyCallbackSource,
};
use crate::proxy_logging::state::callbacks::add_proxy_callbacks;
use crate::proxy_logging::state::install_semantic_filter;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::websearch_request_hooks::Settings as WebsearchParams;
use betterlite_db::table_ops::DEFAULT_QUERY_TIMEOUT;
use betterlite_secret_managers::secret_types::KeyManagementSystem;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_management::{
    config_override_support::{
        environment::{EnvironmentSnapshot, RuntimeEnvironment},
        models::OverrideKind,
        state::{OverrideRuntimeState, SecretManagerInitError},
    },
    db_row_decrypt::warnings::Warnings,
};
use betterlite_server_ops::config_update::store::ConfigUpdateStore;
use betterlite_server_ops::db_settings_reload::ports::WebsearchInterception;
use betterlite_server_ops::hooks::mcp_semantic_filter::{
    SemanticFilterError, SemanticFilterRuntime, SemanticToolFilterSettings, SemanticToolIndex,
};
use betterlite_server_ops::{
    db_settings_reload::{
        SettingsReloader,
        ports::{ConfigReadError, OverrideReadError, SecretManagerSelection, SettingsRows},
    },
    hooks::semantic_filter_proxy::SemanticFilterSlot,
    search_settings_routes::reload::Reloads,
};
use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, ready};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex as SyncMutex;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use betterlite_config::sections::settings::{DbRow, FieldSource, JsonValue, Section};
use betterlite_server_management::allowed_ip_routes::{
    ADD_ALLOWED_IP_PATH, DELETE_ALLOWED_IP_PATH, GET_ALLOWED_IPS_PATH,
};
use betterlite_server_management::ui_theme_routes::ports::ThemeStorage as _;
use betterlite_server_mcp::proxy_config_state::{
    database::{ConfigStateDatabase, SectionWrite},
    error::ConfigStateError,
    snapshot::ConfigWithBaseline,
    state::ProxyConfigState,
};
use betterlite_server_ops::callback_config::ports::ConfigSaver;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use tokio::sync::Mutex;
use tower::ServiceExt as _;

use super::{
    Config, ConfigOverlayPort, ConfigOverlayPortError, ErrorDetail, MASTER, MASTER_KEY, Ordering,
    SavedCallbacks, ServerState, StartupOutputs, callback_reply, config, database, outputs_with,
    patch, router_from_config, routes, send, settings, started_service, state_for, with_overlay,
};
use crate::shared_ports::settings::ProxySettingsStore;
use crate::state::auth_request_policy::LivePolicy;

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

async fn disable_storage(state: &Arc<ServerState>) {
    let ports = settings::build(state);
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
    assert!(
        ports
            .coordination
            .settings
            .storage_enabled(&ports.coordination.config)
            .await
    );
    assert!(ports.ui.config.store_model_in_db());
    assert!(ports.theme.storage.store_model_in_db());
    let callback = callbacks::settings(state);
    let reading = live.lock().await;
    assert!(callback.store_model_in_db.store_model_in_db());
    assert!(ports.sso.store_model_in_db.enabled());
    assert!(ports.ui.config.store_model_in_db());
    assert!(ports.theme.storage.store_model_in_db());
    drop(reading);
    live.lock()
        .await
        .general_settings
        .apply_db_row(DbRow::GeneralSettings, change(false));
    assert!(!ports.sso.store_model_in_db.enabled());
    assert!(!ports.ui.config.store_model_in_db());
    assert!(!ports.theme.storage.store_model_in_db());
    let reading = live.lock().await;
    assert!(!callback.store_model_in_db.store_model_in_db());
    drop(reading);
}

#[rstest]
#[case::callback(
    Method::POST,
    "/config/callback/delete",
    r#"{"callback_name":"langfuse"}"#
)]
#[case::signup(Method::PATCH, "/update/internal_user_settings", r#"{"teams":[]}"#)]
#[case::semantic(
    Method::PATCH,
    "/update/mcp_semantic_filter_settings",
    r#"{"enabled":true}"#
)]
#[case::websearch(
    Method::PATCH,
    "/update/websearch_interception_settings",
    r#"{"enabled":true}"#
)]
#[case::coordination(
    Method::POST,
    "/coordination_redis/settings",
    r#"{"settings":{"host":"cache"}}"#
)]
#[case::allowed_ip(Method::POST, ADD_ALLOWED_IP_PATH, r#"{"ip":"10.0.0.1"}"#)]
#[tokio::test]
async fn oneshot_writes_see_storage_disabled_after_mount(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &'static str,
) {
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
    disable_storage(&state).await;
    let disabled = ConfigSaver::save_config(
        state.shared.general_settings.as_ref(),
        ConfigWithBaseline::from_values(BTreeMap::new()),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        disabled,
        ConfigStateError::InvalidSetting {
            field: "store_model_in_db",
            ..
        }
    ));
    let overlay = callbacks::settings(&state).overlay;
    assert!(matches!(
        overlay.serve_pass_through_endpoints(&[]).await,
        Err(ConfigOverlayPortError::PassThrough)
    ));
    drop(overlay);
    let (status, bytes) = send(&app, method, path, Some(MASTER_KEY), body).await;
    assert_eq!(
        status,
        StatusCode::INTERNAL_SERVER_ERROR,
        "{path} {bytes:?}"
    );
    let error: ErrorDetail = serde_json::from_slice(&bytes).unwrap();
    assert!(error.detail.error.contains("STORE_MODEL_IN_DB"), "{path}");
    assert_eq!(refresh.calls.load(Ordering::SeqCst), 0);
    started.service.shutdown().await;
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
        let concurrent =
            serde_json::from_str(r#"{"max_parallel_requests":9,"removed":true,"kept":11}"#)
                .unwrap();
        live.general_settings
            .apply_db_row(DbRow::GeneralSettings, concurrent);
        live.snapshot.insert(
            "general_settings".to_owned(),
            serde_json::from_str(r#"{"max_parallel_requests":9,"removed":true,"kept":11}"#)
                .unwrap(),
        );
        let mut written = write.changed.clone();
        written.insert("kept".to_owned(), JsonValue::from(11_i64));
        Ok(Some(written))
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
    let original = serde_json::from_str(r#"{"removed":true,"kept":11}"#).unwrap();
    store
        .state
        .config
        .lock()
        .await
        .general_settings
        .apply_db_row(DbRow::GeneralSettings, original);
    let baseline =
        serde_json::from_str(r#"{"general_settings":{"removed":true,"kept":11}}"#).unwrap();
    let config_values =
        serde_json::from_str(r#"{"general_settings":{"ui_theme":"dark","kept":11}}"#).unwrap();
    ConfigSaver::save_config(
        &store,
        ConfigWithBaseline::with_baseline(config_values, baseline),
    )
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
        assert_eq!(snapshot.get("removed"), None);
        assert_eq!(settings.get("removed"), None);
        assert_eq!(settings.get("kept"), snapshot.get("kept"));
        assert_eq!(snapshot.get("kept"), Some(&JsonValue::from(11_i64)));
    }
    let updates = BTreeMap::from([("UI_LOGO_URL".to_owned(), Some("logo".to_owned()))]);
    let mut policy = LivePolicy::new(&loaded, &state.shared);
    policy.store = Arc::new(store);
    policy.save_environment_variables(updates).await.unwrap();
    drop(policy);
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
    assert_eq!(
        ui.config
            .source(key, &JsonValue::Bool(true), ui.ptu.as_ref()),
        FieldSource::Db
    );
}

#[derive(Default)]
struct StoredRows(OnceLock<Arc<dyn ConfigUpdateStore>>);

#[async_trait]
impl ConfigOverlayPort for StoredRows {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        let mut data = BTreeMap::new();
        for section in [
            Section::GeneralSettings,
            Section::RouterSettings,
            Section::LitellmSettings,
        ] {
            let row = self.0.get().unwrap().read_section(section).await.unwrap();
            data.insert(
                section.name().to_owned(),
                serde_json::to_value(row).unwrap(),
            );
        }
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
    let state = with_stored_rows(&loaded, outputs_with(&started.service)).await;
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
    let body = r#"{"router_settings":{"routing_strategy":"least-busy","model_group_alias":{"fast":"route-fast"},"routing_groups":[{"group_name":"g","models":["m"],"routing_strategy":"simple-shuffle"},{"group_name":"p","models":["n"],"routing_strategy":"priority","model_priorities":{"n":1}},{"group_name":"h","models":["o"],"routing_strategy":"simple-shuffle","routing_strategy_args":{}}]}}"#;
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
    let groups: JsonValue = serde_json::from_str(r#"[
        {"group_name":"g","models":["m"],"routing_strategy":"simple-shuffle","routing_strategy_args":null},
        {"group_name":"p","models":["n"],"routing_strategy":"priority","model_priorities":{"n":1},"routing_strategy_args":null},
        {"group_name":"h","models":["o"],"routing_strategy":"simple-shuffle","routing_strategy_args":{}}
    ]"#).unwrap();
    assert_eq!(saved.get("routing_groups"), Some(&groups));
    started.service.shutdown().await;
    drop(app);
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn oneshot_callbacks_ignore_persisted_strategy_when_models_are_excluded() {
    let fixture = database().await;
    let url = fixture.options.url.expose_secret();
    let loaded = config(&format!("{MASTER}  database_url: {url}\n"));
    let started = started_service(true);
    let startup = outputs_with(&started.service);
    restrict_sync(&startup, "mcp").await;
    let state = with_stored_rows(&loaded, startup).await;
    assert!(
        state
            .shared
            .router
            .install(router_from_config(&loaded, false))
    );
    let store = update_state(&state.shared).database.unwrap();
    let app = routes::tests::router(state, Router::new(), Router::new());
    let initial = callback_reply(&app).await.router_settings;
    let body = r#"{"router_settings":{"routing_strategy":"least-busy","model_group_alias":{"fast":"route-fast"},"routing_groups":[{"group_name":"g","models":["m"],"routing_strategy":"simple-shuffle"}]}}"#;
    let (status, _) = send(&app, Method::POST, "/config/update", Some(MASTER_KEY), body).await;
    assert_eq!(status, StatusCode::OK);
    let stored = store.read_section(Section::RouterSettings).await.unwrap();
    assert_eq!(
        stored.get("routing_strategy"),
        Some(&JsonValue::from("least-busy"))
    );
    assert_ne!(
        initial.get("routing_strategy"),
        stored.get("routing_strategy")
    );
    assert_eq!(callback_reply(&app).await.router_settings, initial);
    started.service.shutdown().await;
    drop(app);
    drop(store);
    fixture.close_async().await.unwrap();
}

async fn restrict_sync(startup: &StartupOutputs, kind: &str) {
    let values = BTreeMap::from([(
        "supported_db_objects".to_owned(),
        JsonValue::Array(vec![JsonValue::from(kind)]),
    )]);
    startup
        .config_sync
        .live_config
        .lock()
        .await
        .general_settings
        .load_yaml(values);
}

async fn with_stored_rows(loaded: &Config, startup: StartupOutputs) -> Arc<ServerState> {
    let overlay = Arc::new(StoredRows::default());
    let (state, _) = with_overlay(loaded, startup, Arc::<StoredRows>::clone(&overlay)).await;
    let store = update_state(&state.shared).database.unwrap();
    let _store = overlay.0.get_or_init(|| store);
    state
}

struct SearchIndex;

#[async_trait]
impl SemanticToolIndex for SearchIndex {
    fn extract_user_query(&self, _messages: &[JsonValue]) -> String {
        panic!("no query")
    }

    async fn filter_tool_names(
        &self,
        _query: &str,
        _available: &[JsonValue],
    ) -> Result<Vec<String>, SemanticFilterError> {
        panic!("no tool call")
    }

    async fn indexes_tool(&self, _name: &str) -> bool {
        panic!("no tools")
    }

    async fn is_ready(&self) -> bool {
        true
    }
}

#[async_trait]
impl SemanticFilterRuntime for SearchIndex {
    async fn build_index(
        &self,
        settings: &SemanticToolFilterSettings,
    ) -> Result<Arc<dyn SemanticToolIndex>, SemanticFilterError> {
        assert_eq!(settings.top_k, 5);
        Ok(Arc::new(Self))
    }

    async fn expand_mcp_tools(
        &self,
        _tools: &[JsonValue],
        _user_api_key_dict: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonValue>, SemanticFilterError> {
        panic!("no expansion")
    }

    async fn served_mcp_names(&self, _names: BTreeSet<String>) -> BTreeSet<String> {
        panic!("no listing")
    }
}

#[tokio::test]
async fn oneshot_semantic_patch_rebuilds_the_shared_hook_before_reply() {
    let fixture = database().await;
    let url = fixture.options.url.expose_secret();
    let loaded = config(&format!("{MASTER}  database_url: {url}\n"));
    let started = started_service(true);
    let (state, _) = with_search(&loaded, outputs_with(&started.service)).await;
    let slot = Arc::clone(&state.shared.semantic_filter);
    let app = routes::tests::router(state, Router::new(), Router::new());
    let path = "/update/mcp_semantic_filter_settings";
    assert!(slot.current().is_none());
    patch(
        &app,
        path,
        r#"{"enabled":true,"embedding_model":"new-model","top_k":5,"similarity_threshold":0.5}"#,
    )
    .await;
    let filter = slot.current().unwrap();
    assert_eq!(filter.settings.top_k, 5);
    assert_eq!(filter.settings.embedding_model, "new-model");
    assert_eq!(
        filter.settings.similarity_threshold.to_bits(),
        0.5_f64.to_bits()
    );
    patch(&app, path, r#"{"enabled":false}"#).await;
    assert!(slot.current().is_none());
    started.service.shutdown().await;
    drop(app);
    fixture.close_async().await.unwrap();
}

async fn ip_request(
    app: &Router,
    from: &str,
    path: &str,
    ip: Option<&str>,
    status: StatusCode,
) -> Bytes {
    let (method, body) = match ip {
        Some(address) => (Method::POST, Body::from(format!(r#"{{"ip":"{address}"}}"#))),
        None => (Method::GET, Body::empty()),
    };
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-forwarded-for", from)
        .body(body)
        .unwrap();
    let reply = app.clone().oneshot(request).await.unwrap();
    assert_eq!(reply.status(), status, "{from} {path}");
    to_bytes(reply.into_body(), 4096).await.unwrap()
}

#[tokio::test]
async fn oneshot_authentication_waits_for_the_current_ip_policy() {
    let state = state_for(&config(&format!("{MASTER}  use_x_forwarded_for: true\n")));
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let live = &state.shared.config_sync.live_config;
    let reading = live.lock().await;
    let request = ip_request(&app, "10.0.0.1", GET_ALLOWED_IPS_PATH, None, StatusCode::OK);
    let mut pending = Box::pin(request);
    assert!(pending.as_mut().now_or_never().is_none());
    drop(reading);
    let _unrestricted = pending.await;
    let mut updating = live.lock().await;
    let denied = ip_request(
        &app,
        "10.0.0.2",
        GET_ALLOWED_IPS_PATH,
        None,
        StatusCode::FORBIDDEN,
    );
    let mut second = Box::pin(denied);
    assert!(second.as_mut().now_or_never().is_none());
    let ips = serde_json::from_str(r#"{"allowed_ips":["10.0.0.1"]}"#).unwrap();
    updating
        .general_settings
        .apply_db_row(DbRow::GeneralSettings, ips);
    drop(updating);
    let _restricted = second.await;
    let locked = live.lock().await;
    let policy = state.auth_request_policy.settings.current();
    assert_eq!(policy.allowed_ips.unwrap(), ["10.0.0.1"]);
    assert!(policy.use_x_forwarded_for);
    drop(locked);
}

#[tokio::test]
async fn oneshot_allowed_ip_changes_apply_to_the_next_authenticated_request() {
    let fixture = database().await;
    let url = fixture.options.url.expose_secret();
    let loaded = config(&format!(
        "{MASTER}  database_url: {url}\n  use_x_forwarded_for: true\n"
    ));
    let started = started_service(true);
    let state = with_stored_rows(&loaded, outputs_with(&started.service)).await;
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let first = "10.0.0.1";
    let second = "10.0.0.2";
    let add = ADD_ALLOWED_IP_PATH;
    let get = GET_ALLOWED_IPS_PATH;
    ip_request(&app, first, add, Some(first), StatusCode::OK).await;
    ip_request(&app, second, get, None, StatusCode::FORBIDDEN).await;
    ip_request(&app, first, add, Some(second), StatusCode::OK).await;
    ip_request(
        &app,
        second,
        DELETE_ALLOWED_IP_PATH,
        Some(first),
        StatusCode::OK,
    )
    .await;
    ip_request(&app, first, get, None, StatusCode::FORBIDDEN).await;
    let bytes = ip_request(&app, second, get, None, StatusCode::OK).await;
    let list: BTreeMap<String, Vec<String>> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(list.get("data").unwrap(), &[second]);
    let row = BTreeMap::from([(
        "allowed_ips".to_owned(),
        JsonValue::Array(vec![JsonValue::from(first)]),
    )]);
    state
        .shared
        .config_sync
        .live_config
        .lock()
        .await
        .general_settings
        .apply_db_row(DbRow::GeneralSettings, row);
    ip_request(&app, second, get, None, StatusCode::FORBIDDEN).await;
    let fresh = ip_request(&app, first, get, None, StatusCode::OK).await;
    let stored: BTreeMap<String, Vec<String>> = serde_json::from_slice(&fresh).unwrap();
    assert_eq!(stored.get("data").unwrap(), &[first]);
    let stage = AuthRequestPolicyStageInput {
        context: master_caller(),
        content_length: None,
        forwarded_for: Some(second.to_owned()),
        client_host: None,
        route: get.to_owned(),
        content_type: None,
        body: Bytes::new(),
        slot: Some(state.auth_request_policy.clone()),
    };
    let diagnostic = format!("{stage:?}");
    assert!(diagnostic.contains("has_slot: true"));
    assert!(!diagnostic.contains(first));
    let policy = state.auth_request_policy.settings.current();
    assert_eq!(policy.allowed_ips.unwrap(), [first]);
    drop(app);
    drop(state);
    started.service.shutdown().await;
    fixture.close_async().await.unwrap();
}

#[derive(Default)]
struct SearchCallback(SyncMutex<Option<WebsearchParams>>);

impl WebsearchInterception for SearchCallback {
    fn is_registered(&self) -> bool {
        self.0.lock().unwrap().is_some()
    }

    fn apply(&self, params: Option<&WebsearchParams>) {
        *self.0.lock().unwrap() = params.cloned();
    }
}

impl ProxyCallbackSource for SearchCallback {
    fn callbacks(&self) -> BoxFuture<'_, Vec<Arc<dyn ProxyCallback>>> {
        let logger: Arc<dyn ProxyCallback> = Arc::new(WebLogger);
        Box::pin(ready(
            self.is_registered().then_some(logger).into_iter().collect(),
        ))
    }
}

struct WebLogger;

impl ProxyCallback for WebLogger {
    fn overrides(&self) -> HookOverrides {
        HookOverrides::default()
    }
    fn class_name(&self) -> &str {
        "WebSearchInterceptionLogger"
    }
    fn is_base_logger(&self) -> bool {
        false
    }
    fn enforces_request_content(&self) -> bool {
        false
    }
    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }
    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }
}

#[derive(Deserialize)]
struct WebStatus {
    active_on_this_pod: bool,
}

async fn websearch_status(app: &Router) -> bool {
    let (code, response) = send(
        app,
        Method::GET,
        "/get/websearch_interception_settings",
        Some(MASTER_KEY),
        "",
    )
    .await;
    assert_eq!(code, StatusCode::OK);
    let status: WebStatus = serde_json::from_slice(&response).unwrap();
    status.active_on_this_pod
}

#[tokio::test]
async fn oneshot_websearch_patch_reconfigures_the_registered_logger_before_reply() {
    let fixture = database().await;
    let url = fixture.options.url.expose_secret();
    let loaded = config(&format!("{MASTER}  database_url: {url}\n"));
    let started = started_service(true);
    let (state, logger) = with_search(&loaded, outputs_with(&started.service)).await;
    let app = routes::tests::router(state, Router::new(), Router::new());
    let path = "/update/websearch_interception_settings";
    patch(
        &app,
        path,
        r#"{"enabled":true,"search_tool_name":"catalog","enabled_providers":["bedrock"]}"#,
    )
    .await;
    assert!(logger.is_registered());
    let params = logger.0.lock().unwrap().clone().unwrap();
    assert_eq!(params.search_tool_name.as_deref(), Some("catalog"));
    assert!(websearch_status(&app).await);

    patch(&app, path, r#"{"enabled":false}"#).await;
    assert!(!logger.is_registered());
    assert!(!websearch_status(&app).await);
    started.service.shutdown().await;
    drop(app);
    fixture.close_async().await.unwrap();
}

#[async_trait]
impl SettingsRows for StoredRows {
    async fn litellm_settings(&self) -> Result<Option<JsonValue>, ConfigReadError> {
        let row = self
            .0
            .get()
            .unwrap()
            .read_section(Section::LitellmSettings)
            .await
            .unwrap();
        Ok(Some(serde_json::to_value(row).unwrap()))
    }

    async fn config_override(
        &self,
        _kind: OverrideKind,
    ) -> Result<Option<JsonValue>, OverrideReadError> {
        panic!("no override read")
    }
}

struct UnusedManager;

impl SecretManagerSelection for UnusedManager {
    fn active_manager(&self) -> Option<KeyManagementSystem> {
        panic!("no manager lookup")
    }
    fn drop_active_manager(&mut self) {
        panic!("no manager reset")
    }
    fn initialize(
        &mut self,
        _kind: KeyManagementSystem,
        _environment: &EnvironmentSnapshot,
    ) -> Result<(), SecretManagerInitError> {
        panic!("no manager initialization")
    }
}

async fn with_search(
    loaded: &Config,
    mut startup: StartupOutputs,
) -> (Arc<ServerState>, Arc<SearchCallback>) {
    let rows = Arc::new(StoredRows::default());
    let logger = Arc::new(SearchCallback::default());
    add_proxy_callbacks(
        &startup.proxy_logging,
        Arc::<SearchCallback>::clone(&logger),
    );
    let filter = Arc::new(SemanticFilterSlot::default());
    install_semantic_filter(&startup.proxy_logging, Arc::clone(&filter)).unwrap();
    let runtime: Arc<dyn SemanticFilterRuntime> = Arc::new(SearchIndex);
    startup.config_sync.search_reload = Some(Arc::new(Reloads {
        reloader: Mutex::new(SettingsReloader {
            cipher: Arc::clone(&startup.config_sync.cipher),
            environment: RuntimeEnvironment::default(),
            control: Box::new(UnusedManager),
            warnings: Arc::new(Warnings::default()),
            state: OverrideRuntimeState::default(),
            reconnect: None,
            last_websearch: None,
            last_semantic_filter: None,
            semantic_readiness_timeout: DEFAULT_QUERY_TIMEOUT,
        }),
        rows: Arc::<StoredRows>::clone(&rows),
        filter: Some(filter),
        router: Some(Arc::new(runtime)),
        websearch: Arc::<SearchCallback>::clone(&logger),
    }));
    let (state, _) = with_overlay(loaded, startup, Arc::<StoredRows>::clone(&rows)).await;
    let _store = rows
        .0
        .get_or_init(|| update_state(&state.shared).database.unwrap());
    (state, logger)
}

#[tokio::test]
async fn oneshot_websearch_get_does_not_activate_excluded_database_settings() {
    let fixture = database().await;
    let url = fixture.options.url.expose_secret();
    let loaded = config(&format!("{MASTER}  database_url: {url}\n"));
    let started = started_service(true);
    let startup = outputs_with(&started.service);
    restrict_sync(&startup, "models").await;
    let (state, logger) = with_search(&loaded, startup).await;
    let row =
        serde_json::from_str(r#"{"websearch_interception_params":{"enabled":true}}"#).unwrap();
    let store = update_state(&state.shared).database.unwrap();
    store
        .upsert_section(Section::LitellmSettings, &row)
        .await
        .unwrap();
    state
        .shared
        .config_sync
        .live_config
        .lock()
        .await
        .litellm_settings
        .apply_db_row(DbRow::LitellmSettings, row);
    let app = routes::tests::router(state, Router::new(), Router::new());
    assert!(!websearch_status(&app).await);
    assert!(!logger.is_registered());
    patch(
        &app,
        "/update/websearch_interception_settings",
        r#"{"enabled":true,"search_tool_name":"catalog"}"#,
    )
    .await;
    assert!(logger.is_registered());
    assert!(websearch_status(&app).await);
    started.service.shutdown().await;
    drop(app);
    drop(store);
    fixture.close_async().await.unwrap();
}
